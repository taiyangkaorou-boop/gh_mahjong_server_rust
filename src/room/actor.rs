//! 单房间任务串行处理成员、动作、持久化确认和到期事件。
use super::{
    competition::{BREAK_SECS, Competition, RECOVERY_SECS},
    round::{Header, Move, Round},
    settings::RoomConfig,
    state_machine::{Game, GameError, SeatFrame},
    timer::millis,
};
use crate::{
    network::peer::Peer,
    proto::*,
    storage::{MatchRecord, Store},
    telemetry::operations::IncidentKind,
    tile::Tile,
};
use prost::Message;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tracing::error;
mod dissolution;
use dissolution::Ballot;
mod spectators;
use spectators::Audience;

pub(crate) enum Command {
    Join {
        peer: Peer,
        accept_sixteen: bool,
        password: String,
    },
    Sit(u32),
    Ready(bool),
    Dissolve(C2sDissolve),
    Kick(i64),
    Start,
    Leave,
    Offline,
    Online(Peer),
    Action(C2sAction),
    Snapshot(u32, bool),
    Watch {
        mode: WatchMode,
        seq: u32,
        join: bool,
        password: String,
    },
    Invite(Peer),
    Match([Peer; 4]),
    Ranked([Peer; 4], u8),
    Practice(u32),
    BotDifficulty(u32),
    AddBot {
        seat: u32,
        fill_all: bool,
        level: u32,
    },
    Chat {
        room_only: bool,
        text: Vec<u8>,
    },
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
        fill: Option<u32>,
        reply: oneshot::Sender<Result<RoomView, Code>>,
    },
    Stop(oneshot::Sender<()>),
}
#[derive(serde::Serialize)]
pub(crate) struct RoomView {
    room_id: String,
    owner: i64,
    phase: u32,
    seats: Vec<SeatView>,
    added: usize,
    turn_sec: u32,
    extra_sec: u32,
    sixteen: bool,
    ranked: bool,
    hand: u8,
    bot_level: u32,
    recovery_ms: u32,
    spectators: usize,
    delayed_spectators: usize,
    total_hands: u8,
    min_fan: u32,
    allow_bots: bool,
    friends_only: bool,
    has_password: bool,
    mode: i32,
    match_id: Option<String>,
    series_id: Option<String>,
    next_hand_ms: u32,
    dissolving: bool,
}
#[derive(serde::Serialize)]
struct SeatView {
    seat: usize,
    uid: i64,
    name: String,
    ready: bool,
    bot: bool,
    online: bool,
}

/// 正式服务没有关闭持久化的开关，隔离测试无需数据库。
#[derive(Clone)]
pub(crate) enum Backend {
    Postgres(Store),
    #[cfg(test)]
    Memory,
    #[cfg(test)]
    MemoryFriends(std::sync::Arc<HashSet<(i64, i64)>>),
}
impl Backend {
    pub(crate) fn store(&self) -> Option<&Store> {
        match self {
            Self::Postgres(store) => Some(store),
            #[cfg(test)]
            Self::Memory | Self::MemoryFriends(_) => None,
        }
    }
    async fn are_friends(&self, a: i64, b: i64) -> Result<bool, Code> {
        match self {
            Self::Postgres(store) => {
                match tokio::time::timeout(Duration::from_secs(2), store.are_friends(a, b)).await {
                    Ok(Ok(value)) => Ok(value),
                    _ => Err(Code::BadState),
                }
            }
            #[cfg(test)]
            Self::Memory => Ok(false),
            #[cfg(test)]
            Self::MemoryFriends(pairs) => Ok(pairs.contains(&(a.min(b), a.max(b)))),
        }
    }
}

// 同桌必须按顺序确认写入；其他房间仍独立推进。所有重试都沿用原始盘号和步骤号。
async fn durable<F, Fut>(db: &Store, room: &str, id: &str, mut write: F) -> Result<(), Code>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), sqlx::Error>>,
{
    let mut backoff = Duration::from_millis(100);
    loop {
        match write().await {
            Ok(()) => return Ok(()),
            Err(err) => {
                error!(room_id=room,match_id=id,error=%err,"game persistence failed");
                db.incidents
                    .push(IncidentKind::Checkpoint, Some(room), Some(id));
                if matches!(err, sqlx::Error::Protocol(_)) {
                    return Err(Code::BadState);
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct RoomHandle {
    sender: mpsc::Sender<Request>,
    task: tokio::task::AbortHandle,
}

/// 所有牌局校验、重放完毕后才共同开始等待重连，避免靠前的房间先耗尽等待时间。
pub(crate) struct RestoredRoom(Room);
impl RestoredRoom {
    pub fn launch(mut self, now: Instant) -> RoomHandle {
        self.0.paused = Some(now);
        if let Some(vote) = &mut self.0.ballot {
            vote.restart_wait(now);
        }
        if let Some(round) = &mut self.0.game {
            round.resume(now);
        }
        RoomHandle::launch(self.0)
    }
}

impl RoomHandle {
    pub fn spawn(
        id: String,
        owner: Peer,
        config: RoomConfig,
        backend: Backend,
        auto_pass: Option<Duration>,
    ) -> Self {
        Self::launch(Room {
            id,
            owner: owner.uid(),
            members: HashMap::from([(owner.uid(), owner)]),
            names: HashMap::new(),
            offline: HashSet::new(),
            invited: HashSet::new(),
            seats: [0; 4],
            ready: [false; 4],
            game: None,
            practice_test: false,
            bot_level: 0,
            mode: MatchMode::Unknown,
            config,
            competition: None,
            between: None,
            paused: None,
            ballot: None,
            audience: Audience::default(),
            auto_pass,
            auto_passed: HashSet::new(),
            backend,
        })
    }
    pub fn restore(
        backend: Backend,
        h: Header,
        moves: &[Move],
        auto_pass: Option<Duration>,
    ) -> Result<RestoredRoom, GameError> {
        let now = Instant::now();
        let result = h.intermission()?;
        let config = RoomConfig::from_restored(
            h.free_secs,
            h.reserve_secs,
            h.competition.as_ref(),
            h.rules.as_ref(),
        )?;
        let ballot = Ballot::restore(&h.room, h.seats, &h.ballot, now)?;
        let game = if result.is_none() {
            Some(Round::restore(&h, moves, now)?)
        } else {
            None
        };
        Ok(RestoredRoom(Room {
            id: h.room,
            owner: h.owner,
            members: HashMap::new(),
            names: h.seats.into_iter().zip(h.names).collect(),
            offline: h.seats.into_iter().filter(|&u| u > 0).collect(),
            invited: HashSet::new(),
            seats: h.seats,
            ready: [true; 4],
            game,
            practice_test: h.practice_test,
            bot_level: h.bot_level,
            mode: MatchMode::try_from(h.mode).map_err(|_| GameError::BadAction)?,
            config,
            competition: h.competition,
            between: result.map(|r| (now, r)),
            paused: None,
            ballot,
            audience: Audience::default(),
            auto_pass,
            auto_passed: HashSet::new(),
            backend,
        }))
    }
    fn launch(mut room: Room) -> Self {
        let (sender, rx) = mpsc::channel(256);
        let task = tokio::spawn(async move {
            room.run(rx).await;
        })
        .abort_handle();
        Self { sender, task }
    }
    pub async fn request(&self, peer: Peer, cmd: Command) -> Result<Update, Code> {
        let (reply, rx) = oneshot::channel();
        self.sender
            .send(Request::Player { peer, cmd, reply })
            .await
            .map_err(|_| Code::NotFound)?;
        rx.await.map_err(|_| Code::NotFound)?
    }
    /// 与大厅索引同步的入队不能等空位，忙桌拒绝本次请求，其他桌照常处理。
    pub fn try_enqueue(
        &self,
        peer: Peer,
        cmd: Command,
    ) -> Result<oneshot::Receiver<Result<Update, Code>>, Code> {
        let (reply, rx) = oneshot::channel();
        self.sender
            .try_send(Request::Player { peer, cmd, reply })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => Code::RateLimited,
                mpsc::error::TrySendError::Closed(_) => Code::NotFound,
            })?;
        Ok(rx)
    }
    pub fn same(&self, other: &Self) -> bool {
        self.sender.same_channel(&other.sender)
    }
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
    pub async fn admin(&self, fill: Option<u32>) -> Result<RoomView, Code> {
        let (reply, rx) = oneshot::channel();
        self.sender
            .send(Request::Admin { fill, reply })
            .await
            .map_err(|_| Code::NotFound)?;
        rx.await.map_err(|_| Code::NotFound)?
    }
    pub async fn stop(&self) {
        self.stop_within(Duration::from_secs(5)).await;
    }
    async fn stop_within(&self, wait: Duration) {
        let graceful = async {
            let (reply, rx) = oneshot::channel();
            if self.sender.send(Request::Stop(reply)).await.is_ok() {
                let _ = rx.await;
            }
        };
        // 数据库断开时，重试写入不能无限阻止停机。未确认的步骤由下一进程按持久化结果恢复。
        if tokio::time::timeout(wait, graceful).await.is_err() {
            tracing::warn!("room shutdown timed out, cancelling pending work");
            self.task.abort();
            self.sender.closed().await;
        }
    }
}

struct Room {
    id: String,
    owner: i64,
    members: HashMap<i64, Peer>,
    names: HashMap<i64, String>,
    offline: HashSet<i64>,
    invited: HashSet<i64>,
    seats: [i64; 4],
    ready: [bool; 4],
    game: Option<Round>,
    practice_test: bool,
    bot_level: u32,
    mode: MatchMode,
    config: RoomConfig,
    competition: Option<Competition>,
    between: Option<(Instant, S2cSettle)>,
    paused: Option<Instant>,
    ballot: Option<Ballot>,
    audience: Audience,
    auto_pass: Option<Duration>,
    auto_passed: HashSet<(i64, u32)>,
    backend: Backend,
}

impl Room {
    fn locked(&self) -> bool {
        self.game.is_some() || self.between.is_some()
    }
    fn can_use_bots(&self) -> bool {
        !self.config.is_series() && self.config.is_bots_allowed
    }
    async fn check_room_access(&self, uid: i64, password: &str) -> Result<(), Code> {
        if self.members.contains_key(&uid) || self.seat(uid).is_ok() || self.owner == uid {
            return Ok(());
        }
        if !self.config.verify_password(password) {
            return Err(Code::PermDenied);
        }
        if self.config.is_friends_only
            && !self.invited.contains(&uid)
            && !self.backend.are_friends(self.owner, uid).await?
        {
            return Err(Code::PermDenied);
        }
        Ok(())
    }
    fn ranked(&self) -> bool {
        self.competition
            .as_ref()
            .is_some_and(|c| c.ranked && !c.complete())
    }
    fn wakeup(&self, now: Instant) -> Option<Instant> {
        if let Some(start) = self.paused {
            let resume = start + Duration::from_secs(RECOVERY_SECS);
            return Some(self.audience.next_due().map_or(resume, |at| at.min(resume)));
        }
        let auto = self.seats.map(|uid| uid < 0 || self.offline.contains(&uid));
        [
            self.between.as_ref().map(|(end, _)| *end),
            self.game.as_ref().and_then(|r| r.wakeup(auto, now)),
            self.game.as_ref().and_then(|r| r.auto_pass_at),
            self.ballot.as_ref().map(|v| v.deadline),
            self.audience.next_due(),
        ]
        .into_iter()
        .flatten()
        .min()
    }
    async fn run(&mut self, mut rx: mpsc::Receiver<Request>) {
        let mut pending = VecDeque::new();
        loop {
            let request = if let Some(req) = pending.pop_front() {
                Some(req)
            } else if let Some(deadline) = self.wakeup(Instant::now()) {
                tokio::select! {
                    biased;
                    _=tokio::time::sleep_until(deadline.into())=>{
                        if let Err(e)=self.advance_timer(Instant::now()).await{
                            error!(room_id=%self.id,error=?e,"room timer failed");
                            if let Some(db)=self.backend.store(){
                                db.incidents.push(IncidentKind::RoomTimer,Some(&self.id),self.current_match());
                            }
                            return;
                        }
                        if self.abandoned(){return;}
                        continue;
                    },
                    msg=rx.recv()=>msg,
                }
            } else {
                rx.recv().await
            };
            match request {
                Some(Request::Admin { fill, reply }) => {
                    let _ = reply.send(self.admin(fill));
                }
                Some(Request::Player {
                    peer,
                    cmd: Command::Action(act),
                    reply,
                }) if self.paused.is_none()
                    && self
                        .game
                        .as_ref()
                        .is_some_and(|r| r.game.responding() && r.game.turn() == act.turn_id) =>
                {
                    self.handle_response_actions(peer, act, reply, &mut rx, &mut pending)
                        .await;
                    if self.abandoned() {
                        break;
                    }
                }
                Some(Request::Player { peer, cmd, reply }) => {
                    let result = self.handle(peer, cmd).await;
                    let close = result.as_ref().is_ok_and(|u| u.closed);
                    let _ = reply.send(result);
                    if close || self.abandoned() {
                        break;
                    }
                }
                Some(Request::Stop(done)) => {
                    let _ = done.send(());
                    break;
                }
                None => break,
            }
        }
    }
    fn resume(&mut self, now: Instant) {
        if let Some(vote) = &mut self.ballot {
            vote.restart_wait(now);
        }
        self.paused = None;
        if let Some(r) = &mut self.game {
            r.resume(now);
            r.arm_auto_pass(self.auto_pass, now);
        }
        if let Some((end, _)) = &mut self.between {
            *end = now + Duration::from_secs(BREAK_SECS);
        }
        self.broadcast();
    }
    async fn advance_timer(&mut self, now: Instant) -> Result<(), Code> {
        if self.audience.deliver(now, &self.members) {
            return Ok(());
        }
        if self.paused.is_some() {
            self.resume(now);
            return Ok(());
        }
        if self.ballot.as_ref().is_some_and(|v| v.deadline <= now) {
            return self.expire_vote(now).await;
        }
        if self.between.is_some() {
            return self.start(MatchMode::Friend, None).await;
        }
        let r = self.game.as_ref().ok_or(Code::BadState)?;
        let prev_turn = r.game.turn();
        let elapsed = r.elapsed(now);
        let time = r.time(now);
        let auto_pass_due = r.auto_pass_at.is_some_and(|due| due <= now);
        let mut next = r.game.clone();
        let mut moves = Vec::new();
        let mut frames = Vec::new();
        let mut newly_auto_passed = Vec::new();
        let mut auto_pass_checked = false;
        let offline = self.seats.map(|uid| self.offline.contains(&uid));
        while next.turn() == prev_turn && next.settlement.is_none() {
            let (seat, action) =
                if let Some(s) = (0..4).find(|&i| self.seats[i] < 0 && next.awaiting(i)) {
                    let view = next.snapshot(s, time).map_err(|_| Code::BadState)?;
                    let level = self.bot_level;
                    let min_fan = self.config.min_fan;
                    let a = if level >= 2 {
                        tokio::task::spawn_blocking(move || {
                            super::bot::choose_with_min_fan(&view, level, min_fan)
                        })
                        .await
                        .map_err(|_| Code::BadState)?
                        .map_err(|_| Code::BadState)?
                        .ok_or(Code::BadState)?
                    } else {
                        super::bot::choose_with_min_fan(&view, level, min_fan)
                            .map_err(|_| Code::BadState)?
                            .ok_or(Code::BadState)?
                    };
                    (s, a)
                } else if let Some(pair) = next
                    .automatic_action(offline, time)
                    .map_err(|_| Code::BadState)?
                {
                    pair
                } else if auto_pass_due && !auto_pass_checked {
                    auto_pass_checked = true;
                    let seats = next.unplayable_responders().map_err(|err| {
                        self.record_game_error(&err, 0);
                        Code::BadState
                    })?;
                    for seat in seats {
                        let pass = C2sAction {
                            turn_id: prev_turn,
                            r#type: ActionType::ActPass.into(),
                            ..Default::default()
                        };
                        let applied = next.apply_mut(seat, pass, time).map_err(|err| {
                            self.record_game_error(&err, seat);
                            Code::BadState
                        })?;
                        moves.push(Move {
                            seat,
                            elapsed,
                            action: pass.encode_to_vec(),
                        });
                        if self.seats[seat] > 0 {
                            newly_auto_passed.push((self.seats[seat], prev_turn));
                        }
                        frames.extend(applied);
                        if next.turn() != prev_turn || next.settlement.is_some() {
                            break;
                        }
                    }
                    break;
                } else {
                    break;
                };
            let applied = next.apply_mut(seat, action, time).map_err(|err| {
                self.record_game_error(&err, seat);
                match err {
                    GameError::NotYourTurn => Code::PermDenied,
                    _ => Code::BadState,
                }
            })?;
            moves.push(Move {
                seat,
                elapsed,
                action: action.encode_to_vec(),
            });
            frames.extend(applied);
        }
        if moves.is_empty() {
            if auto_pass_checked
                && let Some(r) = self.game.as_mut()
                && r.game.turn() == prev_turn
            {
                r.auto_pass_at = None;
            }
            return Ok(());
        }
        self.commit_moves(next, moves, frames, elapsed, now, prev_turn)
            .await?;
        self.auto_passed.extend(newly_auto_passed);
        if auto_pass_checked
            && let Some(r) = self.game.as_mut()
            && r.game.turn() == prev_turn
        {
            r.auto_pass_at = None;
        }
        Ok(())
    }
    fn abandoned(&self) -> bool {
        !self.locked() && self.members.keys().all(|u| self.offline.contains(u))
    }
    fn current_match(&self) -> Option<&str> {
        self.game
            .as_ref()
            .map(|r| r.id.as_str())
            .or_else(|| self.between.as_ref().map(|(_, r)| r.match_id.as_str()))
    }
    fn admin(&mut self, fill: Option<u32>) -> Result<RoomView, Code> {
        let mut added = 0;
        if let Some(level) = fill {
            self.waiting()?;
            if !self.can_use_bots() || level > 3 {
                return Err(Code::BadState);
            }
            added = self.fill_empty_seats()?;
            if added == 0 {
                return Err(Code::RoomFull);
            }
            self.resolve_bot_level(level);
            self.broadcast();
        }
        let st = self.state(String::new());
        let (spectators, delayed_spectators) = self.audience.counts();
        Ok(RoomView {
            spectators,
            delayed_spectators,
            total_hands: self
                .competition
                .as_ref()
                .map_or(self.config.total_hands(), Competition::total_hands),
            min_fan: self.config.min_fan,
            allow_bots: self.can_use_bots(),
            friends_only: self.config.is_friends_only,
            has_password: self.config.has_password(),
            mode: self.mode.into(),
            match_id: self.current_match().map(str::to_owned),
            series_id: self.competition.as_ref().map(|c| c.id.clone()),
            next_hand_ms: st.next_hand_ms,
            dissolving: self.ballot.is_some(),
            room_id: st.room_id,
            owner: st.owner,
            phase: st.phase,
            added,
            turn_sec: self.config.turn_sec,
            extra_sec: self.config.extra_sec,
            sixteen: self.config.is_sixteen(),
            ranked: self.ranked(),
            hand: self.competition.as_ref().map_or(0, |c| c.hand),
            bot_level: self.bot_level,
            recovery_ms: st.recovery_ms,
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
                    online: p.online,
                })
                .collect(),
        })
    }
    fn bot_uid(&self, seat: usize) -> Result<i64, Code> {
        let id = self.id.parse::<i64>().map_err(|_| Code::BadState)?;
        Ok(-(1 + 4 * id + seat as i64))
    }
    fn resolve_bot_level(&mut self, level: u32) {
        self.bot_level = match (level, self.bot_level) {
            (0, 0) => 2,
            (0, configured) => configured,
            (explicit, _) => explicit,
        };
    }
    fn fill_empty_seats(&mut self) -> Result<usize, Code> {
        let mut added = 0;
        for seat in 0..4 {
            if self.seats[seat] == 0 {
                self.seats[seat] = self.bot_uid(seat)?;
                self.ready[seat] = true;
                added += 1;
            }
        }
        Ok(added)
    }
    fn name(&self, uid: i64) -> String {
        self.members
            .get(&uid)
            .map(|p| p.name().to_owned())
            .or_else(|| self.names.get(&uid).cloned())
            .unwrap_or_default()
    }
    fn recovery_ms(&self) -> u32 {
        self.paused.map_or(0, |start| {
            millis(
                (start + Duration::from_secs(RECOVERY_SECS))
                    .saturating_duration_since(Instant::now()),
            )
            .max(1)
        })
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
                        self.name(uid)
                    },
                    ready: self.ready[s],
                    online: uid != 0 && !self.offline.contains(&uid),
                })
                .collect(),
            invite_hint: hint,
            practice_test: self.practice_test,
            turn_sec: self.config.turn_sec,
            extra_sec: self.config.extra_sec,
            sixteen: self.config.is_sixteen(),
            settings: Some(self.config.to_proto()),
            competition: self.competition.as_ref().map(Competition::view),
            bot_level: self.bot_level,
            recovery_ms: self.recovery_ms(),
            dissolve: self.vote_state(self.paused.unwrap_or_else(Instant::now)),
            next_hand_ms: if self.paused.is_some() {
                0
            } else {
                self.between.as_ref().map_or(0, |(end, _)| {
                    millis(end.saturating_duration_since(Instant::now())).max(1)
                })
            },
        }
    }
    fn all(&self, env: Envelope) {
        let encoded = crate::network::peer::encode_envelope(&env);
        for p in self.members.values() {
            if !self.offline.contains(&p.uid()) && !self.restrict_live(p.uid()) {
                p.send_encoded(encoded.clone());
            }
        }
    }
    fn broadcast(&self) {
        self.all(Envelope::with_body(
            0,
            Cmd::S2cRoomState,
            Code::Ok,
            &self.state(String::new()),
        ));
    }
    fn seat(&self, uid: i64) -> Result<usize, Code> {
        self.seats
            .iter()
            .position(|&id| id == uid)
            .ok_or(Code::PermDenied)
    }
    fn waiting(&self) -> Result<(), Code> {
        if self.locked() {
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
    fn header(&self, id: String, seats: [i64; 4], competition: Option<Competition>) -> Header {
        Header {
            version: 1,
            room: self.id.clone(),
            owner: self.owner,
            seats,
            names: seats.map(|uid| self.name(uid)),
            free_secs: u64::from(self.config.turn_sec),
            reserve_secs: u64::from(self.config.extra_sec),
            practice_test: self.practice_test,
            bot_level: self.bot_level,
            competition,
            mode: self.mode.into(),
            id,
            wall: vec![],
            result: vec![],
            ballot: self.encode_vote(Instant::now()),
            vote_elapsed: None,
            rules: self.config.persisted_rules(),
        }
    }
    async fn start(&mut self, requested: MatchMode, ranked_hands: Option<u8>) -> Result<(), Code> {
        if self.game.is_some()
            || self.seats.contains(&0)
            || self.ready.contains(&false)
            || self.config.is_series()
                && (self.seats.iter().any(|&u| u < 0) || !self.seats.contains(&self.owner))
        {
            return Err(Code::BadState);
        }
        let previous = self.between.as_ref().map(|(_, s)| s.match_id.as_str());
        let mut opening_seats = self.seats;
        if previous.is_none() && self.config.is_random_seats() {
            use rand::seq::SliceRandom;
            opening_seats.shuffle(&mut rand::rng());
        }
        let competition = if previous.is_some() {
            let mut c = self.competition.clone().ok_or(Code::BadState)?;
            if !c.advance() {
                return Err(Code::BadState);
            }
            Some(c)
        } else if let Some(hands) = ranked_hands {
            Some(Competition::ranked(opening_seats, hands).ok_or(Code::BadAction)?)
        } else if self.config.is_series() {
            if self.config.is_legacy_sixteen {
                Some(Competition::new(
                    opening_seats,
                    requested == MatchMode::Ranked,
                ))
            } else {
                Some(
                    Competition::with_options(
                        opening_seats,
                        requested == MatchMode::Ranked,
                        self.config.total_hands(),
                        requested != MatchMode::Ranked && self.config.is_fixed_seat_rotation(),
                    )
                    .ok_or(Code::BadAction)?,
                )
            }
        } else {
            None
        };
        let seats = competition.as_ref().map_or(opening_seats, Competition::seats);
        let since = Instant::now();
        let mut h = self.header(
            format!("{:032x}", rand::random::<u128>()),
            seats,
            competition,
        );
        // 匹配身份只在首次开局决定，换座续局沿用原比赛身份。手动再开不继承排位。
        let mode = if let Some(c) = &h.competition {
            if c.ranked {
                MatchMode::Ranked
            } else {
                MatchMode::Friend
            }
        } else if requested == MatchMode::Practice
            || self.practice_test && seats.iter().filter(|&&p| p < 0).count() == 3
        {
            MatchMode::Practice
        } else if seats.iter().any(|&id| id < 0) {
            MatchMode::Mixed
        } else {
            requested
        };
        h.mode = mode.into();
        h.wall = Game::shuffled_wall_with_flowers(&mut rand::rng(), self.config.has_flowers())
            .into_iter()
            .map(Tile::wire)
            .collect();
        let (mut round, frames) = Round::open(&h, Instant::now()).map_err(|_| Code::BadState)?;
        if let Some(db) = self.backend.store() {
            let ips = seats.map(|uid| self.members.get(&uid).and_then(Peer::ip));
            durable(db, &self.id, &h.id, || db.start_hand(&h, previous, ips)).await?;
        }
        self.seats = seats;
        self.mode = mode;
        self.competition = h.competition;
        self.between = None;
        self.auto_passed.clear();
        self.pause_vote_since(since);
        round.resume(Instant::now());
        tracing::info!(room_id=%self.id,match_id=%round.id,players=?seats,ranked=self.ranked(),"game started");
        self.game = Some(round);
        self.broadcast();
        self.send_frames(frames, None);
        Ok(())
    }
    fn send_frames(&mut self, frames: Vec<SeatFrame>, finished: Option<&Game>) {
        let public = if !frames.is_empty() && !self.audience.is_empty() {
            match self.public_frame(&frames, finished) {
                Ok(frame) => Some(frame),
                // 已提交的合法动作仍然发给本人，观战构造失败绝不回退到个人帧。
                Err(e) => {
                    error!(room_id=%self.id,error=%e,"could not project public board");
                    None
                }
            }
        } else {
            None
        };
        for f in frames {
            let uid = self.seats[f.seat];
            if !self.offline.contains(&uid)
                && let Some(p) = self.members.get(&uid)
            {
                p.send(f.envelope);
            }
        }
        if let Some(frame) = public {
            self.audience
                .publish(frame, &self.members, None, Instant::now());
        }
    }
    fn record_game_error(&self, err: &GameError, seat: usize) {
        if let GameError::Rules(e) = err
            && let Some(r) = self.game.as_ref()
        {
            if let Some(db) = self.backend.store() {
                db.incidents
                    .push(IncidentKind::Rule, Some(&self.id), Some(&r.id));
            }
            error!(room_id=%self.id,match_id=%r.id,user_id=self.seats[seat],turn_id=r.game.turn(),error=%e,"rule evaluation failed");
        }
    }
    async fn play(&mut self, seat: usize, action: C2sAction, now: Instant) -> Result<(), Code> {
        if self.paused.is_some() {
            return Err(Code::BadState);
        }
        let r = self.game.as_ref().ok_or(Code::BadState)?;
        let prev_turn = r.game.turn();
        let elapsed = r.elapsed(now);
        let mut next = r.game.clone();
        let frames = next.apply_mut(seat, action, r.time(now)).map_err(|err| {
            self.record_game_error(&err, seat);
            match err {
                GameError::NotYourTurn => Code::PermDenied,
                _ => Code::BadState,
            }
        })?;
        let entry = Move {
            seat,
            elapsed,
            action: action.encode_to_vec(),
        };
        self.commit_moves(next, vec![entry], frames, elapsed, now, prev_turn)
            .await
    }
    async fn handle_response_actions(
        &mut self,
        peer: Peer,
        act: C2sAction,
        reply: oneshot::Sender<Result<Update, Code>>,
        rx: &mut mpsc::Receiver<Request>,
        pending: &mut VecDeque<Request>,
    ) {
        let Some(r) = self.game.as_ref() else {
            let _ = reply.send(Err(Code::BadState));
            return;
        };
        let prev_turn = r.game.turn();
        let mut batch = vec![(peer, act, reply)];
        while batch.len() < 3 {
            match rx.try_recv() {
                Ok(Request::Player {
                    peer,
                    cmd: Command::Action(next_act),
                    reply,
                }) if next_act.turn_id == prev_turn => {
                    batch.push((peer, next_act, reply));
                }
                Ok(other) => {
                    pending.push_back(other);
                    break;
                }
                Err(_) => break,
            }
        }
        let now = Instant::now();
        let elapsed = r.elapsed(now);
        let time = r.time(now);
        let mut next = r.game.clone();
        let mut moves = Vec::new();
        let mut frames = Vec::new();
        let mut replies = Vec::new();
        let mut iter = batch.into_iter();
        while let Some((peer, action, reply)) = iter.next() {
            let uid = peer.uid();
            if !self.members.get(&uid).is_some_and(|m| m.same(&peer)) {
                let _ = reply.send(Err(Code::PermDenied));
                continue;
            }
            let seat = match self.seat(uid) {
                Ok(seat) => seat,
                Err(code) => {
                    let _ = reply.send(Err(code));
                    continue;
                }
            };
            if action.r#type == ActionType::ActPass as i32
                && self.auto_passed.remove(&(uid, action.turn_id))
            {
                let _ = reply.send(Ok(Update::none()));
                continue;
            }
            let must_guard = !moves.is_empty() && next.waiting_count() == 1;
            let result = if must_guard {
                let mut trial = next.clone();
                trial.apply_mut(seat, action, time).map(|applied| {
                    let done = trial.turn() != prev_turn || trial.settlement.is_some();
                    (Some(trial), applied, done)
                })
            } else {
                next.apply_mut(seat, action, time).map(|applied| {
                    let done = next.turn() != prev_turn || next.settlement.is_some();
                    (None, applied, done)
                })
            };
            match result {
                Ok((trial, applied, done)) => {
                    if let Some(trial) = trial {
                        if trial.settlement.is_some() {
                            pending.push_front(Request::Player {
                                peer,
                                cmd: Command::Action(action),
                                reply,
                            });
                            for (p, a, rpl) in iter.rev() {
                                pending.push_front(Request::Player {
                                    peer: p,
                                    cmd: Command::Action(a),
                                    reply: rpl,
                                });
                            }
                            break;
                        }
                        next = trial;
                    }
                    moves.push(Move {
                        seat,
                        elapsed,
                        action: action.encode_to_vec(),
                    });
                    frames.extend(applied);
                    replies.push(reply);
                    if done {
                        for (p, a, rpl) in iter.rev() {
                            pending.push_front(Request::Player {
                                peer: p,
                                cmd: Command::Action(a),
                                reply: rpl,
                            });
                        }
                        break;
                    }
                }
                Err(err) => {
                    self.record_game_error(&err, seat);
                    let code = match err {
                        GameError::NotYourTurn => Code::PermDenied,
                        _ => Code::BadState,
                    };
                    let _ = reply.send(Err(code));
                }
            }
        }
        if moves.is_empty() {
            return;
        }
        let outcome = self
            .commit_moves(next, moves, frames, elapsed, now, prev_turn)
            .await;
        for reply in replies {
            let _ = reply.send(outcome.map(|()| Update::none()));
        }
    }
    async fn commit_moves(
        &mut self,
        mut next: Game,
        moves: Vec<Move>,
        mut frames: Vec<SeatFrame>,
        elapsed: Duration,
        now: Instant,
        prev_turn: u32,
    ) -> Result<(), Code> {
        let r = self.game.as_ref().ok_or(Code::BadState)?;
        if let Some(result) = next.settlement.as_mut() {
            let scores: [i32; 4] = result
                .scores
                .as_slice()
                .try_into()
                .map_err(|_| Code::BadState)?;
            let mut competition = self.competition.clone();
            if let Some(c) = &mut competition {
                if !c.settle(scores) {
                    return Err(Code::BadState);
                }
                result.competition = Some(c.view());
            }
            result.match_id.clone_from(&r.id);
            result.mode = self.mode.into();
            for f in frames
                .iter_mut()
                .filter(|f| f.envelope.cmd == Cmd::S2cSettle as i32)
            {
                f.envelope = Envelope::with_body(0, Cmd::S2cSettle, Code::Ok, result);
            }
            let between = competition.as_ref().filter(|c| !c.complete()).map(|c| {
                let mut h = self.header(r.id.clone(), self.seats, Some(c.clone()));
                h.result = result.encode_to_vec();
                h
            });
            if let Some(db) = self.backend.store() {
                // 冲突或提交失败时原局仍须完整，不能提前清空房间或重复追加结算帧。
                let record = MatchRecord {
                    id: r.id.clone(),
                    room: self.id.clone(),
                    players: self.seats,
                    scores,
                    hu_kind: result.hu_kind,
                    fan: result.fan,
                    frames: r.final_frames(&frames, elapsed),
                };
                durable(db, &self.id, &record.id, || {
                    db.finish_hand(&record, result, between.as_ref())
                })
                .await?;
            }
            tracing::info!(room_id=%self.id,match_id=%r.id,hu_kind=result.hu_kind,fan=result.fan,?scores,"game settled");
            self.game = None;
            self.auto_passed.clear();
            self.competition = competition;
            if between.is_some() {
                self.pause_vote_since(now);
                self.between = Some((
                    Instant::now() + Duration::from_secs(BREAK_SECS),
                    result.clone(),
                ));
            } else {
                self.finish_vote(DissolveStatus::Cancelled, 0);
                self.ready = self.seats.map(|uid| uid < 0);
            }
            self.send_frames(frames, Some(&next));
            self.broadcast();
        } else {
            if let Some(db) = self.backend.store() {
                let ballot = self.encode_vote(now);
                let update_header = r.dirty_vote_clock;
                durable(db, &self.id, &r.id, || {
                    db.append_moves(&r.id, r.step + 1, &moves, &ballot, update_header)
                })
                .await?;
            }
            self.pause_vote_since(now);
            let committed = Instant::now();
            let auto_pass = self.auto_pass;
            let r = self.game.as_mut().ok_or(Code::BadState)?;
            r.game = next;
            r.step += moves.len() as i32;
            r.dirty_vote_clock = false;
            r.sync_auto_pass(auto_pass, prev_turn, committed);
            r.record(&frames, elapsed);
            r.checkpoint(elapsed, committed);
            self.send_frames(frames, None);
        }
        Ok(())
    }
    fn exit(&self, uid: i64, kicked: bool) {
        if let Some(p) = self.members.get(&uid) {
            p.send(Envelope::with_body(
                0,
                Cmd::S2cRoomExit,
                Code::Ok,
                &S2cRoomExit {
                    room_id: self.id.clone(),
                    kicked,
                },
            ));
        }
    }
    async fn snapshot(&mut self, peer: &Peer, seq: u32, waits: bool) -> Result<(), Code> {
        let seat = self.seat(peer.uid())?;
        let r = self.game.as_ref().ok_or(Code::BadState)?;
        let mut snap = r
            .game
            .snapshot(seat, r.time(self.paused.unwrap_or_else(Instant::now)))
            .map_err(|_| Code::BadState)?;
        snap.room_id.clone_from(&self.id);
        snap.competition = self.competition.as_ref().map(Competition::view);
        snap.recovery_ms = self.recovery_ms();
        if self.paused.is_some() {
            snap.awaiting_action = false;
            snap.legal_actions.clear();
        } else if waits && !self.ranked() && self.config.is_hints_enabled() {
            let turn = snap.turn_id;
            if let Some((cached_waits, cached_claims, cached_discards)) = r.cached_waits(seat) {
                snap.waits = cached_waits.to_vec();
                snap.claim_hints = cached_claims.to_vec();
                snap.discard_hints = cached_discards.to_vec();
            } else {
                let batch = super::waits::collect_advice_with_min_fan(&snap, self.config.min_fan)
                    .map_err(|_| Code::BadState)?;
                let (hints, claims, discards) = if batch.is_empty() {
                    (Vec::new(), Vec::new(), Vec::new())
                } else {
                    tokio::task::spawn_blocking(move || super::waits::score_advice(batch))
                        .await
                        .map_err(|_| Code::BadState)?
                        .map_err(|_| Code::BadState)?
                };
                if let Some(r) = self.game.as_mut() {
                    r.cache_waits(seat, turn, hints.clone(), claims.clone(), discards.clone());
                }
                snap.waits = hints;
                snap.claim_hints = claims;
                snap.discard_hints = discards;
            }
        }
        peer.send(Envelope::with_body(
            seq,
            Cmd::S2cGameSnapshot,
            Code::Ok,
            &snap,
        ));
        Ok(())
    }
    async fn handle(&mut self, peer: Peer, cmd: Command) -> Result<Update, Code> {
        let uid = peer.uid();
        if !matches!(
            cmd,
            Command::Join { .. } | Command::Online(_) | Command::Watch { join: true, .. }
        ) && !self
            .members
            .get(&uid)
            .is_some_and(|member| member.same(&peer))
        {
            return Err(Code::PermDenied);
        }
        let mut update = Update::none();
        let ranked_hands = match &cmd {
            Command::Ranked(_, hands) => Some(*hands),
            _ => None,
        };
        match cmd {
            Command::Join {
                peer: p,
                accept_sixteen,
                password,
            } => {
                if self.config.is_series() && !accept_sixteen || self.ranked() {
                    return Err(Code::BadState);
                }
                self.check_room_access(uid, &password).await?;
                if !self.can_add_member(uid) {
                    return Err(Code::RoomFull);
                }
                self.members.insert(uid, p);
                self.offline.remove(&uid);
                self.broadcast();
            }
            Command::Online(p) => {
                // 排队等候时账号可能再次换线，旧连接不能替换后来已上线的连接。
                if p.replaced() {
                    return Ok(update);
                }
                if !self.members.contains_key(&uid) && self.seat(uid).is_err() && self.owner != uid
                {
                    return Err(Code::NotFound);
                }
                self.members.insert(uid, p.clone());
                self.offline.remove(&uid);
                if self.paused.is_some() && self.offline.is_empty() {
                    self.resume(Instant::now());
                } else {
                    self.broadcast();
                }
                if let Some((_, result)) = &self.between
                    && self.seat(uid).is_ok()
                {
                    p.send(Envelope::with_body(0, Cmd::S2cSettle, Code::Ok, result));
                }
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
                self.audience.remove(uid);
                self.seats[s] = uid;
                self.ready[s] = false;
                self.competition = None;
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
                if target == uid || target == 0 {
                    return Err(Code::PermDenied);
                }
                if !self.members.contains_key(&target) && self.seat(target).is_err() {
                    return Err(Code::NotFound);
                }
                self.exit(target, true);
                self.remove(target);
                update.removed.push(target);
                self.broadcast();
            }
            Command::Offline | Command::Leave => {
                if matches!(cmd, Command::Offline) {
                    self.audience.remove(uid);
                }
                if self.locked() && (self.seat(uid).is_ok() || uid == self.owner) {
                    if matches!(cmd, Command::Offline) {
                        if self.seat(uid).is_ok() {
                            self.offline.insert(uid);
                        }
                        self.broadcast();
                    } else {
                        return Err(Code::BadState);
                    }
                } else if uid == self.owner {
                    update.removed = self
                        .members
                        .keys()
                        .copied()
                        .chain(self.seats.iter().copied().filter(|&u| u > 0))
                        .collect();
                    update.removed.sort_unstable();
                    update.removed.dedup();
                    for &other in self.members.keys() {
                        if other != uid {
                            self.exit(other, false);
                        }
                    }
                    update.closed = true;
                } else {
                    self.remove(uid);
                    update.removed.push(uid);
                    self.broadcast();
                }
            }
            Command::Start => {
                self.owner(uid)?;
                self.waiting()?;
                self.start(MatchMode::Friend, None).await?;
            }
            Command::BotDifficulty(level) => {
                self.owner(uid)?;
                self.waiting()?;
                if !self.can_use_bots() {
                    return Err(Code::BadState);
                }
                if level > 3 {
                    return Err(Code::BadAction);
                }
                self.bot_level = if level == 0 && self.seats.iter().any(|&p| p < 0) {
                    if self.practice_test { 1 } else { 2 }
                } else {
                    level
                };
                self.broadcast();
            }
            Command::AddBot {
                seat,
                fill_all,
                level,
            } => {
                self.owner(uid)?;
                self.waiting()?;
                if !self.can_use_bots() {
                    return Err(Code::BadState);
                }
                if level > 3 {
                    return Err(Code::BadAction);
                }
                if fill_all {
                    if self.fill_empty_seats()? == 0 {
                        return Err(Code::RoomFull);
                    }
                } else {
                    let s = seat as usize;
                    let slot = self.seats.get(s).ok_or(Code::BadAction)?;
                    if *slot != 0 {
                        return Err(Code::RoomFull);
                    }
                    self.seats[s] = self.bot_uid(s)?;
                    self.ready[s] = true;
                }
                self.resolve_bot_level(level);
                self.competition = None;
                self.broadcast();
            }
            Command::Practice(level) => {
                self.owner(uid)?;
                self.waiting()?;
                if level > 3 || !self.can_use_bots() {
                    return Err(Code::BadAction);
                }
                self.seats[0] = uid;
                self.ready[0] = true;
                self.fill_empty_seats()?;
                self.practice_test = level == 0;
                self.bot_level = level;
                self.start(MatchMode::Practice, None).await?;
            }
            Command::Match(peers) | Command::Ranked(peers, _) => {
                self.owner(uid)?;
                self.waiting()?;
                for (s, p) in peers.into_iter().enumerate() {
                    self.seats[s] = p.uid();
                    self.members.insert(p.uid(), p);
                }
                self.ready = [true; 4];
                self.start(
                    if self.config.is_series() || ranked_hands.is_some() {
                        MatchMode::Ranked
                    } else {
                        MatchMode::Casual
                    },
                    ranked_hands,
                )
                .await?;
            }
            Command::Invite(p) => {
                self.waiting()?;
                if uid == self.owner {
                    self.invited.insert(p.uid());
                }
                p.send(Envelope::with_body(
                    0,
                    Cmd::S2cRoomState,
                    Code::Ok,
                    &self.state(self.id.clone()),
                ));
            }
            Command::Snapshot(seq, waits) => self.snapshot(&peer, seq, waits).await?,
            Command::Watch {
                mode,
                seq,
                join,
                password,
            } => {
                if join {
                    self.check_room_access(uid, &password).await?;
                }
                self.watch(peer, mode, seq)?;
            }
            Command::Dissolve(request) => return self.vote(uid, request, Instant::now()).await,
            Command::Action(act) => {
                let seat = self.seat(uid)?;
                if act.r#type == ActionType::ActPass as i32
                    && self.auto_passed.remove(&(uid, act.turn_id))
                {
                    return Ok(update);
                }
                self.play(seat, act, Instant::now()).await?;
            }
            Command::Chat { room_only, text } => {
                if self.restrict_live(uid)
                    || (self.ranked() && self.game.is_some())
                    || self.config.chat_policy == ChatPolicy::Disabled
                    || (self.config.chat_policy == ChatPolicy::MuteInPlay && self.game.is_some())
                {
                    return Err(Code::PermDenied);
                }
                if room_only {
                    self.all(Envelope::with_body(
                        0,
                        Cmd::S2cChat,
                        Code::Ok,
                        &S2cChat {
                            uid,
                            name: peer.name().into(),
                            room_id: self.id.clone(),
                            text,
                        },
                    ));
                }
            }
        }
        Ok(update)
    }
    fn remove(&mut self, uid: i64) {
        self.audience.remove(uid);
        self.offline.remove(&uid);
        self.members.remove(&uid);
        if let Ok(s) = self.seat(uid) {
            self.seats[s] = 0;
            self.ready[s] = false;
            self.competition = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // 单线程测试在让出执行权之前填满收件箱，避免依赖真实网络或慢事务的时序。
    impl RoomHandle {
        pub(crate) fn fill_mailbox_for_test(&self) {
            for _ in 0..self.sender.max_capacity() {
                let (reply, _) = oneshot::channel();
                assert!(
                    self.sender
                        .try_send(Request::Admin { fill: None, reply })
                        .is_ok()
                );
            }
        }
    }

    #[tokio::test]
    async fn shutdown_cancels_a_room_stuck_in_an_unfinished_write() {
        let (sender, receiver) = mpsc::channel(1);
        let task = tokio::spawn(async move {
            std::future::pending::<()>().await;
            drop(receiver);
        });
        let room = RoomHandle {
            sender,
            task: task.abort_handle(),
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            room.stop_within(Duration::from_millis(5)),
        )
        .await
        .unwrap();
        assert!(room.is_closed());
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn sixteen_hand_friend_room_requires_support_and_refuses_bots() {
        let (a, mut rx, _) = Peer::new(1, "one".into());
        let (b, _rx, _) = Peer::new(2, "two".into());
        let room = RoomHandle::spawn(
            "000010".into(),
            a.clone(),
            RoomConfig {
                turn_sec: 10,
                extra_sec: 20,
                game_mode: RoomGameMode::Full,
                clock_preset: ClockPreset::Custom,
                is_legacy_sixteen: true,
                is_bots_allowed: false,
                ..RoomConfig::default_single()
            },
            Backend::Memory,
            Some(Duration::from_millis(250)),
        );
        assert!(matches!(
            room.request(
                b.clone(),
                Command::Join {
                    peer: b.clone(),
                    accept_sixteen: false,
                    password: String::new(),
                }
            )
            .await,
            Err(Code::BadState)
        ));
        room.request(
            b.clone(),
            Command::Join {
                peer: b.clone(),
                accept_sixteen: true,
                password: String::new(),
            },
        )
        .await
        .unwrap();
        assert!(
            rx.recv()
                .await
                .unwrap()
                .decode_body::<S2cRoomState>()
                .unwrap()
                .sixteen
        );
        assert!(matches!(room.admin(Some(2)).await, Err(Code::BadState)));
        assert!(matches!(
            room.request(a.clone(), Command::BotDifficulty(1)).await,
            Err(Code::BadState)
        ));
        assert!(matches!(
            room.request(
                a.clone(),
                Command::AddBot {
                    seat: 1,
                    fill_all: false,
                    level: 0,
                }
            )
            .await,
            Err(Code::BadState)
        ));
        assert!(matches!(
            room.request(a, Command::Practice(1)).await,
            Err(Code::BadAction)
        ));
    }

    #[tokio::test]
    async fn owner_can_add_remove_and_fill_bots_in_single_hand_friend_room() {
        let (owner, mut owner_rx, _) = Peer::new(1, "owner".into());
        let (guest, _guest_rx, _) = Peer::new(2, "guest".into());
        let room = RoomHandle::spawn(
            "000012".into(),
            owner.clone(),
            RoomConfig::default_single(),
            Backend::Memory,
            Some(Duration::from_millis(250)),
        );
        room.request(
            guest.clone(),
            Command::Join {
                peer: guest.clone(),
                accept_sixteen: false,
                password: String::new(),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            room.request(
                guest.clone(),
                Command::AddBot {
                    seat: 1,
                    fill_all: false,
                    level: 0,
                }
            )
            .await
            .err(),
            Some(Code::PermDenied)
        );
        assert_eq!(
            room.request(
                owner.clone(),
                Command::AddBot {
                    seat: 1,
                    fill_all: false,
                    level: 4,
                }
            )
            .await
            .err(),
            Some(Code::BadAction)
        );
        assert_eq!(
            room.request(
                owner.clone(),
                Command::AddBot {
                    seat: 4,
                    fill_all: false,
                    level: 0,
                }
            )
            .await
            .err(),
            Some(Code::BadAction)
        );
        room.request(owner.clone(), Command::Sit(0)).await.unwrap();
        room.request(
            owner.clone(),
            Command::AddBot {
                seat: 2,
                fill_all: false,
                level: 0,
            },
        )
        .await
        .unwrap();
        let mut last_state = None;
        while let Ok(env) = owner_rx.try_recv() {
            if env.cmd == Cmd::S2cRoomState as i32 {
                last_state = Some(env.decode_body::<S2cRoomState>().unwrap());
            }
        }
        let state = last_state.unwrap();
        assert!(state.seats[2].uid < 0);
        assert!(state.seats[2].ready);
        assert_eq!(state.seats[2].name, "电脑3");
        assert_eq!(state.bot_level, 2);
        let bot_uid = state.seats[2].uid;

        assert_eq!(
            room.request(
                owner.clone(),
                Command::AddBot {
                    seat: 0,
                    fill_all: false,
                    level: 0,
                }
            )
            .await
            .err(),
            Some(Code::RoomFull)
        );
        assert_eq!(
            room.request(
                owner.clone(),
                Command::AddBot {
                    seat: 2,
                    fill_all: false,
                    level: 0,
                }
            )
            .await
            .err(),
            Some(Code::RoomFull)
        );

        room.request(owner.clone(), Command::Kick(bot_uid))
            .await
            .unwrap();
        let mut kicked_state = None;
        while let Ok(env) = owner_rx.try_recv() {
            if env.cmd == Cmd::S2cRoomState as i32 {
                kicked_state = Some(env.decode_body::<S2cRoomState>().unwrap());
            }
        }
        let kicked_state = kicked_state.unwrap();
        assert_eq!(kicked_state.seats[2].uid, 0);
        assert!(!kicked_state.seats[2].ready);

        room.request(
            owner.clone(),
            Command::AddBot {
                seat: 0,
                fill_all: true,
                level: 3,
            },
        )
        .await
        .unwrap();
        let mut filled_state = None;
        while let Ok(env) = owner_rx.try_recv() {
            if env.cmd == Cmd::S2cRoomState as i32 {
                filled_state = Some(env.decode_body::<S2cRoomState>().unwrap());
            }
        }
        let filled_state = filled_state.unwrap();
        assert_eq!(filled_state.bot_level, 3);
        for seat in 1..4 {
            assert!(filled_state.seats[seat].uid < 0);
            assert!(filled_state.seats[seat].ready);
        }
        assert_eq!(
            room.request(
                owner.clone(),
                Command::AddBot {
                    seat: 0,
                    fill_all: true,
                    level: 0,
                }
            )
            .await
            .err(),
            Some(Code::RoomFull)
        );

        room.request(owner.clone(), Command::Ready(true))
            .await
            .unwrap();
        room.request(owner.clone(), Command::Start).await.unwrap();
        let mut dealt = false;
        while let Ok(env) = owner_rx.try_recv() {
            if env.cmd == Cmd::S2cDeal as i32 {
                dealt = true;
            }
        }
        assert!(dealt);
        assert_eq!(
            room.request(
                owner.clone(),
                Command::AddBot {
                    seat: 1,
                    fill_all: false,
                    level: 0,
                }
            )
            .await
            .err(),
            Some(Code::BadState)
        );
        room.stop().await;
    }
    #[tokio::test]
    async fn practice_starts_three_bots_and_rejects_a_second_start() {
        let (owner, mut rx, _) = Peer::new(17, "owner".into());
        let room = RoomHandle::spawn(
            "123456".into(),
            owner.clone(),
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
        room.request(owner.clone(), Command::Practice(0))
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
            room.request(owner, Command::Practice(0)).await,
            Err(Code::BadState)
        ));
    }
    #[tokio::test]
    async fn closing_a_socket_does_not_dismiss_the_room_during_session_replacement() {
        let (old, _one, _) = Peer::new(1, "owner".into());
        let (new, mut two, _) = Peer::new(1, "owner".into());
        let room = RoomHandle::spawn(
            "000001".into(),
            old.clone(),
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
        let room = RoomHandle::spawn(
            "123456".into(),
            a.clone(),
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
        room.request(a.clone(), Command::Sit(0)).await.unwrap();
        room.request(
            b.clone(),
            Command::Join {
                peer: b.clone(),
                accept_sixteen: true,
                password: String::new(),
            },
        )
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

    fn memory_room_with_deal(
        auto_pass: Option<Duration>,
    ) -> (Room, [Peer; 4], [crate::network::peer::TestInbox; 4]) {
        use rand::{SeedableRng, rngs::StdRng};
        let p0 = Peer::new(1, "p1".into());
        let p1 = Peer::new(2, "p2".into());
        let p2 = Peer::new(3, "p3".into());
        let p3 = Peer::new(4, "p4".into());
        let peers = [p0.0, p1.0, p2.0, p3.0];
        let rxs = [p0.1, p1.1, p2.1, p3.1];
        let wall = Game::shuffled_wall(&mut StdRng::seed_from_u64(390));
        let header = Header {
            version: 1,
            room: "123456".into(),
            owner: 1,
            seats: [1, 2, 3, 4],
            names: ["p1", "p2", "p3", "p4"].map(str::to_owned),
            free_secs: 10,
            reserve_secs: 20,
            practice_test: false,
            bot_level: 0,
            mode: MatchMode::Casual.into(),
            competition: None,
            id: "a".repeat(32),
            wall: wall.into_iter().map(Tile::wire).collect(),
            result: vec![],
            ballot: vec![],
            vote_elapsed: None,
            rules: None,
        };
        let now = Instant::now();
        let (round, _) = Round::open(&header, now).unwrap();
        let members = peers.iter().map(|p| (p.uid(), p.clone())).collect();
        let room = Room {
            id: "123456".into(),
            owner: 1,
            members,
            names: HashMap::new(),
            offline: HashSet::new(),
            invited: HashSet::new(),
            seats: [1, 2, 3, 4],
            ready: [true; 4],
            game: Some(round),
            practice_test: false,
            bot_level: 0,
            mode: MatchMode::Casual,
            config: RoomConfig {
                turn_sec: 10,
                extra_sec: 20,
                game_mode: RoomGameMode::Single,
                clock_preset: ClockPreset::Custom,
                is_legacy_sixteen: false,
                ..RoomConfig::default_single()
            },
            competition: None,
            between: None,
            paused: None,
            ballot: None,
            audience: Audience::default(),
            auto_pass,
            auto_passed: HashSet::new(),
            backend: Backend::Memory,
        };
        (room, peers, rxs)
    }

    #[tokio::test]
    async fn auto_pass_batches_unplayable_seats_and_accepts_one_late_legacy_pass() {
        let (mut room, peers, _) = memory_room_with_deal(Some(Duration::from_millis(250)));
        let discard = room
            .game
            .as_ref()
            .unwrap()
            .game
            .legal_actions(0)
            .unwrap()
            .into_iter()
            .find(|a| a.r#type == ActionType::ActDiscard as i32)
            .unwrap();
        room.play(0, discard, Instant::now()).await.unwrap();
        let round = room.game.as_ref().unwrap();
        let turn = round.game.turn();
        assert!(round.auto_pass_at.is_some());
        let expected_unplayable = round.game.unplayable_responders().unwrap();
        assert!(!expected_unplayable.is_empty());
        let due = round.auto_pass_at.unwrap();
        room.advance_timer(due).await.unwrap();
        let round = room.game.as_ref().unwrap();
        if round.game.turn() == turn {
            assert!(round.auto_pass_at.is_none());
        }
        assert!(!room.auto_passed.is_empty());
        let &(uid, passed_turn) = room.auto_passed.iter().next().unwrap();
        assert_eq!(passed_turn, turn);
        let seat = room.seat(uid).unwrap();
        let pass = C2sAction {
            turn_id: turn,
            r#type: ActionType::ActPass.into(),
            ..Default::default()
        };
        // First late pass is silently accepted, second is rejected.
        room.handle(peers[seat].clone(), Command::Action(pass))
            .await
            .unwrap();
        assert!(
            room.handle(peers[seat].clone(), Command::Action(pass))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn coalesced_response_passes_commit_together_and_preserve_errors_and_settlement() {
        let (mut room, peers, _) = memory_room_with_deal(None);
        let discard = room
            .game
            .as_ref()
            .unwrap()
            .game
            .legal_actions(0)
            .unwrap()
            .into_iter()
            .find(|a| a.r#type == ActionType::ActDiscard as i32)
            .unwrap();
        room.play(0, discard, Instant::now()).await.unwrap();
        let turn = room.game.as_ref().unwrap().game.turn();
        let step_before = room.game.as_ref().unwrap().step;
        let pass = C2sAction {
            turn_id: turn,
            r#type: ActionType::ActPass.into(),
            ..Default::default()
        };
        let (tx, mut rx) = mpsc::channel(8);
        let (r1, rx1) = oneshot::channel();
        let (r2, rx2) = oneshot::channel();
        let (r3, rx3) = oneshot::channel();
        // Queue seat 2 and seat 3 passes while handling seat 1 pass; all 3 resolve in one batch.
        tx.send(Request::Player {
            peer: peers[2].clone(),
            cmd: Command::Action(pass),
            reply: r2,
        })
        .await
        .unwrap();
        tx.send(Request::Player {
            peer: peers[3].clone(),
            cmd: Command::Action(pass),
            reply: r3,
        })
        .await
        .unwrap();
        let mut pending = VecDeque::new();
        room.handle_response_actions(peers[1].clone(), pass, r1, &mut rx, &mut pending)
            .await;
        assert!(rx1.await.unwrap().is_ok());
        assert!(rx2.await.unwrap().is_ok());
        assert!(rx3.await.unwrap().is_ok());
        assert!(pending.is_empty());
        let round = room.game.as_ref().unwrap();
        assert_eq!(round.step, step_before + 3);
        assert_eq!(round.game.turn(), turn + 1);
    }

    #[tokio::test]
    async fn snapshot_waits_cache_reuses_same_turn_and_invalidates_on_turn_change() {
        let (mut room, peers, mut rxs) = memory_room_with_deal(None);
        room.snapshot(&peers[0], 1, true).await.unwrap();
        let turn = room.game.as_ref().unwrap().game.turn();
        assert!(room.game.as_ref().unwrap().cached_waits(0).is_some());
        let first = rxs[0]
            .try_recv()
            .unwrap()
            .decode_body::<S2cGameSnapshot>()
            .unwrap();
        room.snapshot(&peers[0], 2, true).await.unwrap();
        let second = rxs[0]
            .try_recv()
            .unwrap()
            .decode_body::<S2cGameSnapshot>()
            .unwrap();
        assert_eq!(first.waits, second.waits);
        let discard = first
            .legal_actions
            .into_iter()
            .find(|a| a.r#type == ActionType::ActDiscard as i32)
            .unwrap();
        room.play(0, discard, Instant::now()).await.unwrap();
        assert_ne!(room.game.as_ref().unwrap().game.turn(), turn);
        assert!(room.game.as_ref().unwrap().cached_waits(0).is_none());
    }

    #[tokio::test]
    async fn ranked_snapshot_disables_waits_and_claim_hints() {
        let (mut room, peers, mut rxs) = memory_room_with_deal(None);
        room.competition = Some(Competition::ranked([1, 2, 3, 4], 4).unwrap());
        room.snapshot(&peers[0], 1, true).await.unwrap();
        let snap = rxs[0]
            .try_recv()
            .unwrap()
            .decode_body::<S2cGameSnapshot>()
            .unwrap();
        assert!(snap.waits.is_empty());
        assert!(snap.claim_hints.is_empty());
        assert!(snap.discard_hints.is_empty());
        assert!(room.game.as_ref().unwrap().cached_waits(0).is_none());
    }

    #[tokio::test]
    async fn friend_east_and_south_series_enforce_guards_winds_and_complete_on_time() {
        for (game_mode, expected_hands) in [(RoomGameMode::East, 4u8), (RoomGameMode::South, 8u8)] {
            let (mut room, peers, mut rxs) = memory_room_with_deal(None);
            room.game = None;
            room.competition = None;
            room.between = None;
            room.mode = MatchMode::Unknown;
            room.config = RoomConfig {
                clock_preset: ClockPreset::NoReserve,
                turn_sec: 20,
                extra_sec: 0,
                game_mode,
                is_legacy_sixteen: false,
                is_bots_allowed: false,
                ..RoomConfig::default_single()
            };
            let state = room.state(String::new());
            let settings = state.settings.expect("room settings present");
            assert_eq!(settings.clock_preset, ClockPreset::NoReserve as i32);
            assert_eq!(settings.turn_sec, 20);
            assert_eq!(settings.extra_sec, 0);
            assert_eq!(settings.game_mode, game_mode as i32);
            assert_eq!(settings.total_hands, u32::from(expected_hands));
            assert!(!state.sixteen);

            let (guest, _guest_rx, _) = Peer::new(99, "guest".into());
            assert_eq!(
                room.handle(
                    guest.clone(),
                    Command::Join {
                        peer: guest.clone(),
                        accept_sixteen: false,
                        password: String::new(),
                    }
                )
                .await
                .err(),
                Some(Code::BadState)
            );
            assert!(
                room.handle(
                    guest.clone(),
                    Command::Join {
                        peer: guest,
                        accept_sixteen: true,
                        password: String::new(),
                    }
                )
                .await
                .is_ok()
            );
            assert_eq!(room.admin(Some(2)).err(), Some(Code::BadState));
            assert_eq!(
                room.handle(peers[0].clone(), Command::BotDifficulty(1))
                    .await
                    .err(),
                Some(Code::BadState)
            );
            assert_eq!(
                room.handle(
                    peers[0].clone(),
                    Command::AddBot {
                        seat: 0,
                        fill_all: true,
                        level: 0
                    }
                )
                .await
                .err(),
                Some(Code::BadState)
            );
            assert_eq!(
                room.handle(peers[0].clone(), Command::Practice(1))
                    .await
                    .err(),
                Some(Code::BadAction)
            );

            for hand in 1..=expected_hands {
                room.start(MatchMode::Friend, None).await.unwrap();
                let (turn_id, banker_uid) = {
                    let round = room.game.as_ref().unwrap();
                    let deal_snap = round.game.snapshot(0, Instant::now()).unwrap();
                    assert_eq!(deal_snap.turn_ms, 20_000);
                    assert_eq!(deal_snap.extra_left_ms, [0; 4]);
                    assert_eq!(deal_snap.wind, 0x41 + u32::from((hand - 1) / 4));
                    (round.game.turn(), room.seats[0])
                };
                let banker_seat = room.seat(banker_uid).unwrap();
                room.play(
                    banker_seat,
                    C2sAction {
                        turn_id,
                        r#type: ActionType::ActHu as i32,
                        ..Default::default()
                    },
                    Instant::now(),
                )
                .await
                .unwrap();
                let view = room.competition.as_ref().unwrap().view();
                assert!(!view.ranked);
                assert_eq!(view.hand, u32::from(hand));
                assert_eq!(view.total_hands, u32::from(expected_hands));
                assert_eq!(view.complete, hand == expected_hands);
                assert_eq!(room.between.is_some(), hand < expected_hands);
                if hand == expected_hands {
                    assert_eq!(view.standard_twelfths.iter().sum::<u32>(), 84);
                }
            }
            // Clear receiver buffers before verifying replay readiness.
            for rx in &mut rxs {
                while rx.try_recv().is_ok() {}
            }
            // After series completion, owner can start a brand-new series of the same format.
            for s in 0..4 {
                room.ready[s] = true;
            }
            room.start(MatchMode::Friend, None).await.unwrap();
            let restarted = room.competition.as_ref().unwrap().view();
            assert!(!restarted.ranked);
            assert_eq!(restarted.hand, 1);
            assert_eq!(restarted.total_hands, u32::from(expected_hands));
        }
    }

    #[tokio::test]
    async fn restore_preserves_east_mode_and_zero_reserve_clock() {
        let wall = Game::shuffled_wall(&mut rand::rng())
            .into_iter()
            .map(Tile::wire)
            .collect();
        let header = Header {
            version: 1,
            room: "000222".into(),
            owner: 1,
            seats: [1, 2, 3, 4],
            names: Default::default(),
            free_secs: 20,
            reserve_secs: 0,
            practice_test: false,
            bot_level: 0,
            mode: MatchMode::Friend.into(),
            competition: Some(Competition::with_hands([1, 2, 3, 4], false, 4).unwrap()),
            id: "c".repeat(32),
            wall,
            result: vec![],
            ballot: vec![],
            vote_elapsed: None,
            rules: None,
        };
        let restored = RoomHandle::restore(Backend::Memory, header, &[], None).unwrap();
        assert_eq!(restored.0.config.clock_preset, ClockPreset::NoReserve);
        assert_eq!(restored.0.config.turn_sec, 20);
        assert_eq!(restored.0.config.extra_sec, 0);
        assert_eq!(restored.0.config.game_mode, RoomGameMode::East);
        assert!(!restored.0.config.is_legacy_sixteen);
        let state = restored.0.state(String::new());
        let settings = state.settings.unwrap();
        assert_eq!(settings.clock_preset, ClockPreset::NoReserve as i32);
        assert_eq!(settings.game_mode, RoomGameMode::East as i32);
        assert_eq!(settings.total_hands, 4);
    }

    #[tokio::test]
    async fn extended_policies_watch_chat_hints_bots_password_and_friends_only() {
        let (mut room, peers, mut rxs) = memory_room_with_deal(None);
        let friends = std::sync::Arc::new(HashSet::from([(1i64, 50i64)]));
        room.backend = Backend::MemoryFriends(friends);
        room.config = RoomConfig::from_create(&C2sRoomCreate {
            settings: Some(RoomSettings {
                game_mode: RoomGameMode::Single.into(),
                min_fan: Some(1),
                hints_policy: HintsPolicy::Disabled.into(),
                watch_policy: WatchPolicy::DelayedOnly.into(),
                chat_policy: ChatPolicy::MuteInPlay.into(),
                allow_bots: Some(false),
                friends_only: true,
                ..Default::default()
            }),
            password: "pw123".into(),
            ..Default::default()
        })
        .unwrap();

        assert_eq!(room.admin(Some(2)).err(), Some(Code::BadState));
        assert_eq!(
            room.handle(peers[0].clone(), Command::BotDifficulty(1))
                .await
                .err(),
            Some(Code::BadState)
        );
        assert_eq!(
            room.handle(peers[0].clone(), Command::Practice(1))
                .await
                .err(),
            Some(Code::BadState)
        );
        assert_eq!(
            room.handle(
                peers[0].clone(),
                Command::Chat {
                    room_only: true,
                    text: b"hi".to_vec(),
                }
            )
            .await
            .err(),
            Some(Code::PermDenied)
        );
        room.snapshot(&peers[0], 1, true).await.unwrap();
        let snap = rxs[0]
            .try_recv()
            .unwrap()
            .decode_body::<S2cGameSnapshot>()
            .unwrap();
        assert!(snap.waits.is_empty());
        assert!(snap.claim_hints.is_empty());
        assert!(snap.discard_hints.is_empty());

        let (friend, _f_rx, _) = Peer::new(50, "friend".into());
        let (stranger, _s_rx, _) = Peer::new(60, "stranger".into());
        assert_eq!(
            room.handle(
                friend.clone(),
                Command::Join {
                    peer: friend.clone(),
                    accept_sixteen: false,
                    password: "wrong".into(),
                }
            )
            .await
            .err(),
            Some(Code::PermDenied)
        );
        assert_eq!(
            room.handle(
                stranger.clone(),
                Command::Join {
                    peer: stranger.clone(),
                    accept_sixteen: false,
                    password: "pw123".into(),
                }
            )
            .await
            .err(),
            Some(Code::PermDenied)
        );
        assert_eq!(
            room.handle(
                friend.clone(),
                Command::Watch {
                    mode: WatchMode::Live,
                    seq: 1,
                    join: true,
                    password: "pw123".into(),
                }
            )
            .await
            .err(),
            Some(Code::PermDenied)
        );
        room.handle(
            friend.clone(),
            Command::Watch {
                mode: WatchMode::Delayed,
                seq: 1,
                join: true,
                password: "pw123".into(),
            },
        )
        .await
        .unwrap();

        room.config.watch_policy = WatchPolicy::Disabled;
        assert_eq!(
            room.handle(
                friend,
                Command::Watch {
                    mode: WatchMode::Delayed,
                    seq: 2,
                    join: false,
                    password: String::new(),
                }
            )
            .await
            .err(),
            Some(Code::PermDenied)
        );

        room.config.chat_policy = ChatPolicy::Disabled;
        room.game = None;
        assert_eq!(
            room.handle(
                peers[0].clone(),
                Command::Chat {
                    room_only: true,
                    text: b"hi".to_vec(),
                }
            )
            .await
            .err(),
            Some(Code::PermDenied)
        );
        room.handle(peers[0].clone(), Command::Invite(stranger.clone()))
            .await
            .unwrap();
        room.handle(
            stranger.clone(),
            Command::Join {
                peer: stranger,
                accept_sixteen: false,
                password: "pw123".into(),
            },
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn random_seats_fixed_rotation_no_flowers_and_restore_rules() {
        let (mut room, _peers, mut rxs) = memory_room_with_deal(None);
        room.game = None;
        room.competition = None;
        room.between = None;
        room.config = RoomConfig::from_create(&C2sRoomCreate {
            settings: Some(RoomSettings {
                game_mode: RoomGameMode::South.into(),
                min_fan: Some(1),
                seat_order: SeatOrderPolicy::Random.into(),
                seat_rotation: SeatRotationPolicy::Fixed.into(),
                flower_policy: FlowerPolicy::NoFlowers.into(),
                false_hu_policy: FalseHuPolicy::Forbid.into(),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();

        let mut hand1_seats = [0i64; 4];
        for hand in 1..=8u8 {
            room.start(MatchMode::Friend, None).await.unwrap();
            if hand == 1 {
                hand1_seats = room.seats;
                let mut sorted = hand1_seats;
                sorted.sort_unstable();
                assert_eq!(sorted, [1, 2, 3, 4]);
            }
            if hand == 5 {
                assert_eq!(room.seats, hand1_seats);
            }
            let round = room.game.as_ref().unwrap();
            let snap = round.game.snapshot(0, Instant::now()).unwrap();
            assert_eq!(snap.wall_left, 83);
            assert!(snap.seats.iter().all(|s| s.flowers.is_empty()));
            let turn_id = round.game.turn();
            let banker_seat = room.seat(room.seats[0]).unwrap();
            let _ = room
                .play(
                    banker_seat,
                    C2sAction {
                        turn_id,
                        r#type: ActionType::ActHu as i32,
                        ..Default::default()
                    },
                    Instant::now(),
                )
                .await;
            if hand == 1 {
                let mut h = room.header("d".repeat(32), room.seats, room.competition.clone());
                h.wall = Game::shuffled_wall_with_flowers(&mut rand::rng(), false)
                    .into_iter()
                    .map(Tile::wire)
                    .collect();
                let restored = RoomHandle::restore(Backend::Memory, h, &[], None).unwrap();
                assert_eq!(restored.0.config, room.config);
            }
            let mut comp = room.competition.clone().unwrap();
            assert!(comp.settle([0; 4]));
            room.game = None;
            room.competition = Some(comp.clone());
            room.between = (!comp.complete()).then(|| {
                (
                    Instant::now() + Duration::from_secs(BREAK_SECS),
                    S2cSettle::default(),
                )
            });
            for rx in &mut rxs {
                while rx.try_recv().is_ok() {}
            }
        }
        assert!(room.competition.as_ref().unwrap().complete());
    }
}
