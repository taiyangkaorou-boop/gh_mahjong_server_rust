//! 连接首包认证、心跳、慢客户端清理与命令分派。
use super::{peer::Peer, server::Server};
use crate::{proto::*, room::actor::Command, storage::StoreError};
use axum::extract::ws::{Message as Ws, WebSocket};
use futures_util::{SinkExt, StreamExt};
use prost::Message;
use std::time::{Duration, Instant};
use tokio::time::timeout;

struct ChatLimit {
    last: Instant,
    tokens: f64,
}
impl ChatLimit {
    fn new(now: Instant) -> Self {
        Self {
            last: now,
            tokens: 4.0,
        }
    }
    fn allow(&mut self, now: Instant) -> bool {
        self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * 2.0).min(4.0);
        self.last = now;
        if self.tokens < 1.0 {
            false
        } else {
            self.tokens -= 1.0;
            true
        }
    }
}
fn empty(seq: u32, cmd: Cmd, code: Code) -> Envelope {
    Envelope {
        seq,
        cmd: cmd.into(),
        code: code.into(),
        body: Vec::new(),
    }
}
async fn notify(s: &Server, uid: i64, online: bool) {
    if let Ok(sync) = s.store.friends(uid).await {
        for f in &sync.friends {
            if s.lobby.peer(f.uid).await.is_some() {
                let _ = push_friends(s, f.uid).await;
            }
        }
        if online && (!sync.pending.is_empty() || !sync.friends.is_empty()) {
            s.lobby.push_friends(uid, sync).await;
        }
    }
}
async fn push_friends(s: &Server, uid: i64) -> Result<(), Code> {
    let sync = s.store.friends(uid).await.map_err(|_| Code::BadState)?;
    s.lobby.push_friends(uid, sync).await;
    Ok(())
}

// 收到 Close 后 tungstenite 已缓存对端的关闭码和原因。必须驱动写端完成刷新，
// 否则客户端只会看到异常断开。鉴权失败仍要先发送正式协议约定的状态包。
async fn finish_socket(mut sink: impl futures_util::Sink<Ws> + Unpin, rejected: Option<u32>) {
    let _ = timeout(Duration::from_secs(2), async {
        if let Some(seq) = rejected {
            let status = empty(seq, Cmd::S2cAuth, Code::AuthFail);
            let _ = sink.send(Ws::Binary(status.encode_to_vec().into())).await;
        }
        sink.close().await
    })
    .await;
}

// 服务端主动结束会话时，写端发完 Close 仍须等对端确认。只读到关闭帧，
// 期间不再分派业务消息，也不让无响应的连接无限占用名额。
async fn wait_for_close_reply(
    mut stream: impl futures_util::Stream<Item = Result<Ws, axum::Error>> + Unpin,
) {
    let _ = timeout(Duration::from_secs(2), async {
        while let Some(Ok(frame)) = stream.next().await {
            if matches!(frame, Ws::Close(_)) {
                break;
            }
        }
    })
    .await;
}

pub(super) async fn run(mut socket: WebSocket, s: Server, ip: std::net::IpAddr) {
    let auth = timeout(Duration::from_secs(8), socket.recv()).await;
    let env = match auth {
        Ok(Some(Ok(Ws::Binary(bin)))) => Envelope::decode(bin).ok(),
        Ok(Some(Ok(Ws::Close(_)))) => return finish_socket(socket, None).await,
        _ => None,
    };
    let seq = env.as_ref().map_or(0, |e| e.seq);
    let token = env
        .filter(|e| e.cmd == Cmd::C2sAuth as i32)
        .and_then(|e| e.decode_body::<C2sAuth>().ok());
    let identity = if let Some(auth) = token {
        match s.store.claim_session(&auth.token).await {
            Ok(identity) => Some(identity),
            Err(StoreError::Auth) => None,
            Err(error) => {
                tracing::error!(%error, "failed to resolve WebSocket session");
                None
            }
        }
    } else {
        None
    };
    let Some((uid, name, guard)) = identity else {
        let (sink, stream) = socket.split();
        finish_socket(sink, Some(seq)).await;
        return wait_for_close_reply(stream).await;
    };
    let (peer, mut outgoing, mut closed) = Peer::from_address(uid, name, Some(ip));
    let (mut sink, mut stream) = socket.split();
    let mut writer_closed = closed.clone();
    let writer_peer = peer.clone();
    let writer = tokio::spawn(async move {
        let mut heartbeat = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(30),
            Duration::from_secs(30),
        );
        loop {
            let message = tokio::select! {biased;
                _=writer_closed.changed()=>break,
                env=outgoing.recv()=>match env{Some(bytes)=>Ws::Binary(bytes),None=>break},
                _=heartbeat.tick()=>Ws::Ping(Default::default())
            };
            if !matches!(
                timeout(Duration::from_secs(5), sink.send(message)).await,
                Ok(Ok(()))
            ) {
                break;
            }
        }
        writer_peer.close();
        finish_socket(sink, writer_peer.replaced().then_some(0)).await;
    });
    s.lobby.connect(peer.clone(), seq, guard).await;
    tracing::trace!(user_id = uid, "session authenticated");
    notify(&s, uid, true).await;
    let mut limit = ChatLimit::new(Instant::now());
    let mut reported_invalid_frame = false;
    loop {
        let next = tokio::select! {biased;
            _=closed.changed()=>break,
            m=timeout(Duration::from_secs(120),stream.next())=>m,
        };
        let Ok(Some(Ok(message))) = next else {
            break;
        };
        let data = match message {
            Ws::Binary(data) => data,
            Ws::Close(_) => break,
            _ => continue,
        };
        let Ok(env) = Envelope::decode(data) else {
            if !reported_invalid_frame {
                tracing::warn!(user_id = uid, "malformed protobuf envelope");
                reported_invalid_frame = true;
            }
            continue;
        };
        if peer.is_closed() {
            break;
        }
        let seq = env.seq;
        if let Err(code) = dispatch(&s, &peer, &env, &mut limit).await {
            peer.send(empty(seq, Cmd::S2cError, code));
        }
    }
    peer.close();
    let leave = async {
        if s.lobby.disconnect(&peer).await {
            tracing::trace!(user_id = uid, "session disconnected");
            notify(&s, uid, false).await;
        }
    };
    let finish = async {
        let _ = writer.await;
        if peer.replaced() {
            wait_for_close_reply(stream).await;
        }
    };
    tokio::join!(leave, finish);
}
fn body<M: Message + Default>(env: &Envelope) -> Result<M, Code> {
    env.decode_body().map_err(|_| Code::BadAction)
}
async fn dispatch(s: &Server, p: &Peer, e: &Envelope, limit: &mut ChatLimit) -> Result<(), Code> {
    let cmd = Cmd::try_from(e.cmd).map_err(|_| Code::BadAction)?;
    let room_cmd = match cmd {
        Cmd::C2sChat => {
            let m: C2sChat = body(e)?;
            if m.text.is_empty() || m.text.len() > 64 {
                return Err(Code::BadAction);
            }
            if !limit.allow(Instant::now()) {
                p.send(empty(e.seq, Cmd::S2cChat, Code::RateLimited));
                return Ok(());
            }
            if std::str::from_utf8(&m.text).is_err() {
                return Err(Code::BadAction);
            }
            return s.lobby.chat(p, m).await;
        }
        Cmd::C2sFriendList => return push_friends(s, p.uid()).await,
        Cmd::C2sFriendAsk | Cmd::C2sFriendResp => {
            let (id, decision) = if cmd == Cmd::C2sFriendAsk {
                (body::<C2sFriendAsk>(e)?.peer, None)
            } else {
                let msg: C2sFriendResp = body(e)?;
                (msg.peer, Some(msg.accept))
            };
            s.store
                .friend_request(p.uid(), id, decision)
                .await
                .map_err(|_| Code::BadAction)?;
            push_friends(s, p.uid()).await?;
            return push_friends(s, id).await;
        }
        Cmd::C2sRoomCreate => return s.lobby.create(p, body(e)?, None).await,
        Cmd::C2sWatch => return s.lobby.watch(p, body(e)?, e.seq).await,
        Cmd::C2sPracticeStart => {
            let req = body::<C2sPracticeStart>(e)?;
            return s
                .lobby
                .create(p, C2sRoomCreate::default(), Some(req.bot_level))
                .await;
        }
        Cmd::C2sRoomJoin => {
            let req = body::<C2sRoomJoin>(e)?;
            return s
                .lobby
                .join_with_password(p, req.room_id.trim(), req.accept_sixteen, req.password)
                .await;
        }
        Cmd::C2sMatchJoin => {
            let req = body::<C2sMatchJoin>(e)?;
            return s.lobby.matchmaking(p, true, e.seq, req.sixteen).await;
        }
        Cmd::C2sRankedJoin => {
            let req = body::<C2sRankedJoin>(e)?;
            if !matches!(req.total_hands, 4 | 8 | 16) {
                return Err(Code::BadAction);
            }
            let rating = s
                .store
                .current_rating(p.uid())
                .await
                .map_err(|_| Code::BadState)?;
            return s.lobby.join_ranked(p, req.total_hands, rating, e.seq).await;
        }
        Cmd::C2sMatchCancel => {
            body::<C2sMatchCancel>(e)?;
            return s.lobby.matchmaking(p, false, e.seq, false).await;
        }
        Cmd::C2sRoomSit => Command::Sit(body::<C2sRoomSit>(e)?.seat),
        Cmd::C2sRoomReady => Command::Ready(body::<C2sRoomReady>(e)?.ready),
        Cmd::C2sBotDifficulty => Command::BotDifficulty(body::<C2sBotDifficulty>(e)?.level),
        Cmd::C2sRoomAddBot => {
            let req = body::<C2sRoomAddBot>(e)?;
            Command::AddBot {
                seat: req.seat,
                fill_all: req.fill_all,
                level: req.bot_level,
            }
        }
        Cmd::C2sDissolve => Command::Dissolve(body(e)?),
        Cmd::C2sRoomKick => Command::Kick(body::<C2sRoomKick>(e)?.uid),
        Cmd::C2sRoomLeave => {
            body::<C2sRoomLeave>(e)?;
            Command::Leave
        }
        Cmd::C2sRoomStart => {
            body::<C2sRoomStart>(e)?;
            Command::Start
        }
        Cmd::C2sAction => Command::Action(body(e)?),
        Cmd::C2sGameSync => {
            let req = body::<C2sGameSync>(e)?;
            Command::Snapshot(e.seq, req.include_waits)
        }
        Cmd::C2sRoomInvite => {
            let id = body::<C2sRoomInvite>(e)?.uid;
            if !s
                .store
                .are_friends(p.uid(), id)
                .await
                .map_err(|_| Code::BadState)?
            {
                return Err(Code::PermDenied);
            }
            if let Some(target) = s.lobby.peer(id).await {
                Command::Invite(target)
            } else {
                return Ok(());
            }
        }
        _ => return Err(Code::BadAction),
    };
    s.lobby.route(p, room_cmd).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rate_limit_refills_twice_per_second_and_caps_bursts() {
        let t = Instant::now();
        let mut limit = ChatLimit::new(t);
        for _ in 0..4 {
            assert!(limit.allow(t));
        }
        assert!(!limit.allow(t));
        assert!(!limit.allow(t + Duration::from_millis(499)));
        assert!(limit.allow(t + Duration::from_millis(500)));
    }
}
