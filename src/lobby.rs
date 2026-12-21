//! 连接注册、友谊房索引和四人匹配。牌局动作直接交给所属房间。
use crate::{
    network::peer::Peer,
    proto::*,
    room::{
        actor::{Backend, Command, RoomHandle, RoomView, Update},
        settings::RoomConfig,
    },
    storage::SessionGuard,
};
use rand::Rng;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::sync::RwLock;
mod ranked;

#[derive(Default)]
struct Directory {
    closing: bool,
    peers: HashMap<i64, Peer>,
    rooms: HashMap<String, RoomHandle>,
    membership: HashMap<i64, String>,
    queue: VecDeque<(i64, bool)>,
    ranked: Vec<ranked::Entry>,
}
#[derive(Clone)]
pub(crate) struct Lobby {
    dir: Arc<RwLock<Directory>>,
    backend: Backend,
    max_rooms: usize,
    auto_pass: Option<Duration>,
}
/// 目录计数取自同一个快照，房间明细仅包含在时限内响应的桌。
#[derive(serde::Serialize)]
pub(crate) struct LobbyOverview {
    online: usize,
    casual_queue: usize,
    competition_queue: usize,
    ranked_queue: usize,
    room_limit: usize,
    pub room_count: usize,
    pub unavailable_rooms: usize,
    pub rooms: Vec<RoomView>,
}

impl Lobby {
    pub fn new(backend: Backend, max_rooms: usize) -> Self {
        Self {
            dir: Default::default(),
            backend,
            max_rooms,
            auto_pass: Some(Duration::from_millis(250)),
        }
    }
    pub fn with_auto_pass(mut self, delay: Option<Duration>) -> Self {
        self.auto_pass = delay;
        self
    }
    /// 恢复索引后才开始接受连接。错误日志需要人工检查，不能静默开一盘新牌。
    pub async fn restore(&self, store: &crate::storage::Store) -> anyhow::Result<usize> {
        let rows = store.journals().await?;
        anyhow::ensure!(
            rows.len() <= self.max_rooms,
            "active room count exceeds max_rooms"
        );
        let mut membership = HashMap::new();
        let mut competitions = std::collections::HashSet::new();
        let mut prepared = Vec::with_capacity(rows.len());
        for (h, moves) in rows {
            let id = h.room.clone();
            if let Some(c) = &h.competition {
                anyhow::ensure!(
                    competitions.insert(c.id.clone()),
                    "duplicate active competition"
                );
            }
            for uid in h.seats.into_iter().chain([h.owner]).filter(|&u| u > 0) {
                let prev = membership.insert(uid, id.clone());
                anyhow::ensure!(
                    prev.is_none_or(|old| old == id),
                    "player in conflicting active rooms"
                );
            }
            let room = RoomHandle::restore(self.backend.clone(), h, &moves, self.auto_pass)?;
            tracing::info!(room_id=%id,steps=moves.len(),"recovered room");
            prepared.push((id, room));
        }
        let mut dir = self.dir.write().await;
        dir.membership = membership;
        let start = std::time::Instant::now();
        let restored = prepared.len();
        for (id, room) in prepared {
            dir.rooms.insert(id, room.launch(start));
        }
        Ok(restored)
    }
    pub async fn connect(&self, peer: Peer, seq: u32, guard: SessionGuard) {
        let mut dir = self.dir.write().await;
        if dir.closing {
            peer.close();
            return;
        }
        let previous = dir.peers.insert(peer.uid(), peer.clone());
        // 现在即使 GM 立刻撤销令牌，也能从目录找到并关闭该连接。等待房间或写告警前释放数据库连接。
        drop(guard);
        if let Some(old) = &previous {
            old.replace();
        }
        peer.send(Envelope::with_body(
            seq,
            Cmd::S2cAuth,
            Code::Ok,
            &S2cAuth {
                uid: peer.uid(),
                name: peer.name().to_owned(),
            },
        ));
        if let Some(hands) = dir.ranked_hands(peer.uid()) {
            peer.send(ranked::state(0, hands, true));
        }
        // 上下线消息不能随拥塞丢掉。先释放全局目录锁，座位归属在房间内复核。
        let target = Self::room(&dir, peer.uid());
        drop(dir);
        if let Ok((id, room)) = target
            && room
                .request(peer.clone(), Command::Online(peer.clone()))
                .await
                .is_err()
        {
            let mut dir = self.dir.write().await;
            if room.is_closed() {
                Self::prune(&mut dir);
            } else if Self::current(&dir, &peer)
                && dir.membership.get(&peer.uid()) == Some(&id)
                && dir.rooms.get(&id).is_some_and(|r| r.same(&room))
            {
                dir.membership.remove(&peer.uid());
            }
        }
        if previous.is_some()
            && let Some(db) = self.backend.store()
            && let Err(e) = db.multi_login(peer.uid()).await
        {
            tracing::warn!(user_id=peer.uid(),error=%e,"could not record duplicate session");
        }
    }
    pub async fn disconnect(&self, peer: &Peer) -> bool {
        let mut dir = self.dir.write().await;
        if !Self::current(&dir, peer) {
            return false;
        }
        peer.close();
        dir.peers.remove(&peer.uid());
        dir.queue.retain(|&(id, _)| id != peer.uid());
        dir.ranked.retain(|e| e.uid != peer.uid());
        let target = Self::room(&dir, peer.uid());
        drop(dir);
        if let Ok((id, room)) = target
            && let Ok(u) = room.request(peer.clone(), Command::Offline).await
        {
            self.update(&id, &room, u).await;
        }
        true
    }
    fn current(dir: &Directory, peer: &Peer) -> bool {
        dir.peers.get(&peer.uid()).is_some_and(|p| p.same(peer))
    }
    fn prune(dir: &mut Directory) {
        dir.rooms.retain(|_, r| !r.is_closed());
        dir.membership.retain(|_, id| dir.rooms.contains_key(id));
    }
    /// 查询期间不持有大厅索引锁。繁忙或关闭的房间只计入暂不可用数。
    pub async fn overview(&self) -> LobbyOverview {
        use futures_util::{StreamExt, stream};
        let (mut handles, online, casual_queue, competition_queue, ranked_queue) = {
            let dir = self.dir.read().await;
            (
                dir.rooms
                    .iter()
                    .filter(|(_, r)| !r.is_closed())
                    .map(|(id, r)| (id.clone(), r.clone()))
                    .collect::<Vec<_>>(),
                dir.peers.len(),
                dir.queue.iter().filter(|(_, long)| !long).count(),
                dir.queue.iter().filter(|(_, long)| *long).count(),
                dir.ranked.len(),
            )
        };
        let room_count = handles.len();
        handles.sort_by(|a, b| a.0.cmp(&b.0));
        let mut queries = stream::iter(handles)
            .map(|(id, r)| async move {
                (
                    id,
                    tokio::time::timeout(Duration::from_millis(500), r.admin(None)).await,
                )
            })
            .buffer_unordered(32);
        let mut rooms = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while let Ok(Some((id, result))) = tokio::time::timeout_at(deadline, queries.next()).await {
            if let Ok(Ok(room)) = result {
                rooms.push((id, room));
            }
        }
        rooms.sort_by(|a, b| a.0.cmp(&b.0));
        LobbyOverview {
            online,
            casual_queue,
            competition_queue,
            ranked_queue,
            room_limit: self.max_rooms,
            room_count,
            unavailable_rooms: room_count - rooms.len(),
            rooms: rooms.into_iter().map(|(_, r)| r).collect(),
        }
    }
    pub async fn add_bots(&self, id: &str, level: u32) -> Result<RoomView, Code> {
        let room = self
            .dir
            .read()
            .await
            .rooms
            .get(id)
            .cloned()
            .ok_or(Code::NotFound)?;
        room.admin(Some(level)).await
    }
    #[cfg(test)]
    pub async fn active(&self, peer: &Peer) -> bool {
        Self::current(&*self.dir.read().await, peer)
    }
    fn room(dir: &Directory, uid: i64) -> Result<(String, RoomHandle), Code> {
        let id = dir.membership.get(&uid).ok_or(Code::BadState)?;
        Ok((id.clone(), dir.rooms.get(id).ok_or(Code::NotFound)?.clone()))
    }
    async fn update(&self, id: &str, room: &RoomHandle, update: Update) {
        let mut dir = self.dir.write().await;
        if !dir.rooms.get(id).is_some_and(|r| r.same(room)) {
            return;
        }
        for uid in update.removed {
            if dir.membership.get(&uid).is_some_and(|room| room == id) {
                dir.membership.remove(&uid);
            }
        }
        if update.closed {
            dir.rooms.remove(id);
        }
    }
    fn new_room(
        &self,
        dir: &Directory,
        peer: &Peer,
        config: RoomConfig,
    ) -> Result<(String, RoomHandle), Code> {
        if dir.rooms.len() >= self.max_rooms {
            return Err(Code::RoomFull);
        }
        let mut rng = rand::rng();
        let id = loop {
            let id = format!("{:06}", rng.random_range(0..1000000));
            if !dir.rooms.contains_key(&id) {
                break id;
            }
        };
        Ok((
            id.clone(),
            RoomHandle::spawn(
                id,
                peer.clone(),
                config,
                self.backend.clone(),
                self.auto_pass,
            ),
        ))
    }
    pub async fn create(
        &self,
        p: &Peer,
        m: C2sRoomCreate,
        practice: Option<u32>,
    ) -> Result<(), Code> {
        let mut dir = self.dir.write().await;
        Self::prune(&mut dir);
        if !Self::current(&dir, p) || dir.membership.contains_key(&p.uid()) || dir.queued(p.uid()) {
            return Err(Code::BadState);
        }
        let config = RoomConfig::from_create(&m)?;
        if practice.is_some_and(|level| level > 3)
            || m.bot_level > 3
            || (!config.is_bots_allowed && (m.bot_level != 0 || practice.is_some()))
        {
            return Err(Code::BadAction);
        }
        let (id, room) = self.new_room(&dir, p, config)?;
        let command = match practice {
            Some(level) => Command::Practice(level),
            None if m.bot_level != 0 => Command::BotDifficulty(m.bot_level),
            None => Command::Online(p.clone()),
        };
        // 首条命令先入队，再公开房号，避免换线抢在开桌前面。
        let ready = room.try_enqueue(p.clone(), command)?;
        dir.membership.insert(p.uid(), id.clone());
        dir.rooms.insert(id.clone(), room.clone());
        drop(dir);
        if let Err(e) = ready.await.unwrap_or(Err(Code::NotFound)) {
            self.discard_unopened(&id, &room).await;
            return Err(e);
        }
        Ok(())
    }
    async fn discard_unopened(&self, id: &str, room: &RoomHandle) {
        let mut dir = self.dir.write().await;
        if dir.rooms.get(id).is_some_and(|r| r.same(room)) {
            dir.membership.retain(|_, r| r != id);
            dir.rooms.remove(id);
        }
    }
    #[cfg(test)]
    pub async fn join(&self, p: &Peer, id: &str, accept_sixteen: bool) -> Result<(), Code> {
        self.join_with_password(p, id, accept_sixteen, String::new())
            .await
    }
    pub async fn join_with_password(
        &self,
        p: &Peer,
        id: &str,
        accept_sixteen: bool,
        password: String,
    ) -> Result<(), Code> {
        self.join_with(
            p,
            id,
            Command::Join {
                peer: p.clone(),
                accept_sixteen,
                password,
            },
        )
        .await
    }
    pub async fn watch(&self, p: &Peer, req: C2sWatch, seq: u32) -> Result<(), Code> {
        let id = req.room_id.trim();
        let mode = WatchMode::try_from(req.mode).map_err(|_| Code::BadAction)?;
        let cmd = Command::Watch {
            mode,
            seq,
            join: !id.is_empty(),
            password: req.password,
        };
        if id.is_empty() {
            self.route(p, cmd).await
        } else {
            self.join_with(p, id, cmd).await
        }
    }
    async fn join_with(&self, p: &Peer, id: &str, cmd: Command) -> Result<(), Code> {
        let mut dir = self.dir.write().await;
        if !Self::current(&dir, p)
            || dir.membership.get(&p.uid()).is_some_and(|old| old != id)
            || dir.queued(p.uid())
        {
            return Err(Code::BadState);
        }
        let room = dir.rooms.get(id).ok_or(Code::NotFound)?.clone();
        let rx = room.try_enqueue(p.clone(), cmd)?;
        let new = dir.membership.insert(p.uid(), id.to_owned()).is_none();
        drop(dir);
        let result = rx.await.unwrap_or(Err(Code::NotFound));
        if result.is_err() && new {
            self.update(
                id,
                &room,
                Update {
                    removed: vec![p.uid()],
                    closed: room.is_closed(),
                },
            )
            .await;
        }
        result.map(|_| ())
    }
    pub async fn route(&self, p: &Peer, cmd: Command) -> Result<(), Code> {
        let dir = self.dir.read().await;
        if !Self::current(&dir, p) {
            return Err(Code::AuthFail);
        }
        let (id, room) = Self::room(&dir, p.uid())?;
        // 保留同一房间成员事件的投递顺序，IO 确认不得阻塞其他桌。
        if matches!(
            cmd,
            Command::Leave | Command::Kick(_) | Command::Dissolve(_)
        ) {
            let rx = room.try_enqueue(p.clone(), cmd)?;
            drop(dir);
            self.update(&id, &room, rx.await.map_err(|_| Code::NotFound)??)
                .await;
        } else {
            drop(dir);
            room.request(p.clone(), cmd).await?;
        }
        Ok(())
    }
    pub async fn matchmaking(
        &self,
        p: &Peer,
        join: bool,
        seq: u32,
        sixteen: bool,
    ) -> Result<(), Code> {
        let mut dir = self.dir.write().await;
        Self::prune(&mut dir);
        let uid = p.uid();
        if !Self::current(&dir, p) || dir.membership.contains_key(&uid) {
            return Err(Code::BadState);
        }
        if let Some(hands) = dir.ranked_hands(uid) {
            if join {
                return Err(Code::BadState);
            }
            dir.ranked.retain(|e| e.uid != uid);
            p.send(ranked::state(seq, hands, false));
            return Ok(());
        }
        if !join {
            dir.queue.retain(|&(id, _)| id != uid);
        } else if let Some(&(_, mode)) = dir.queue.iter().find(|&&(id, _)| id == uid) {
            if mode != sixteen {
                return Err(Code::BadState);
            }
        } else {
            let mut group: Vec<_> = dir
                .queue
                .iter()
                .filter(|&&(_, mode)| mode == sixteen)
                .filter_map(|(id, _)| dir.peers.get(id).cloned())
                .take(3)
                .collect();
            if group.len() == 3 {
                group.push(p.clone());
                let group: [Peer; 4] = group.try_into().map_err(|_| Code::BadState)?;
                let owner = group[0].clone();
                let (id, room) =
                    self.new_room(&dir, &owner, RoomConfig::for_matchmaking(sixteen))?;
                let ready = room.try_enqueue(owner, Command::Match(group.clone()))?;
                for player in &group {
                    dir.membership.insert(player.uid(), id.clone());
                    dir.queue.retain(|&(u, _)| u != player.uid());
                }
                dir.rooms.insert(id.clone(), room.clone());
                drop(dir);
                let result = ready.await.unwrap_or(Err(Code::NotFound));
                if result.is_err() {
                    self.discard_unopened(&id, &room).await;
                }
                for player in group {
                    player.send(Envelope::with_body(
                        0,
                        Cmd::S2cMatchState,
                        Code::Ok,
                        &S2cMatchState {
                            queued: false,
                            sixteen,
                            ..Default::default()
                        },
                    ));
                }
                result?;
                return Ok(());
            }
            dir.queue.push_back((uid, sixteen));
        }
        p.send(Envelope::with_body(
            seq,
            Cmd::S2cMatchState,
            Code::Ok,
            &S2cMatchState {
                queued: join,
                sixteen,
                ..Default::default()
            },
        ));
        Ok(())
    }
    pub async fn chat(&self, p: &Peer, m: C2sChat) -> Result<(), Code> {
        let dir = self.dir.read().await;
        if !Self::current(&dir, p) {
            return Err(Code::AuthFail);
        }
        let room = Self::room(&dir, p.uid()).ok();
        drop(dir);
        if let Some((_, r)) = room {
            r.request(
                p.clone(),
                Command::Chat {
                    room_only: m.room_only,
                    text: m.text.clone(),
                },
            )
            .await?;
        } else if m.room_only {
            return Err(Code::BadState);
        }
        if !m.room_only {
            self.broadcast(Envelope::with_body(
                0,
                Cmd::S2cChat,
                Code::Ok,
                &S2cChat {
                    uid: p.uid(),
                    text: m.text,
                    name: p.name().into(),
                    room_id: String::new(),
                },
            ))
            .await;
        }
        Ok(())
    }
    pub async fn peer(&self, uid: i64) -> Option<Peer> {
        self.dir.read().await.peers.get(&uid).cloned()
    }
    pub async fn broadcast(&self, env: Envelope) {
        let encoded = crate::network::peer::encode_envelope(&env);
        for peer in self.dir.read().await.peers.values() {
            peer.send_encoded(encoded.clone());
        }
    }
    pub async fn push_friends(&self, uid: i64, mut sync: S2cFriendSync) {
        let dir = self.dir.read().await;
        if let Some(p) = dir.peers.get(&uid) {
            for item in sync.friends.iter_mut().chain(&mut sync.pending) {
                item.online = dir.peers.contains_key(&item.uid);
            }
            p.send(Envelope::with_body(0, Cmd::S2cFriendSync, Code::Ok, &sync));
        }
    }
    pub async fn close(&self) {
        let mut dir = self.dir.write().await;
        dir.closing = true;
        for p in dir.peers.values() {
            p.close();
        }
        dir.peers.clear();
        dir.membership.clear();
        dir.queue.clear();
        dir.ranked.clear();
        let rooms = std::mem::take(&mut dir.rooms);
        drop(dir);
        futures_util::future::join_all(rooms.values().map(RoomHandle::stop)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn busy_table() -> (Lobby, Peer, Peer, String, RoomHandle) {
        let lobby = Lobby::new(Backend::Memory, 2);
        let (owner, _owner_rx, _) = Peer::new(1, "owner".into());
        let (other, _other_rx, _) = Peer::new(2, "other".into());
        lobby.connect(owner.clone(), 1, SessionGuard::Test).await;
        lobby.connect(other.clone(), 1, SessionGuard::Test).await;
        lobby
            .create(&owner, C2sRoomCreate::default(), None)
            .await
            .unwrap();
        let (id, room) = Lobby::room(&*lobby.dir.read().await, owner.uid()).unwrap();
        room.fill_mailbox_for_test();
        (lobby, owner, other, id, room)
    }

    #[tokio::test]
    async fn full_mailbox_rejects_joins_and_votes_without_reserving_a_seat_or_blocking_the_lobby() {
        use std::task::Poll;
        let (lobby, owner, guest, id, _) = busy_table().await;
        let mut join = std::pin::pin!(lobby.join(&guest, &id, false));
        assert_eq!(
            futures_util::poll!(join.as_mut()),
            Poll::Ready(Err(Code::RateLimited))
        );
        let mut watch = std::pin::pin!(lobby.watch(
            &guest,
            C2sWatch {
                room_id: id.clone(),
                mode: WatchMode::Delayed.into(),
                ..Default::default()
            },
            2
        ));
        assert_eq!(
            futures_util::poll!(watch.as_mut()),
            Poll::Ready(Err(Code::RateLimited))
        );
        let mut vote =
            std::pin::pin!(lobby.route(&owner, Command::Dissolve(C2sDissolve::default())));
        assert_eq!(
            futures_util::poll!(vote.as_mut()),
            Poll::Ready(Err(Code::RateLimited))
        );
        let dir = lobby.dir.try_write().expect("one table held the directory");
        assert_eq!(dir.membership.get(&owner.uid()), Some(&id));
        assert!(!dir.membership.contains_key(&guest.uid()));
        drop(dir);
        lobby
            .create(&guest, C2sRoomCreate::default(), None)
            .await
            .unwrap();
        assert_eq!(lobby.overview().await.rooms.len(), 2);
        lobby.close().await;
    }

    #[tokio::test]
    async fn full_mailbox_reconnect_and_disconnect_leave_other_tables_responsive() {
        let (lobby, owner, guest, _id, room) = busy_table().await;
        let (next, _rx, _) = Peer::new(owner.uid(), "next".into());
        let mut connect = std::pin::pin!(lobby.connect(next.clone(), 2, SessionGuard::Test));
        assert!(futures_util::poll!(connect.as_mut()).is_pending());
        assert!(lobby.dir.try_write().is_ok(), "reconnect held directory");
        lobby
            .create(&guest, C2sRoomCreate::default(), None)
            .await
            .unwrap();
        connect.await;
        assert!(!lobby.disconnect(&owner).await);
        room.fill_mailbox_for_test();
        let mut drop_session = std::pin::pin!(lobby.disconnect(&next));
        assert!(futures_util::poll!(drop_session.as_mut()).is_pending());
        assert!(lobby.dir.try_write().is_ok(), "disconnect held directory");
        assert!(drop_session.await);
        assert!(!lobby.active(&next).await);
        assert!(lobby.active(&guest).await);
        assert_eq!(lobby.overview().await.rooms.len(), 1);
        lobby.close().await;
    }

    #[tokio::test]
    async fn failed_open_cannot_remove_a_new_table_reusing_the_room_id() {
        let (lobby, owner, guest, id, room) = busy_table().await;
        let stale = RoomHandle::spawn(
            id.clone(),
            guest,
            RoomConfig {
                turn_sec: 10,
                extra_sec: 20,
                game_mode: RoomGameMode::Single,
                clock_preset: ClockPreset::Custom,
                is_legacy_sixteen: false,
                ..RoomConfig::default_single()
            },
            Backend::Memory,
            Some(Duration::from_millis(250)),
        );
        lobby.discard_unopened(&id, &stale).await;
        let current = Lobby::room(&*lobby.dir.read().await, owner.uid()).unwrap();
        assert!(current.1.same(&room));
        lobby.discard_unopened(&id, &room).await;
        let dir = lobby.dir.read().await;
        assert!(dir.membership.is_empty() && dir.rooms.is_empty());
        drop(dir);
        stale.stop().await;
        room.stop().await;
    }

    #[tokio::test]
    async fn late_online_from_a_replaced_socket_cannot_take_over_the_room() {
        let (lobby, owner, _guest, _, room) = busy_table().await;
        let (latest, _rx, _) = Peer::new(owner.uid(), "latest".into());
        lobby.connect(latest.clone(), 2, SessionGuard::Test).await;
        assert!(owner.replaced());
        let _ = room.request(owner.clone(), Command::Online(owner)).await;
        lobby
            .route(&latest, Command::Sit(0))
            .await
            .expect("latest peer owns the seat");
        lobby.close().await;
    }
    #[tokio::test]
    async fn old_disconnect_preserves_new_connection_and_queued_users_can_cancel() {
        let lobby = Lobby::new(Backend::Memory, 2);
        let (old, _rx, _) = Peer::new(1, "one".into());
        let (new, _rx2, _) = Peer::new(1, "one".into());
        lobby.connect(old.clone(), 1, SessionGuard::Test).await;
        lobby.matchmaking(&old, true, 2, false).await.unwrap();
        lobby.connect(new.clone(), 3, SessionGuard::Test).await;
        assert!(!lobby.disconnect(&old).await);
        assert!(lobby.active(&new).await);
        lobby.matchmaking(&new, false, 4, false).await.unwrap();
        assert!(lobby.dir.read().await.queue.is_empty());
    }
    #[tokio::test]
    async fn separate_queues_disable_ranked_chat_and_lock_intermission_seats() {
        let lobby = Lobby::new(Backend::Memory, 3);
        let mut players = Vec::new();
        let mut rxs = Vec::new();
        for uid in 1..=5 {
            let (p, rx, _) = Peer::new(uid, uid.to_string());
            lobby.connect(p.clone(), 1, SessionGuard::Test).await;
            lobby.matchmaking(&p, true, 2, uid != 2).await.unwrap();
            players.push(p);
            rxs.push(rx);
        }
        assert_eq!(lobby.dir.read().await.queue, [(2, false)]);
        let owner = &players[0];
        let mut deal = None;
        while let Ok(env) = rxs[0].try_recv() {
            if env.cmd == Cmd::S2cDeal as i32 {
                deal = Some(env.decode_body::<S2cDeal>().unwrap());
            }
        }
        let deal = deal.unwrap();
        let view = deal.competition.unwrap();
        assert!(view.ranked);
        assert_eq!(view.players, [1, 3, 4, 5]);
        let chat = C2sChat {
            text: b"hi".to_vec(),
            room_only: true,
        };
        assert_eq!(lobby.chat(owner, chat.clone()).await, Err(Code::PermDenied));
        assert_eq!(
            lobby
                .chat(
                    owner,
                    C2sChat {
                        room_only: false,
                        ..chat.clone()
                    }
                )
                .await,
            Err(Code::PermDenied)
        );
        lobby
            .route(
                owner,
                Command::Action(C2sAction {
                    turn_id: deal.turn_id,
                    r#type: ActionType::ActHu as i32,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            lobby.route(owner, Command::Kick(3)).await,
            Err(Code::BadState)
        );
        assert_eq!(
            lobby.route(owner, Command::Start).await,
            Err(Code::BadState)
        );
        lobby.chat(owner, chat).await.unwrap();
        let mut found = false;
        while let Ok(env) = rxs[0].try_recv() {
            if env.cmd == Cmd::S2cRoomState as i32 {
                let state = env.decode_body::<S2cRoomState>().unwrap();
                found = (1..=10000).contains(&state.next_hand_ms);
            }
        }
        assert!(found);
        while let Ok(env) = rxs[1].try_recv() {
            assert_ne!(env.cmd, Cmd::S2cChat as i32);
        }
        lobby.close().await;
    }
    #[tokio::test]
    async fn rejected_legacy_join_releases_only_the_pending_membership() {
        let lobby = Lobby::new(Backend::Memory, 2);
        let (a, mut a_rx, _) = Peer::new(1, "owner".into());
        let (b, _b_rx, _) = Peer::new(2, "other".into());
        lobby.connect(a.clone(), 1, SessionGuard::Test).await;
        lobby.connect(b.clone(), 1, SessionGuard::Test).await;
        lobby
            .create(
                &a,
                C2sRoomCreate {
                    sixteen: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        a_rx.recv().await.unwrap();
        let id = a_rx
            .recv()
            .await
            .unwrap()
            .decode_body::<S2cRoomState>()
            .unwrap()
            .room_id;
        assert_eq!(lobby.join(&b, &id, false).await, Err(Code::BadState));
        assert!(!lobby.dir.read().await.membership.contains_key(&b.uid()));
        lobby.join(&b, &id, true).await.unwrap();
        assert_eq!(lobby.join(&b, &id, false).await, Err(Code::BadState));
        lobby.route(&b, Command::Sit(1)).await.unwrap();
        lobby.route(&a, Command::Kick(b.uid())).await.unwrap();
        assert_eq!(lobby.route(&b, Command::Sit(1)).await, Err(Code::BadState));
        lobby.close().await;
    }
    #[tokio::test]
    async fn default_room_uses_20_plus_60_decision_clock() {
        let lobby = Lobby::new(Backend::Memory, 2);
        let (owner, mut owner_rx, _) = Peer::new(1, "owner".into());
        let (custom, mut custom_rx, _) = Peer::new(2, "custom".into());
        lobby.connect(owner.clone(), 1, SessionGuard::Test).await;
        lobby.connect(custom.clone(), 1, SessionGuard::Test).await;
        lobby
            .create(&owner, C2sRoomCreate::default(), None)
            .await
            .unwrap();
        let mut default_state = None;
        while let Ok(env) = owner_rx.try_recv() {
            if env.cmd == Cmd::S2cRoomState as i32 {
                default_state = Some(env.decode_body::<S2cRoomState>().unwrap());
            }
        }
        let default_state = default_state.expect("expected default room state");
        assert_eq!(default_state.turn_sec, 20);
        assert_eq!(default_state.extra_sec, 60);

        lobby
            .create(
                &custom,
                C2sRoomCreate {
                    turn_sec: 15,
                    extra_sec: 45,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let mut custom_state = None;
        while let Ok(env) = custom_rx.try_recv() {
            if env.cmd == Cmd::S2cRoomState as i32 {
                custom_state = Some(env.decode_body::<S2cRoomState>().unwrap());
            }
        }
        let custom_state = custom_state.expect("expected custom room state");
        assert_eq!(custom_state.turn_sec, 15);
        assert_eq!(custom_state.extra_sec, 45);
        lobby.close().await;
    }

    #[tokio::test]
    async fn room_settings_presets_custom_validation_and_game_modes_work_in_lobby() {
        let lobby = Lobby::new(Backend::Memory, 8);
        let mut next_uid = 1i64;
        let last_state = |rx: &mut crate::network::peer::TestInbox| {
            let mut found = None;
            while let Ok(env) = rx.try_recv() {
                if env.cmd == Cmd::S2cRoomState as i32 {
                    found = Some(env.decode_body::<S2cRoomState>().unwrap());
                }
            }
            found.expect("expected S2cRoomState")
        };

        for (preset, turn, extra, mode, hands) in [
            (ClockPreset::Standard, 20, 60, RoomGameMode::Single, 1),
            (ClockPreset::NoReserve, 20, 0, RoomGameMode::East, 4),
            (ClockPreset::Fast, 5, 60, RoomGameMode::South, 8),
            (ClockPreset::Long, 200, 200, RoomGameMode::Full, 16),
            (ClockPreset::Custom, 5, 0, RoomGameMode::East, 4),
        ] {
            let (owner, mut rx, _) = Peer::new(next_uid, format!("u{next_uid}"));
            next_uid += 1;
            lobby.connect(owner.clone(), 1, SessionGuard::Test).await;
            lobby
                .create(
                    &owner,
                    C2sRoomCreate {
                        settings: Some(RoomSettings {
                            clock_preset: preset.into(),
                            turn_sec: if preset == ClockPreset::Custom {
                                turn
                            } else {
                                0
                            },
                            extra_sec: if preset == ClockPreset::Custom {
                                extra
                            } else {
                                0
                            },
                            game_mode: mode.into(),
                            total_hands: 0,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
            let st = last_state(&mut rx);
            assert_eq!(st.turn_sec, turn);
            assert_eq!(st.extra_sec, extra);
            assert_eq!(st.sixteen, hands == 16);
            let s = st.settings.unwrap();
            assert_eq!(s.clock_preset, preset as i32);
            assert_eq!(s.turn_sec, turn);
            assert_eq!(s.extra_sec, extra);
            assert_eq!(s.game_mode, mode as i32);
            assert_eq!(s.total_hands, hands);
        }

        // Invalid custom settings must fail cleanly without creating rooms or memberships.
        let (bad, _bad_rx, _) = Peer::new(next_uid, "bad".into());
        lobby.connect(bad.clone(), 1, SessionGuard::Test).await;
        assert_eq!(
            lobby
                .create(
                    &bad,
                    C2sRoomCreate {
                        settings: Some(RoomSettings {
                            clock_preset: ClockPreset::Custom.into(),
                            turn_sec: 4,
                            extra_sec: 0,
                            game_mode: RoomGameMode::Single.into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None,
                )
                .await,
            Err(Code::BadAction)
        );
        // East mode rejects bots at creation time.
        assert_eq!(
            lobby
                .create(
                    &bad,
                    C2sRoomCreate {
                        bot_level: 2,
                        settings: Some(RoomSettings {
                            game_mode: RoomGameMode::East.into(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None,
                )
                .await,
            Err(Code::BadAction)
        );
        assert!(!lobby.dir.read().await.membership.contains_key(&bad.uid()));
        assert_eq!(lobby.overview().await.room_count, 5);
        lobby.close().await;
    }

    #[tokio::test]
    async fn four_players_match_once_and_receive_private_deals() {
        let lobby = Lobby::new(Backend::Memory, 2);
        let mut receivers = Vec::new();
        for uid in 1..=4 {
            let (p, rx, _) = Peer::new(uid, uid.to_string());
            receivers.push(rx);
            lobby.connect(p.clone(), 1, SessionGuard::Test).await;
            lobby.matchmaking(&p, true, 2, false).await.unwrap();
        }
        for (seat, rx) in receivers.iter_mut().enumerate() {
            let mut deals = Vec::new();
            while let Ok(env) = rx.try_recv() {
                if env.cmd == Cmd::S2cDeal as i32 {
                    deals.push(env.decode_body::<S2cDeal>().unwrap());
                }
            }
            assert_eq!(deals.len(), 1);
            assert_eq!(deals[0].seat, seat as u32);
        }
        assert_eq!(lobby.dir.read().await.rooms.len(), 1);
    }

    #[tokio::test]
    async fn lobby_enforces_password_chat_watch_and_disallow_bots_settings() {
        let lobby = Lobby::new(Backend::Memory, 4);
        let (owner, mut owner_rx, _) = Peer::new(1, "owner".into());
        let (guest, _guest_rx, _) = Peer::new(2, "guest".into());
        lobby.connect(owner.clone(), 1, SessionGuard::Test).await;
        lobby.connect(guest.clone(), 1, SessionGuard::Test).await;

        assert_eq!(
            lobby
                .create(
                    &owner,
                    C2sRoomCreate {
                        bot_level: 2,
                        settings: Some(RoomSettings {
                            allow_bots: Some(false),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    None
                )
                .await,
            Err(Code::BadAction)
        );

        lobby
            .create(
                &owner,
                C2sRoomCreate {
                    settings: Some(RoomSettings {
                        watch_policy: WatchPolicy::Disabled.into(),
                        chat_policy: ChatPolicy::Disabled.into(),
                        allow_bots: Some(false),
                        ..Default::default()
                    }),
                    password: "secret".into(),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let mut room_id = String::new();
        while let Ok(env) = owner_rx.try_recv() {
            if env.cmd == Cmd::S2cRoomState as i32 {
                let st = env.decode_body::<S2cRoomState>().unwrap();
                room_id = st.room_id;
                assert!(st.settings.unwrap().has_password);
            }
        }
        assert_eq!(
            lobby
                .chat(
                    &owner,
                    C2sChat {
                        text: b"hi".to_vec(),
                        room_only: true
                    }
                )
                .await,
            Err(Code::PermDenied)
        );
        assert_eq!(
            lobby
                .join_with_password(&guest, &room_id, false, "wrong".into())
                .await,
            Err(Code::PermDenied)
        );
        assert_eq!(
            lobby
                .watch(
                    &guest,
                    C2sWatch {
                        mode: WatchMode::Delayed.into(),
                        room_id: room_id.clone(),
                        password: "secret".into(),
                    },
                    2
                )
                .await,
            Err(Code::PermDenied)
        );
        lobby
            .join_with_password(&guest, &room_id, false, "secret".into())
            .await
            .unwrap();
        lobby.close().await;
    }
}
