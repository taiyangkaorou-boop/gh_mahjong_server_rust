//! 单房间任务，串行处理成员、动作和到期事件。
use super::state_machine::{Game, SeatFrame};
use crate::{
    network::peer::Peer,
    proto::*,
    storage::{MatchRecord, ReplayFrame},
};
use prost::Message;
use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tracing::error;

pub(crate) enum Command {
    Join(Peer),
    Sit(u32),
    Ready(bool),
    Kick(i64),
    Start,
    Leave,
    Offline,
    Online(Peer),
    Action(C2sAction),
    Snapshot(u32),
    Invite(Peer),
    Match([Peer; 4]),
    Practice,
}
pub(crate) struct Update {
    pub removed: Vec<i64>,
    pub closed: bool,
}
impl Update {
    fn none() -> Self {
        Self {
            removed: vec![],
            closed: false,
        }
    }
}
enum Request {
    Player {
        peer: Peer,
        cmd: Command,
        reply: oneshot::Sender<Result<Update, Code>>,
    },
    Admin {
        fill: bool,
        reply: oneshot::Sender<Result<RoomView, Code>>,
    },
}
#[derive(serde::Serialize)]
pub(crate) struct RoomView {
    room_id: String,
    owner: i64,
    phase: u32,
    seats: Vec<SeatView>,
    added: usize,
}
#[derive(serde::Serialize)]
struct SeatView {
    seat: usize,
    uid: i64,
    name: String,
    ready: bool,
    bot: bool,
}
#[derive(Clone)]
pub(crate) struct RoomHandle(mpsc::Sender<Request>);
impl RoomHandle {
    pub fn spawn(
        id: String,
        owner: Peer,
        free: Duration,
        reserve: Duration,
        writer: mpsc::Sender<MatchRecord>,
    ) -> Self {
        let (tx, rx) = mpsc::channel(256);
        let mut room = Room {
            id,
            owner: owner.uid(),
            members: HashMap::from([(owner.uid(), owner)]),
            offline: HashSet::new(),
            seats: [0; 4],
            ready: [false; 4],
            game: None,
            practice_test: false,
            free,
            reserve,
            writer,
        };
        tokio::spawn(async move {
            room.run(rx).await;
        });
        Self(tx)
    }
    pub async fn request(&self, peer: Peer, cmd: Command) -> Result<Update, Code> {
        let (reply, rx) = oneshot::channel();
        self.0
            .send(Request::Player { peer, cmd, reply })
            .await
            .map_err(|_| Code::NotFound)?;
        rx.await.map_err(|_| Code::NotFound)?
    }
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
    pub async fn admin(&self, fill: bool) -> Result<RoomView, Code> {
        let (reply, rx) = oneshot::channel();
        self.0
            .send(Request::Admin { fill, reply })
            .await
            .map_err(|_| Code::NotFound)?;
        rx.await.map_err(|_| Code::NotFound)?
    }
}
struct Round {
    game: Game,
    started: Instant,
    id: String,
    frames: [Vec<ReplayFrame>; 4],
    slot: mpsc::OwnedPermit<MatchRecord>,
}
struct Room {
    id: String,
    owner: i64,
    members: HashMap<i64, Peer>,
    offline: HashSet<i64>,
    seats: [i64; 4],
    ready: [bool; 4],
    game: Option<Round>,
    practice_test: bool,
    free: Duration,
    reserve: Duration,
    writer: mpsc::Sender<MatchRecord>,
}
impl Room {
    async fn run(&mut self, mut rx: mpsc::Receiver<Request>) {
        loop {
            let now = Instant::now();
            let auto = self.seats.map(|uid| uid < 0 || self.offline.contains(&uid));
            let next = self
                .game
                .as_ref()
                .and_then(|r| r.game.next_wakeup(auto, now));
            let request = if let Some(deadline) = next {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(deadline.into()) => {
                        if let Err(e) = self.advance_timer(Instant::now()) {
                            error!(room_id = %self.id, match_id = self.game.as_ref().map(|r| r.id.as_str()), error = %e, "room timer failed");
                            return;
                        }
                        if self.abandoned() { return; }
                        continue;
                    },
                    request = rx.recv() => request,
                }
            } else {
                rx.recv().await
            };
            let (peer, cmd, reply) = match request {
                Some(Request::Admin { fill, reply }) => {
                    let _ = reply.send(self.admin(fill));
                    continue;
                }
                Some(Request::Player { peer, cmd, reply }) => (peer, cmd, reply),
                None => break,
            };
            let result = self.handle(peer, cmd);
            let close = result.as_ref().is_ok_and(|u| u.closed);
            let _ = reply.send(result);
            if close || self.abandoned() {
                break;
            }
        }
    }
    fn advance_timer(&mut self, now: Instant) -> Result<(), super::state_machine::GameError> {
        use super::state_machine::GameError;
        let round = self.game.as_mut().ok_or(GameError::BadAction)?;
        let bot = (0..4).find(|&s| self.seats[s] < 0 && round.game.awaiting(s));
        let frames = if let Some(seat) = bot {
            let view = round.game.snapshot(seat, now)?;
            let action = if self.practice_test {
                super::bot::practice_action(&view)
            } else {
                super::bot::decide(&view)?
            }
            .ok_or(GameError::BadAction)?;
            round.game.apply(seat, action, now)?
        } else {
            round
                .game
                .tick(self.seats.map(|uid| self.offline.contains(&uid)), now)?
        };
        self.emit(frames, now);
        Ok(())
    }
    fn abandoned(&self) -> bool {
        self.game.is_none() && self.members.keys().all(|uid| self.offline.contains(uid))
    }
    fn admin(&mut self, fill: bool) -> Result<RoomView, Code> {
        let mut added = 0;
        if fill {
            self.waiting()?;
            added = self.fill_empty_seats()?;
            if added == 0 {
                return Err(Code::RoomFull);
            }
            self.broadcast();
        }
        let st = self.state(String::new());
        Ok(RoomView {
            room_id: st.room_id,
            owner: st.owner,
            phase: st.phase,
            added,
            seats: st
                .seats
                .into_iter()
                .enumerate()
                .map(|(seat, p)| SeatView {
                    seat,
                    uid: p.uid,
                    name: p.name,
                    ready: p.ready,
                    bot: p.uid < 0,
                })
                .collect(),
        })
    }
    fn fill_empty_seats(&mut self) -> Result<usize, Code> {
        let id = self.id.parse::<i64>().map_err(|_| Code::BadState)?;
        let mut added = 0;
        for (seat, uid) in self.seats.iter_mut().enumerate() {
            if *uid == 0 {
                *uid = -(1 + 4 * id + seat as i64);
                self.ready[seat] = true;
                added += 1;
            }
        }
        Ok(added)
    }
    fn state(&self, hint: String) -> S2cRoomState {
        S2cRoomState {
            room_id: self.id.clone(),
            owner: self.owner,
            phase: self.game.as_ref().map_or(0, |r| r.game.phase()),
            seats: self
                .seats
                .iter()
                .enumerate()
                .map(|(s, &uid)| SeatInfo {
                    uid,
                    name: if uid < 0 {
                        format!("电脑{}", s + 1)
                    } else {
                        self.members
                            .get(&uid)
                            .map_or(String::new(), |p| p.name().to_owned())
                    },
                    ready: self.ready[s],
                    online: uid != 0 && !self.offline.contains(&uid),
                })
                .collect(),
            invite_hint: hint,
            practice_test: self.practice_test,
            turn_sec: self.free.as_secs() as u32,
            extra_sec: self.reserve.as_secs() as u32,
        }
    }
    fn broadcast(&self) {
        let env = Envelope::with_body(0, Cmd::S2cRoomState, Code::Ok, &self.state(String::new()));
        for peer in self.members.values() {
            peer.send(env.clone());
        }
    }
    fn seat(&self, uid: i64) -> Result<usize, Code> {
        self.seats
            .iter()
            .position(|&id| id == uid)
            .ok_or(Code::PermDenied)
    }
    fn waiting(&self) -> Result<(), Code> {
        if self.game.is_some() {
            Err(Code::BadState)
        } else {
            Ok(())
        }
    }
    fn owner(&self, uid: i64) -> Result<(), Code> {
        if self.owner == uid {
            Ok(())
        } else {
            Err(Code::PermDenied)
        }
    }
    fn start(&mut self, announce_matched_room: bool) -> Result<(), Code> {
        self.waiting()?;
        if self.seats.contains(&0) || self.ready.contains(&false) {
            return Err(Code::BadState);
        }
        // 在发牌前预留落库位置，结算时无需等待数据库或丢弃结果。
        let slot = self
            .writer
            .clone()
            .try_reserve_owned()
            .map_err(|_| Code::BadState)?;
        let now = Instant::now();
        let (game, frames) = Game::deal(
            Game::shuffled_wall(&mut rand::rng()),
            now,
            self.free,
            self.reserve,
        )
        .map_err(|_| Code::BadState)?;
        let round = Round {
            game,
            started: now,
            id: format!("{:032x}", rand::random::<u128>()),
            frames: Default::default(),
            slot,
        };
        if announce_matched_room {
            self.broadcast();
        }
        tracing::info!(room_id = %self.id, match_id = %round.id, players = ?self.seats, "game started");
        self.game = Some(round);
        self.emit(frames, now);
        Ok(())
    }
    fn emit(&mut self, frames: Vec<SeatFrame>, now: Instant) {
        let Some(r) = &mut self.game else {
            return;
        };
        for SeatFrame {
            seat,
            mut envelope,
            replay_tile,
        } in frames
        {
            if envelope.cmd == Cmd::S2cSettle as i32
                && let Some(result) = r.game.settlement.as_mut()
            {
                result.match_id.clone_from(&r.id);
                envelope = Envelope::with_body(0, Cmd::S2cSettle, Code::Ok, result);
            }
            r.frames[seat].push(ReplayFrame {
                at_ms: now.duration_since(r.started).as_millis() as u64,
                envelope: envelope.encode_to_vec(),
                private_tile: replay_tile.map(|tile| tile.wire()),
            });
            if !self.offline.contains(&self.seats[seat])
                && let Some(peer) = self.members.get(&self.seats[seat])
            {
                peer.send(envelope);
            }
        }
        if r.game.settlement.is_some()
            && let Some(round) = self.game.take()
            && let Some(result) = round.game.settlement
        {
            let scores = std::array::from_fn(|s| result.scores[s]);
            tracing::info!(room_id = %self.id, match_id = %round.id, hu_kind = result.hu_kind,
                fan = result.fan, scores = ?scores, "game settled");
            round.slot.send(MatchRecord {
                id: round.id,
                room: self.id.clone(),
                players: self.seats,
                scores,
                hu_kind: result.hu_kind,
                fan: result.fan,
                frames: round.frames,
            });
            self.ready = self.seats.map(|uid| uid < 0);
            self.broadcast();
        }
    }
    fn handle(&mut self, peer: Peer, cmd: Command) -> Result<Update, Code> {
        let uid = peer.uid();
        if !matches!(cmd, Command::Join(_) | Command::Online(_))
            && !self
                .members
                .get(&uid)
                .is_some_and(|member| member.same(&peer))
        {
            return Err(Code::PermDenied);
        }
        let mut update = Update::none();
        match cmd {
            Command::Join(p) => {
                if self.members.len() >= 8 && !self.members.contains_key(&uid) {
                    return Err(Code::RoomFull);
                }
                self.members.insert(uid, p);
                self.offline.remove(&uid);
                self.broadcast();
            }
            Command::Online(p) => {
                if !self.members.contains_key(&uid) {
                    return Err(Code::NotFound);
                }
                self.members.insert(uid, p.clone());
                self.offline.remove(&uid);
                p.send(Envelope::with_body(
                    0,
                    Cmd::S2cRoomState,
                    Code::Ok,
                    &self.state(String::new()),
                ));
            }
            Command::Sit(seat) => {
                self.waiting()?;
                let s = seat as usize;
                let old = *self.seats.get(s).ok_or(Code::BadState)?;
                if old != 0 && old != uid {
                    return Err(Code::RoomFull);
                }
                if let Ok(i) = self.seat(uid) {
                    self.seats[i] = 0;
                    self.ready[i] = false;
                }
                self.seats[s] = uid;
                self.ready[s] = false;
                self.broadcast();
            }
            Command::Ready(value) => {
                self.waiting()?;
                let s = self.seat(uid)?;
                self.ready[s] = value;
                self.broadcast();
            }
            Command::Kick(target) => {
                self.owner(uid)?;
                self.waiting()?;
                if target == uid {
                    return Err(Code::PermDenied);
                }
                self.remove(target);
                update.removed.push(target);
                self.broadcast();
            }
            Command::Offline | Command::Leave => {
                if self.game.is_some() {
                    if matches!(cmd, Command::Offline) && self.seat(uid).is_ok() {
                        self.offline.insert(uid);
                    }
                    if matches!(cmd, Command::Offline) && self.seat(uid).is_err() {
                        self.remove(uid);
                        update.removed.push(uid);
                    }
                } else if uid == self.owner {
                    update.removed = self.members.keys().copied().collect();
                    update.closed = true;
                } else {
                    self.remove(uid);
                    update.removed.push(uid);
                    self.broadcast();
                }
            }
            Command::Start => {
                self.owner(uid)?;
                self.start(false)?;
            }
            Command::Practice => {
                self.owner(uid)?;
                self.waiting()?;
                self.seats[0] = uid;
                self.ready[0] = true;
                self.fill_empty_seats()?;
                self.practice_test = true;
                self.start(true)?;
            }
            Command::Match(peers) => {
                self.owner(uid)?;
                self.waiting()?;
                for (s, p) in peers.into_iter().enumerate() {
                    self.seats[s] = p.uid();
                    self.members.insert(p.uid(), p);
                }
                self.ready = [true; 4];
                self.start(true)?;
            }
            Command::Invite(p) => {
                p.send(Envelope::with_body(
                    0,
                    Cmd::S2cRoomState,
                    Code::Ok,
                    &self.state(self.id.clone()),
                ));
            }
            Command::Snapshot(seq) => {
                let s = self.seat(uid)?;
                let r = self.game.as_ref().ok_or(Code::BadState)?;
                let mut snap = r
                    .game
                    .snapshot(s, Instant::now())
                    .map_err(|_| Code::BadState)?;
                snap.room_id.clone_from(&self.id);
                peer.send(Envelope::with_body(
                    seq,
                    Cmd::S2cGameSnapshot,
                    Code::Ok,
                    &snap,
                ));
            }
            Command::Action(act) => {
                let s = self.seat(uid)?;
                let r = self.game.as_mut().ok_or(Code::BadState)?;
                let now = Instant::now();
                let frames = r.game.apply(s, act, now).map_err(|err| match err {
                    super::state_machine::GameError::NotYourTurn => Code::PermDenied,
                    super::state_machine::GameError::Rules(ref e) => {
                        error!(room_id=%self.id, match_id=%r.id, user_id=uid, turn_id=r.game.turn(), error=%e, "rule evaluation failed");
                        Code::BadState
                    }
                    _ => Code::BadState,
                })?;
                self.emit(frames, now);
            }
        }
        Ok(update)
    }
    fn remove(&mut self, uid: i64) {
        self.offline.remove(&uid);
        self.members.remove(&uid);
        if let Ok(s) = self.seat(uid) {
            self.seats[s] = 0;
            self.ready[s] = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn practice_starts_three_bots_and_rejects_a_second_start() {
        let (owner, mut rx, _) = Peer::new(17, "owner".into());
        let (writer, mut jobs) = mpsc::channel(1);
        let room = RoomHandle::spawn(
            "123456".into(),
            owner.clone(),
            Duration::from_secs(10),
            Duration::from_secs(20),
            writer,
        );
        room.request(owner.clone(), Command::Practice)
            .await
            .unwrap();
        let state = rx
            .recv()
            .await
            .unwrap()
            .decode_body::<S2cRoomState>()
            .unwrap();
        assert!(state.practice_test);
        assert_eq!(state.seats[0].uid, 17);
        assert!(
            state.seats[1..]
                .iter()
                .all(|seat| seat.uid < 0 && seat.ready)
        );
        assert_eq!(rx.recv().await.unwrap().cmd, Cmd::S2cDeal as i32);
        assert!(matches!(
            jobs.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            room.request(owner, Command::Practice).await,
            Err(Code::BadState)
        ));
    }
    #[tokio::test]
    async fn closing_a_socket_does_not_dismiss_the_room_during_session_replacement() {
        let (old, _one, _) = Peer::new(1, "owner".into());
        let (new, mut two, _) = Peer::new(1, "owner".into());
        let (writer, _jobs) = mpsc::channel(1);
        let room = RoomHandle::spawn(
            "000001".into(),
            old.clone(),
            Duration::from_secs(10),
            Duration::from_secs(20),
            writer,
        );
        old.close();
        room.request(old.clone(), Command::Sit(0)).await.unwrap();
        room.request(new.clone(), Command::Online(new.clone()))
            .await
            .unwrap();
        assert!(matches!(
            room.request(old, Command::Offline).await,
            Err(Code::PermDenied)
        ));
        assert_eq!(
            two.recv()
                .await
                .unwrap()
                .decode_body::<S2cRoomState>()
                .unwrap()
                .seats[0]
                .uid,
            1
        );
        room.request(new, Command::Ready(true)).await.unwrap();
    }
    #[tokio::test]
    async fn occupied_seat_keeps_old_seat_and_owner_leave_removes_spectators() {
        let (a, mut rx, _) = Peer::new(1, "a".into());
        let (b, _rx, _) = Peer::new(2, "b".into());
        let (writer, _jobs) = mpsc::channel(1);
        let room = RoomHandle::spawn(
            "123456".into(),
            a.clone(),
            Duration::from_secs(10),
            Duration::from_secs(20),
            writer,
        );
        room.request(a.clone(), Command::Sit(0)).await.unwrap();
        room.request(b.clone(), Command::Join(b.clone()))
            .await
            .unwrap();
        room.request(b.clone(), Command::Sit(1)).await.unwrap();
        assert!(matches!(
            room.request(a.clone(), Command::Sit(1)).await,
            Err(Code::RoomFull)
        ));
        room.request(a.clone(), Command::Online(a.clone()))
            .await
            .unwrap();
        let mut last = S2cRoomState::default();
        while let Ok(env) = rx.try_recv() {
            last = env.decode_body().unwrap();
        }
        assert_eq!(last.seats[0].uid, 1);
        let u = room.request(a, Command::Leave).await.unwrap();
        assert!(u.closed);
        assert_eq!(u.removed.len(), 2);
    }
}
