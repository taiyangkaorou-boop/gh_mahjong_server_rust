//! 以初始牌墙和每次已接受的动作重建房间，暂停期间不推进比赛时钟。
use super::{
    competition::Competition,
    settings::{LEGACY_MIN_TURN_SECS, MAX_EXTRA_SECS, MAX_TURN_SECS, PersistedRules},
    state_machine::{
        Game, GameError, GameRules, SeatFrame, WALL_TILES_NO_FLOWERS, WALL_TILES_WITH_FLOWERS,
    },
};
use crate::{proto::*, storage::ReplayFrame, tile::Tile};
use prost::Message;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const MAX_HAND_ELAPSED: Duration = Duration::from_secs(7 * 86400);

/// 每盘只持久化一次牌墙，绝不通过公开接口序列化此结构。
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Header {
    pub version: u8,
    pub room: String,
    pub owner: i64,
    pub seats: [i64; 4],
    pub names: [String; 4],
    pub free_secs: u64,
    pub reserve_secs: u64,
    pub practice_test: bool,
    pub bot_level: u32,
    #[serde(default)]
    pub mode: i32,
    pub competition: Option<Competition>,
    pub id: String,
    pub wall: Vec<u8>,
    /// 局间保留上盘结算，下一次发牌时替换。
    pub result: Vec<u8>,
    /// 旧版存档和没有进行中投票的桌均可缺省。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ballot: Vec<u8>,
    /// 投票未产生牌局动作时，单独记录已确认的本盘时长。下一条动作会接替此进度。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vote_elapsed: Option<Duration>,
    /// 扩展好友房规则快照（标准默认配置省略此字段以兼容旧存档）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<PersistedRules>,
}
impl Header {
    pub fn game_rules(&self) -> GameRules {
        self.rules
            .as_ref()
            .map_or_else(GameRules::default, PersistedRules::game_rules)
    }

    pub fn validate(&self) -> Result<(), GameError> {
        if self.version != 1
            || self.owner <= 0
            || self.room.len() != 6
            || !self.room.bytes().all(|b| b.is_ascii_digit())
            || self.id.len() != 32
            || !self.id.bytes().all(|b| b.is_ascii_hexdigit())
            || !(LEGACY_MIN_TURN_SECS..=u64::from(MAX_TURN_SECS)).contains(&self.free_secs)
            || self.reserve_secs > u64::from(MAX_EXTRA_SECS)
            || self.bot_level > 3
            || self
                .seats
                .iter()
                .enumerate()
                .any(|(i, &uid)| uid == 0 || self.seats[..i].contains(&uid))
        {
            return Err(GameError::BadAction);
        }
        let bots = self.seats.iter().filter(|&&p| p < 0).count();
        let mode_valid = match MatchMode::try_from(self.mode).map_err(|_| GameError::BadAction)? {
            MatchMode::Unknown => true,
            MatchMode::Ranked => self.competition.as_ref().is_some_and(|c| c.ranked),
            MatchMode::Friend => bots == 0 && self.competition.as_ref().is_none_or(|c| !c.ranked),
            MatchMode::Casual => bots == 0 && self.competition.is_none(),
            MatchMode::Practice => {
                bots == 3 && self.competition.is_none() && self.seats.contains(&self.owner)
            }
            MatchMode::Mixed => bots > 0 && self.competition.is_none(),
        };
        if !mode_valid {
            return Err(GameError::BadAction);
        }
        if let Some(c) = &self.competition {
            if !c.valid_progress()
                || c.seats() != self.seats
                || !self.seats.contains(&self.owner)
                || c.complete()
                || self.seats.iter().any(|&uid| uid < 0)
                || self.practice_test
                || c.settled == self.result.is_empty()
            {
                return Err(GameError::BadAction);
            }
        } else if !self.result.is_empty() {
            return Err(GameError::BadAction);
        }
        if let Some(r) = &self.rules {
            r.validate()?;
            if self.competition.as_ref().is_some_and(|c| c.ranked)
                && (r.min_fan != super::settings::DEFAULT_MIN_FAN
                    || !r.has_flowers
                    || !r.is_false_hu_allowed
                    || r.seat_rotation == SeatRotationPolicy::Fixed as i32)
            {
                return Err(GameError::BadAction);
            }
        }
        let expected_wall = if self.game_rules().has_flowers {
            WALL_TILES_WITH_FLOWERS
        } else {
            WALL_TILES_NO_FLOWERS
        };
        if self.result.is_empty() && self.wall.len() != expected_wall
            || !self.result.is_empty() && (!self.wall.is_empty() || self.vote_elapsed.is_some())
            || self.vote_elapsed.is_some_and(|t| t > MAX_HAND_ELAPSED)
        {
            return Err(GameError::BadAction);
        }
        Ok(())
    }

    pub fn intermission(&self) -> Result<Option<S2cSettle>, GameError> {
        self.validate()?;
        if self.result.is_empty() {
            return Ok(None);
        }
        let result = S2cSettle::decode(self.result.as_slice()).map_err(|_| GameError::BadAction)?;
        if result.match_id != self.id
            || result.competition != self.competition.as_ref().map(Competition::view)
            || result.scores.len() != 4
            || result.scores.iter().copied().map(i64::from).sum::<i64>() != 0
            || result
                .competition
                .as_ref()
                .is_some_and(|c| c.hand == 1 && c.totals != result.scores)
        {
            return Err(GameError::BadAction);
        }
        Ok(Some(result))
    }
}

/// 记录实际动作而非重新执行 AI 决策，未产生广播的过牌也不能丢失。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Move {
    pub seat: usize,
    pub elapsed: Duration,
    pub action: Vec<u8>,
}

type CachedAdvice = (u32, Vec<WaitHint>, Vec<ClaimHint>, Vec<DiscardHint>);

pub(super) struct Round {
    pub game: Game,
    pub id: String,
    pub frames: [Vec<ReplayFrame>; 4],
    pub step: i32,
    pub auto_pass_at: Option<Instant>,
    pub dirty_vote_clock: bool,
    waits_cache: [Option<CachedAdvice>; 4],
    // 以本次启动的单调时钟为锚点，不将进程内 Instant 写入数据库。
    base: Instant,
    resumed: Instant,
    elapsed: Duration,
}

impl Round {
    pub fn open(h: &Header, now: Instant) -> Result<(Self, Vec<SeatFrame>), GameError> {
        h.validate()?;
        let wall = h
            .wall
            .iter()
            .map(|&b| Tile::try_from(u32::from(b)).map_err(|_| GameError::BadAction))
            .collect::<Result<Vec<_>, _>>()?;
        let (game, mut frames) = Game::deal_with_rules(
            wall,
            now,
            Duration::from_secs(h.free_secs),
            Duration::from_secs(h.reserve_secs),
            h.competition.as_ref().map_or(1, |c| c.hand),
            h.game_rules(),
        )?;
        if let Some(c) = &h.competition {
            for f in frames
                .iter_mut()
                .filter(|f| f.envelope.cmd == Cmd::S2cDeal as i32)
            {
                let mut deal: S2cDeal =
                    f.envelope.decode_body().map_err(|_| GameError::BadAction)?;
                deal.competition = Some(c.view());
                f.envelope = Envelope::with_body(0, Cmd::S2cDeal, Code::Ok, &deal);
            }
        }
        let mut r = Self {
            game,
            id: h.id.clone(),
            frames: Default::default(),
            step: 0,
            auto_pass_at: None,
            dirty_vote_clock: false,
            waits_cache: Default::default(),
            base: now,
            resumed: now,
            elapsed: Duration::ZERO,
        };
        r.record(&frames, Duration::ZERO);
        Ok((r, frames))
    }

    pub fn restore(h: &Header, moves: &[Move], now: Instant) -> Result<Self, GameError> {
        let (mut r, _) = Self::open(h, now)?;
        for m in moves {
            if m.elapsed < r.elapsed || m.elapsed > MAX_HAND_ELAPSED {
                return Err(GameError::BadAction);
            }
            let action =
                C2sAction::decode(m.action.as_slice()).map_err(|_| GameError::BadAction)?;
            let time = now.checked_add(m.elapsed).ok_or(GameError::BadAction)?;
            let frames = r.game.apply(m.seat, action, time)?;
            if r.game.settlement.is_some() {
                return Err(GameError::BadAction);
            }
            r.step += 1;
            r.elapsed = m.elapsed;
            r.record(&frames, m.elapsed);
        }
        if let Some(elapsed) = h.vote_elapsed {
            if elapsed < r.elapsed {
                return Err(GameError::BadAction);
            }
            // 只推进逻辑时钟，不生成虚构动作或向四份回放插入投票帧。
            r.elapsed = elapsed;
            r.dirty_vote_clock = true;
        }
        if !h.ballot.is_empty() {
            r.dirty_vote_clock = true;
        }
        Ok(r)
    }

    pub fn cached_waits(&self, seat: usize) -> Option<(&[WaitHint], &[ClaimHint], &[DiscardHint])> {
        let (turn, hints, claims, discards) = self.waits_cache.get(seat)?.as_ref()?;
        (*turn == self.game.turn()).then_some((
            hints.as_slice(),
            claims.as_slice(),
            discards.as_slice(),
        ))
    }
    pub fn cache_waits(
        &mut self,
        seat: usize,
        turn: u32,
        hints: Vec<WaitHint>,
        claims: Vec<ClaimHint>,
        discards: Vec<DiscardHint>,
    ) {
        if seat < 4 && turn == self.game.turn() {
            self.waits_cache[seat] = Some((turn, hints, claims, discards));
        }
    }
    pub fn sync_auto_pass(&mut self, delay: Option<Duration>, prev_turn: u32, now: Instant) {
        if !self.game.responding() {
            self.auto_pass_at = None;
        } else if self.game.turn() != prev_turn {
            self.auto_pass_at = delay.map(|d| now + d);
        }
    }
    pub fn arm_auto_pass(&mut self, delay: Option<Duration>, now: Instant) {
        self.auto_pass_at = if self.game.responding() {
            delay.map(|d| now + d)
        } else {
            None
        };
    }

    pub fn resume(&mut self, now: Instant) {
        self.resumed = now;
    }
    /// 提交期间房间暂不接收操作，数据库延时不能扣减下一位玩家的思考时间。
    pub fn checkpoint(&mut self, elapsed: Duration, now: Instant) {
        self.elapsed = elapsed;
        self.resume(now);
    }
    pub fn elapsed(&self, now: Instant) -> Duration {
        self.elapsed + now.saturating_duration_since(self.resumed)
    }
    pub fn time(&self, now: Instant) -> Instant {
        self.base + self.elapsed(now)
    }
    pub fn wakeup(&self, hosted: [bool; 4], now: Instant) -> Option<Instant> {
        let time = self.time(now);
        self.game
            .next_wakeup(hosted, time)
            .map(|d| now + d.saturating_duration_since(time))
    }
    pub fn record(&mut self, frames: &[SeatFrame], elapsed: Duration) {
        Self::append_frames(&mut self.frames, frames, elapsed);
    }
    pub fn final_frames(&self, frames: &[SeatFrame], elapsed: Duration) -> [Vec<ReplayFrame>; 4] {
        let mut replay = self.frames.clone();
        Self::append_frames(&mut replay, frames, elapsed);
        replay
    }
    fn append_frames(replay: &mut [Vec<ReplayFrame>; 4], frames: &[SeatFrame], elapsed: Duration) {
        for f in frames {
            replay[f.seat].push(ReplayFrame {
                at_ms: elapsed.as_millis() as u64,
                envelope: f.envelope.encode_to_vec(),
                private_tile: f.replay_tile.map(Tile::wire),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{SeedableRng, rngs::StdRng};
    fn header() -> Header {
        Header {
            version: 1,
            room: "001234".into(),
            owner: 1,
            seats: [1, 2, 3, 4],
            names: Default::default(),
            free_secs: 10,
            reserve_secs: 20,
            practice_test: false,
            bot_level: 0,
            mode: 0,
            competition: Some(Competition::new([1, 2, 3, 4], true)),
            id: "a".repeat(32),
            wall: Game::shuffled_wall(&mut StdRng::seed_from_u64(39))
                .into_iter()
                .map(Tile::wire)
                .collect(),
            result: vec![],
            ballot: vec![],
            vote_elapsed: None,
            rules: None,
        }
    }
    #[test]
    fn vote_clock_is_monotone_and_restores_used_reserve_without_extra_replay_frames() {
        let t = Instant::now();
        let original = header();
        let (round, _) = Round::open(&original, t).unwrap();
        let at = Duration::from_millis(13_250);
        let with_clock = |elapsed: Duration| {
            let mut value = serde_json::to_value(&original).unwrap();
            value["vote_elapsed"] = serde_json::to_value(elapsed).unwrap();
            serde_json::from_value::<Header>(value).unwrap()
        };
        let later = t + Duration::from_secs(123);
        let restored = Round::restore(&with_clock(at), &[], later).unwrap();
        assert_eq!(restored.step, 0);
        assert_eq!(
            restored.frames.each_ref().map(Vec::len),
            round.frames.each_ref().map(Vec::len)
        );
        assert_eq!(
            restored.game.snapshot(0, restored.time(later)).unwrap(),
            round.game.snapshot(0, t + at).unwrap()
        );
        let (seat, action) = round
            .game
            .automatic_action([true; 4], t + at)
            .unwrap()
            .unwrap();
        let entry = Move {
            seat,
            action: action.encode_to_vec(),
            elapsed: at,
        };
        assert!(
            Round::restore(&with_clock(at - Duration::from_millis(1)), &[entry], later).is_err()
        );
        assert!(
            Round::restore(&with_clock(Duration::from_secs(7 * 86400 + 1)), &[], later).is_err()
        );
    }

    #[test]
    fn database_delay_is_excluded_and_final_frames_do_not_mutate_live_replay() {
        let t = Instant::now();
        let (mut r, frames) = Round::open(&header(), t).unwrap();
        r.checkpoint(Duration::from_secs(1), t + Duration::from_secs(10));
        assert_eq!(
            r.time(t + Duration::from_secs(12)),
            t + Duration::from_secs(3)
        );
        let before = r.frames.each_ref().map(Vec::len);
        for _ in 0..2 {
            let replay = r.final_frames(&frames, Duration::from_secs(3));
            assert_eq!(replay.each_ref().map(Vec::len), before.map(|n| n * 2));
            assert_eq!(r.frames.each_ref().map(Vec::len), before);
        }
    }
    #[test]
    fn restored_mid_response_preserves_pass_reserve_wall_and_all_private_frames() {
        let h = header();
        let t = Instant::now();
        let (mut r, _) = Round::open(&h, t).unwrap();
        let mut journal = Vec::new();
        for sec in [13, 25] {
            let elapsed = Duration::from_secs(sec);
            let (s, a) = r
                .game
                .automatic_action([true; 4], t + elapsed)
                .unwrap()
                .unwrap();
            let frames = r.game.apply(s, a, t + elapsed).unwrap();
            r.record(&frames, elapsed);
            journal.push(Move {
                seat: s,
                elapsed,
                action: a.encode_to_vec(),
            });
        }
        let later = t + Duration::from_secs(3600);
        let mut restored = Round::restore(&h, &journal, later).unwrap();
        assert_eq!(restored.step, 2);
        assert_eq!(
            serde_json::to_value(&restored.frames).unwrap(),
            serde_json::to_value(&r.frames).unwrap()
        );
        let resume = later + Duration::from_secs(60);
        restored.resume(resume);
        for seat in 0..4 {
            assert_eq!(
                restored.game.snapshot(seat, restored.time(resume)).unwrap(),
                r.game.snapshot(seat, t + Duration::from_secs(25)).unwrap()
            );
        }
        for n in 26..80 {
            let time = t + Duration::from_secs(n);
            let rt = restored.time(resume + Duration::from_secs(n - 25));
            let (s, a) = r.game.automatic_action([true; 4], time).unwrap().unwrap();
            assert_eq!(
                restored.game.automatic_action([true; 4], rt).unwrap(),
                Some((s, a))
            );
            assert!(
                r.game
                    .apply(s, a, time)
                    .unwrap()
                    .iter()
                    .map(|f| &f.envelope)
                    .eq(restored
                        .game
                        .apply(s, a, rt)
                        .unwrap()
                        .iter()
                        .map(|f| &f.envelope))
            );
        }
    }
    #[test]
    fn recovery_rejects_invalid_competition_identity_scores_and_intermission() {
        for (path, value) in [
            ("id", serde_json::json!("bad-id")),
            ("totals", serde_json::json!([1, 0, 0, 0])),
            ("totals", serde_json::json!([2, -2, 0, 0])),
        ] {
            let mut data = serde_json::to_value(header()).unwrap();
            data["competition"][path] = value;
            let h: Header = serde_json::from_value(data).unwrap();
            assert!(h.validate().is_err(), "accepted corrupt {path}");
        }
        let mut h = header();
        h.owner = 9;
        assert!(h.validate().is_err());
        h.owner = 1;
        let c = h.competition.as_mut().unwrap();
        assert!(c.settle([32, -16, -8, -8]));
        let mut result = S2cSettle {
            match_id: h.id.clone(),
            competition: Some(c.view()),
            scores: vec![32, -16, -8, -8],
            ..Default::default()
        };
        h.wall.clear();
        h.result = result.encode_to_vec();
        assert_eq!(h.intermission().unwrap(), Some(result.clone()));
        for scores in [vec![], vec![1, 0, 0, 0], vec![0, 0, 0, 0]] {
            result.scores = scores;
            h.result = result.encode_to_vec();
            assert!(h.intermission().is_err());
        }
    }

    #[test]
    fn invalid_or_incompatible_journals_are_rejected() {
        let mut h = header();
        let entry = Move {
            seat: 3,
            elapsed: Duration::ZERO,
            action: vec![255],
        };
        assert!(Round::restore(&h, &[entry], Instant::now()).is_err());
        h.seats[2] = h.seats[0];
        assert!(h.validate().is_err());
        let mut h = header();
        h.competition.as_mut().unwrap().hand = 0;
        assert!(h.validate().is_err());
        h = header();
        h.version = 2;
        assert!(h.validate().is_err());
    }

    #[test]
    fn validates_zero_reserve_long_clocks_and_friend_series_headers() {
        let now = Instant::now();
        for (free_secs, reserve_secs) in [(20, 0), (5, 60), (200, 200), (3_600, 86_400)] {
            let mut h = header();
            h.free_secs = free_secs;
            h.reserve_secs = reserve_secs;
            h.validate().unwrap();
            let (round, _) = Round::open(&h, now).unwrap();
            let snap = round.game.snapshot(0, now).unwrap();
            assert_eq!(snap.turn_ms, (free_secs * 1000) as u32);
            assert_eq!(snap.extra_left_ms, [(reserve_secs * 1000) as u32; 4]);
            let restored = Round::restore(&h, &[], now).unwrap();
            let restored_snap = restored.game.snapshot(0, now).unwrap();
            assert_eq!(restored_snap.turn_ms, snap.turn_ms);
            assert_eq!(restored_snap.extra_left_ms, snap.extra_left_ms);
        }
        for hands in [4u8, 8, 16] {
            let mut h = header();
            h.mode = MatchMode::Friend.into();
            h.competition = Some(Competition::with_hands([1, 2, 3, 4], false, hands).unwrap());
            h.validate().unwrap();
            let (round, _) = Round::open(&h, now).unwrap();
            assert_eq!(round.game.turn(), 1);
            let _ = Round::restore(&h, &[], now).unwrap();
        }
        for (free_secs, reserve_secs) in [(2, 60), (3_601, 60), (20, 86_401)] {
            let mut h = header();
            h.free_secs = free_secs;
            h.reserve_secs = reserve_secs;
            assert!(h.validate().is_err());
        }
    }

    #[test]
    fn validates_no_flower_and_custom_rule_headers() {
        let now = Instant::now();
        let mut h = header();
        h.mode = MatchMode::Friend.into();
        h.competition = Some(Competition::with_hands([1, 2, 3, 4], false, 4).unwrap());
        h.wall = Game::shuffled_wall_with_flowers(&mut StdRng::seed_from_u64(77), false)
            .into_iter()
            .map(Tile::wire)
            .collect();
        h.rules = Some(PersistedRules {
            min_fan: 4,
            is_hints_enabled: false,
            watch_policy: WatchPolicy::DelayedOnly.into(),
            seat_order: SeatOrderPolicy::Random.into(),
            seat_rotation: SeatRotationPolicy::Wmo.into(),
            chat_policy: ChatPolicy::MuteInPlay.into(),
            has_flowers: false,
            is_false_hu_allowed: false,
            is_bots_allowed: false,
            is_friends_only: true,
            password_hash: None,
        });
        h.validate().unwrap();
        let (round, _) = Round::open(&h, now).unwrap();
        assert_eq!(round.game.snapshot(0, now).unwrap().wall_left, 83);
        let _ = Round::restore(&h, &[], now).unwrap();

        // Mismatched wall length (144 when has_flowers=false) must be rejected.
        let mut bad_wall = h.clone();
        bad_wall.wall = Game::shuffled_wall(&mut StdRng::seed_from_u64(78))
            .into_iter()
            .map(Tile::wire)
            .collect();
        assert!(bad_wall.validate().is_err());

        // Ranked competition with non-standard rules must be rejected.
        let mut bad_ranked = h;
        bad_ranked.mode = MatchMode::Ranked.into();
        bad_ranked.competition = Some(Competition::ranked([1, 2, 3, 4], 4).unwrap());
        assert!(bad_ranked.validate().is_err());
    }
}
