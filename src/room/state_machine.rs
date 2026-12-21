//! 房间任务独占的单局状态。调用方注入牌墙和时间以复现对局。
use super::{
    priority::winning_claim,
    timer::{DecisionClock, millis},
};
use crate::{
    ffi::{self, HandContext, Meld, RuleError, Score},
    proto::*,
    tile::Tile,
};
use ActionType::*;
use prost::Message;
use rand::{Rng, seq::SliceRandom};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use thiserror::Error;
#[cfg(test)]
mod tests;

/// 非法动作、错误座位和原生引擎失败分别向调用者报告。
#[derive(Debug, Error)]
pub enum GameError {
    #[error("illegal or stale action")]
    BadAction,
    #[error("not your turn")]
    NotYourTurn,
    #[error(transparent)]
    Rules(#[from] RuleError),
}

#[derive(Clone, Default)]
struct Player {
    hand: Vec<Tile>,
    melds: Vec<Meld>,
    flowers: Vec<Tile>,
    discards: Vec<Tile>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    SelfAct = 1,
    Response = 2,
    RobKong = 3,
    Over = 4,
}

/// 面向某一座位的出站消息。在房间内按同样顺序记录回放。
#[derive(Clone)]
pub struct SeatFrame {
    pub seat: usize,
    pub envelope: Envelope,
    /// 本视角仅供存档的牌值，独立于实时消息。
    pub(super) replay_tile: Option<Tile>,
}

/// 标准带花牌墙总张数（136 张普通牌 + 8 张花牌）。
pub const WALL_TILES_WITH_FLOWERS: usize = 144;
/// 无花牌模式牌墙总张数（136 张普通牌）。
pub const WALL_TILES_NO_FLOWERS: usize = 136;

/// 影响单局牌理与判定行为的可配置规则子集。
///
/// ```
/// use gh_mahjong_server_rust::room::state_machine::GameRules;
///
/// let rules = GameRules::default();
/// assert_eq!(rules.min_fan, 8);
/// assert!(rules.has_flowers);
/// assert!(rules.is_false_hu_allowed);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GameRules {
    pub min_fan: u32,
    pub has_flowers: bool,
    pub is_false_hu_allowed: bool,
}

impl Default for GameRules {
    fn default() -> Self {
        Self {
            min_fan: super::settings::DEFAULT_MIN_FAN,
            has_flowers: true,
            is_false_hu_allowed: true,
        }
    }
}

/// 单盘状态机，座位按当前门风排列，零号为本盘庄家。
#[derive(Clone)]
pub struct Game {
    prevailing: u8,
    rules: GameRules,
    players: [Player; 4],
    wall: VecDeque<Tile>,
    phase: Phase,
    current: usize,
    turn: u32,
    offered: Option<Tile>,
    drawn: Option<Tile>,
    after_kong: bool,
    claims: [Option<C2sAction>; 4],
    clock: DecisionClock,
    pub settlement: Option<S2cSettle>,
}

fn bytes(tiles: &[Tile]) -> Vec<u8> {
    tiles.iter().map(|t| t.wire()).collect()
}
fn frame(seat: usize, cmd: Cmd, body: &impl Message) -> SeatFrame {
    SeatFrame {
        seat,
        envelope: Envelope::with_body(0, cmd, Code::Ok, body),
        replay_tile: None,
    }
}
fn remove(hand: &mut Vec<Tile>, tile: Tile) -> Result<(), GameError> {
    let i = hand
        .iter()
        .position(|t| *t == tile)
        .ok_or(GameError::BadAction)?;
    hand.remove(i);
    Ok(())
}

impl Game {
    /// 洗 136 张常规牌，并按 `has_flowers` 决定是否加入 8 张花牌。
    ///
    /// ```
    /// use gh_mahjong_server_rust::room::state_machine::{Game, WALL_TILES_NO_FLOWERS, WALL_TILES_WITH_FLOWERS};
    ///
    /// let mut rng = rand::rng();
    /// assert_eq!(Game::shuffled_wall_with_flowers(&mut rng, true).len(), WALL_TILES_WITH_FLOWERS);
    /// let no_flowers = Game::shuffled_wall_with_flowers(&mut rng, false);
    /// assert_eq!(no_flowers.len(), WALL_TILES_NO_FLOWERS);
    /// assert!(no_flowers.iter().all(|t| !t.is_flower()));
    /// ```
    pub fn shuffled_wall_with_flowers(rng: &mut impl Rng, has_flowers: bool) -> Vec<Tile> {
        let cap = if has_flowers {
            WALL_TILES_WITH_FLOWERS
        } else {
            WALL_TILES_NO_FLOWERS
        };
        let max_id = if has_flowers { 42 } else { 34 };
        let mut wall = Vec::with_capacity(cap);
        for tile in (1..=max_id).filter_map(|id| Tile::from_id(id).ok()) {
            wall.extend(std::iter::repeat_n(
                tile,
                if tile.is_flower() { 1 } else { 4 },
            ));
        }
        wall.shuffle(rng);
        wall
    }

    /// 洗 136 张常规牌和 8 张花牌。测试可传入固定种子的随机源。
    pub fn shuffled_wall(rng: &mut impl Rng) -> Vec<Tile> {
        Self::shuffled_wall_with_flowers(rng, true)
    }

    /// 从完整牌墙发牌，牌头正常摸牌、牌尾补花或补杠。
    pub fn deal(
        wall: Vec<Tile>,
        now: Instant,
        free: Duration,
        reserve: Duration,
    ) -> Result<(Self, Vec<SeatFrame>), GameError> {
        Self::deal_with_rules(wall, now, free, reserve, 1, GameRules::default())
    }

    /// 各盘按当前门风排序，东家固定为 0，圈风独立参与算番。
    #[cfg(test)]
    pub(super) fn deal_round(
        wall: Vec<Tile>,
        now: Instant,
        free: Duration,
        reserve: Duration,
        hand: u8,
    ) -> Result<(Self, Vec<SeatFrame>), GameError> {
        Self::deal_with_rules(wall, now, free, reserve, hand, GameRules::default())
    }

    /// 使用指定单局规则发牌（支持自定义起和番、无花牌 136 张牌墙与禁止错和）。
    ///
    /// ```
    /// use gh_mahjong_server_rust::room::state_machine::{Game, GameRules};
    /// use std::time::{Duration, Instant};
    ///
    /// let rules = GameRules {
    ///     min_fan: 4,
    ///     has_flowers: false,
    ///     is_false_hu_allowed: false,
    /// };
    /// let wall = Game::shuffled_wall_with_flowers(&mut rand::rng(), false);
    /// let (game, _frames) = Game::deal_with_rules(
    ///     wall,
    ///     Instant::now(),
    ///     Duration::from_secs(20),
    ///     Duration::from_secs(60),
    ///     1,
    ///     rules,
    /// )
    /// .unwrap();
    /// assert_eq!(game.turn(), 1);
    /// ```
    pub fn deal_with_rules(
        wall: Vec<Tile>,
        now: Instant,
        free: Duration,
        reserve: Duration,
        hand: u8,
        rules: GameRules,
    ) -> Result<(Self, Vec<SeatFrame>), GameError> {
        if !(1..=super::competition::HANDS).contains(&hand)
            || rules.min_fan > super::settings::MAX_MIN_FAN
        {
            return Err(GameError::BadAction);
        }
        let prevailing = (hand - 1) / 4;
        if now
            .checked_add(free)
            .and_then(|t| t.checked_add(reserve))
            .is_none()
        {
            return Err(GameError::BadAction);
        }
        let expected_len = if rules.has_flowers {
            WALL_TILES_WITH_FLOWERS
        } else {
            WALL_TILES_NO_FLOWERS
        };
        let mut copies = [0u8; 42];
        if wall.len() != expected_len {
            return Err(GameError::BadAction);
        }
        for tile in &wall {
            if !rules.has_flowers && tile.is_flower() {
                return Err(GameError::BadAction);
            }
            let n = &mut copies[usize::from(tile.id() - 1)];
            *n += 1;
            if *n > if tile.is_flower() { 1 } else { 4 } {
                return Err(GameError::BadAction);
            }
        }
        let mut game = Self {
            prevailing,
            rules,
            players: Default::default(),
            wall: wall.into(),
            phase: Phase::SelfAct,
            current: 0,
            // 各盘使用不同编号段，上一盘的延迟请求不能在下一盘生效。
            turn: (u32::from(hand - 1) << 16) + 1,
            offered: None,
            drawn: None,
            after_kong: false,
            claims: [None; 4],
            clock: DecisionClock::new(now, free, reserve),
            settlement: None,
        };
        for _ in 0..13 {
            for player in &mut game.players {
                player
                    .hand
                    .push(game.wall.pop_front().ok_or(GameError::BadAction)?);
            }
        }
        let banker_draw = game.wall.pop_front().ok_or(GameError::BadAction)?;
        game.players[0].hand.push(banker_draw);
        game.drawn = Some(banker_draw);
        let mut flowers = Vec::new();
        for seat in 0..4 {
            let p = &mut game.players[seat];
            while let Some(index) = p.hand.iter().position(|t| t.is_flower()) {
                let flower = p.hand.remove(index);
                let replacement = game.wall.pop_back().ok_or(GameError::BadAction)?;
                p.flowers.push(flower);
                p.hand.push(replacement);
                if seat == 0 && game.drawn == Some(flower) {
                    game.drawn = Some(replacement);
                }
                flowers.push((seat, flower, game.wall.len()));
            }
            p.hand.sort_unstable();
        }
        let mut frames: Vec<_> = (0..4)
            .map(|seat| {
                let mut deal = frame(
                    seat,
                    Cmd::S2cDeal,
                    &S2cDeal {
                        seat: seat as u32,
                        hand: bytes(&game.players[seat].hand),
                        banker: 0,
                        wind: 0x41 + u32::from(prevailing),
                        turn_id: game.turn,
                        wait_ms: game.wait_ms(seat, now),
                        extra_left_ms: game.clock.reserve_ms(),
                        turn_ms: game.clock.free_ms(),
                        competition: None,
                    },
                );
                if seat == 0 {
                    deal.replay_tile = game.drawn;
                }
                deal
            })
            .collect();
        for (seat, flower, left) in flowers {
            game.event(&mut frames, ActBuhua, seat, Some(flower), &[], left, now);
        }
        Ok((game, frames))
    }

    /// 返回旧客户端认识的牌局阶段编号。
    pub fn phase(&self) -> u32 {
        self.phase as u32
    }
    /// 返回下一条玩家动作需携带的回合号。
    pub fn turn(&self) -> u32 {
        self.turn
    }

    fn waiting(&self, seat: usize) -> bool {
        match self.phase {
            Phase::SelfAct => self.current == seat,
            Phase::Response | Phase::RobKong => self.current != seat && self.claims[seat].is_none(),
            Phase::Over => false,
        }
    }
    pub(super) fn awaiting(&self, seat: usize) -> bool {
        self.waiting(seat)
    }
    pub(super) fn waiting_count(&self) -> usize {
        (0..4).filter(|&s| self.waiting(s)).count()
    }
    pub(super) fn responding(&self) -> bool {
        matches!(self.phase, Phase::Response | Phase::RobKong)
    }
    /// 仅判断当前响应窗口中该座位是否存在除“过”以外的合法动作。
    pub(super) fn has_playable_claim(&self, seat: usize) -> Result<bool, GameError> {
        if !self.responding() || !self.waiting(seat) {
            return Ok(false);
        }
        let p = &self.players[seat];
        if self.phase == Phase::Response && !self.wall.is_empty() {
            let options = ffi::meld_options(
                &p.hand,
                &p.melds,
                self.offered,
                seat == (self.current + 1) % 4,
            )?;
            if !options.is_empty() {
                return Ok(true);
            }
        }
        Ok(self.count_fan(seat)?.can_win_with_min_fan(self.rules.min_fan))
    }
    /// 收集当前窗口中所有仅能选择“过”的待响应座位。
    pub(super) fn unplayable_responders(&self) -> Result<Vec<usize>, GameError> {
        if !self.responding() {
            return Ok(Vec::new());
        }
        let mut seats = Vec::new();
        for seat in 0..4 {
            if self.waiting(seat) && !self.has_playable_claim(seat)? {
                seats.push(seat);
            }
        }
        Ok(seats)
    }
    /// 取所有等待座位的最早托管时刻。
    pub fn deadline(&self) -> Option<Instant> {
        (0..4)
            .filter(|&s| self.waiting(s))
            .map(|s| self.clock.deadline(s))
            .min()
    }
    pub(super) fn next_wakeup(&self, hosted: [bool; 4], now: Instant) -> Option<Instant> {
        (0..4)
            .filter(|&s| self.waiting(s))
            .map(|s| {
                if hosted[s] {
                    now
                } else {
                    self.clock.deadline(s)
                }
            })
            .min()
    }
    fn wait_ms(&self, seat: usize, now: Instant) -> u32 {
        let end = if self.waiting(seat) {
            Some(self.clock.deadline(seat))
        } else {
            self.deadline()
        };
        end.map_or(0, |end| millis(end.saturating_duration_since(now)))
    }
    #[allow(clippy::too_many_arguments)]
    fn event(
        &self,
        out: &mut Vec<SeatFrame>,
        kind: ActionType,
        actor: usize,
        tile: Option<Tile>,
        tiles: &[Tile],
        left: usize,
        now: Instant,
    ) {
        for seat in 0..4 {
            let hidden = kind == ActGangAn || (kind == ActDraw && seat != actor);
            let mut event = frame(
                seat,
                Cmd::S2cGameEvent,
                &S2cGameEvent {
                    turn_id: self.turn,
                    r#type: kind.into(),
                    seat: actor as u32,
                    tile: if hidden {
                        0
                    } else {
                        tile.map_or(0, |t| t.wire().into())
                    },
                    tiles: if hidden { Vec::new() } else { bytes(tiles) },
                    wall_left: left as u32,
                    mask: 0,
                    wait_ms: self.wait_ms(seat, now),
                    extra_left_ms: self.clock.reserve_ms(),
                    turn_ms: self.clock.free_ms(),
                },
            );
            if kind == ActGangAn && seat == actor {
                event.replay_tile = tile;
            }
            out.push(event);
        }
    }

    fn count_fan(&self, seat: usize) -> Result<Score, GameError> {
        let self_draw = self.phase == Phase::SelfAct;
        let Some(win) = (if self_draw { self.drawn } else { self.offered }) else {
            return Ok(Score::default());
        };
        let p = &self.players[seat];
        let mut standing = p.hand.clone();
        // 点炮的和牌仍在弃牌者处；只有自摸才从自己已持有的手牌中取出最后一张。
        if self_draw {
            remove(&mut standing, win)?;
        }
        let visible: usize = self
            .players
            .iter()
            .map(|p| {
                p.discards.iter().filter(|&&t| t == win).count()
                    + p.melds
                        .iter()
                        .filter(|m| m.kind != ActGangAn)
                        .filter_map(|m| m.tiles().ok())
                        .flatten()
                        .filter(|&t| t == win)
                        .count()
            })
            .sum();
        let fourth_tile = !standing.contains(&win)
            && visible.saturating_sub(usize::from(self.phase == Phase::Response)) >= 3;
        Ok(HandContext {
            standing: &standing,
            melds: &p.melds,
            flowers: &p.flowers,
            seat: seat as u8,
            prevailing: self.prevailing,
            self_draw,
            fourth_tile,
            last_wall_tile: self.wall.is_empty(),
            kong: self.after_kong || self.phase == Phase::RobKong,
        }
        .score(win)?)
    }

    fn action(&self, kind: ActionType, tile: Option<Tile>, mid: Option<Tile>) -> C2sAction {
        C2sAction {
            turn_id: self.turn,
            r#type: kind.into(),
            tile: tile.map_or(0, |x| x.wire().into()),
            chi_mid: mid.map_or(0, |x| x.wire().into()),
        }
    }
    /// 只为当前等待该座位的窗口生成动作。错和由显式报和路径处理。
    pub fn legal_actions(&self, seat: usize) -> Result<Vec<C2sAction>, GameError> {
        self.candidates(seat, true)
    }
    fn candidates(&self, seat: usize, include_hu: bool) -> Result<Vec<C2sAction>, GameError> {
        if seat >= 4 {
            return Err(GameError::BadAction);
        }
        if !self.waiting(seat) {
            return Ok(Vec::new());
        }
        let p = &self.players[seat];
        let mut actions = Vec::new();
        if self.phase != Phase::SelfAct {
            actions.push(self.action(ActPass, None, None));
        }
        if self.phase == Phase::SelfAct || (self.phase == Phase::Response && !self.wall.is_empty())
        {
            let options = ffi::meld_options(
                &p.hand,
                &p.melds,
                self.offered,
                seat == (self.current + 1) % 4,
            )?;
            for (kind, tile) in options {
                if matches!(kind, ActGangAn | ActGangJia)
                    && (self.drawn.is_none() || self.wall.is_empty())
                {
                    continue;
                }
                actions.push(if kind == ActChi {
                    self.action(kind, self.offered, Some(tile))
                } else {
                    self.action(kind, Some(tile), None)
                });
            }
        }
        if include_hu && self.count_fan(seat)?.can_win_with_min_fan(self.rules.min_fan) {
            actions.push(self.action(ActHu, None, None));
        }
        Ok(actions)
    }

    fn seat_views(&self, owner: Option<usize>) -> Result<Vec<GameSeatView>, GameError> {
        let mut seats = Vec::with_capacity(4);
        for (index, p) in self.players.iter().enumerate() {
            let mut melds = Vec::new();
            for meld in &p.melds {
                melds.push(MeldView {
                    r#type: meld.kind.into(),
                    offer: meld.offer.into(),
                    tiles: if owner != Some(index) && meld.kind == ActGangAn {
                        Vec::new()
                    } else {
                        bytes(&meld.tiles()?)
                    },
                });
            }
            seats.push(GameSeatView {
                hand_count: p.hand.len() as u32,
                flowers: bytes(&p.flowers),
                discards: bytes(&p.discards),
                melds,
            });
        }
        Ok(seats)
    }

    /// 对观众不指定任何手牌所有人，四家暗杠均隐藏。
    pub(super) fn public_board(&self) -> Result<PublicBoard, GameError> {
        Ok(PublicBoard {
            seats: self.seat_views(None)?,
            turn_id: self.turn,
            current: self.current as u32,
            offered_tile: self.offered.map_or(0, |t| t.wire().into()),
            wall_left: self.wall.len() as u32,
            phase: self.phase(),
            banker: 0,
            wind: 0x41 + u32::from(self.prevailing),
            seat_winds: vec![0x41, 0x42, 0x43, 0x44],
        })
    }

    /// 构造本人视角的重连信息，其它三家只有牌数、公开副露及牌河。
    pub fn snapshot(&self, seat: usize, now: Instant) -> Result<S2cGameSnapshot, GameError> {
        let player = self.players.get(seat).ok_or(GameError::BadAction)?;
        let seats = self.seat_views(Some(seat))?;
        Ok(S2cGameSnapshot {
            seat: seat as u32,
            hand: bytes(&player.hand),
            seats,
            phase: self.phase(),
            turn_id: self.turn,
            current: self.current as u32,
            offered_tile: self.offered.map_or(0, |t| t.wire().into()),
            wall_left: self.wall.len() as u32,
            awaiting_action: self.waiting(seat),
            wait_ms: self.wait_ms(seat, now),
            extra_left_ms: self.clock.reserve_ms(),
            turn_ms: self.clock.free_ms(),
            legal_actions: self.legal_actions(seat)?,
            banker: 0,
            wind: 0x41 + u32::from(self.prevailing),
            room_id: String::new(),
            drawn_tile: if self.phase == Phase::SelfAct && seat == self.current {
                self.drawn.map_or(0, |t| t.wire().into())
            } else {
                0
            },
            kong_draw: self.phase == Phase::SelfAct && seat == self.current && self.after_kong,
            ..Default::default()
        })
    }

    /// 验证并应用一个动作；引擎错误或非法输入不留下部分更新。
    pub fn apply(
        &mut self,
        seat: usize,
        act: C2sAction,
        now: Instant,
    ) -> Result<Vec<SeatFrame>, GameError> {
        let (kind, early_return) = self.validate_action(seat, act)?;
        if early_return {
            self.clock.consume(seat, now);
            self.claims[seat] = Some(act);
            return Ok(Vec::new());
        }
        let mut next = self.clone();
        let events = next.commit_action(seat, kind, act, now)?;
        *self = next;
        Ok(events)
    }

    /// 在调用方已持有的草稿副本上原地应用动作，避免双倍克隆状态机。
    pub(super) fn apply_mut(
        &mut self,
        seat: usize,
        act: C2sAction,
        now: Instant,
    ) -> Result<Vec<SeatFrame>, GameError> {
        let (kind, early_return) = self.validate_action(seat, act)?;
        if early_return {
            self.clock.consume(seat, now);
            self.claims[seat] = Some(act);
            return Ok(Vec::new());
        }
        self.commit_action(seat, kind, act, now)
    }

    fn validate_action(
        &self,
        seat: usize,
        act: C2sAction,
    ) -> Result<(ActionType, bool), GameError> {
        if seat >= 4 || act.turn_id != self.turn || self.phase == Phase::Over {
            return Err(GameError::BadAction);
        }
        if (self.phase == Phase::SelfAct && self.current != seat)
            || (self.phase != Phase::SelfAct && self.current == seat)
        {
            return Err(GameError::NotYourTurn);
        }
        if !self.waiting(seat) {
            return Err(GameError::BadAction);
        }
        let kind = ActionType::try_from(act.r#type).map_err(|_| GameError::BadAction)?;
        if kind != ActHu && kind != ActPass {
            let matches = self.candidates(seat, false)?.into_iter().any(|a| {
                a.r#type == act.r#type
                    && match kind {
                        ActChi => a.chi_mid == act.chi_mid,
                        ActDiscard | ActGangAn | ActGangJia => a.tile == act.tile,
                        _ => true,
                    }
            });
            if !matches {
                return Err(GameError::BadAction);
            }
        }
        if kind == ActPass && self.phase == Phase::SelfAct {
            return Err(GameError::BadAction);
        }
        if kind == ActHu
            && !self.rules.is_false_hu_allowed
            && !self.count_fan(seat)?.can_win_with_min_fan(self.rules.min_fan)
        {
            return Err(GameError::BadAction);
        }
        // 尚有其他玩家未响应时只登记本次响应，牌墙与四家手牌无需复制。
        let early_return = self.phase != Phase::SelfAct
            && (0..4).any(|other| other != seat && self.waiting(other));
        Ok((kind, early_return))
    }

    fn commit_action(
        &mut self,
        seat: usize,
        kind: ActionType,
        act: C2sAction,
        now: Instant,
    ) -> Result<Vec<SeatFrame>, GameError> {
        self.clock.consume(seat, now);
        let mut events = Vec::new();
        if self.phase == Phase::SelfAct {
            self.apply_self(seat, kind, act.tile, now, &mut events)?;
        } else {
            self.claims[seat] = Some(act);
            if !(0..4).any(|s| self.waiting(s)) {
                self.resolve(now, &mut events)?;
            }
        }
        Ok(events)
    }

    fn window(&mut self, phase: Phase, seat: usize, offered: Option<Tile>, now: Instant) {
        self.phase = phase;
        self.current = seat;
        self.offered = offered;
        self.claims = [None; 4];
        self.turn += 1;
        self.clock.restart(now);
    }
    fn apply_self(
        &mut self,
        seat: usize,
        kind: ActionType,
        raw: u32,
        now: Instant,
        out: &mut Vec<SeatFrame>,
    ) -> Result<(), GameError> {
        if kind == ActHu {
            return self.finish_hu(seat, out);
        }
        let tile = Tile::try_from(raw).map_err(|_| GameError::BadAction)?;
        let p = &mut self.players[seat];
        match kind {
            ActDiscard => {
                remove(&mut p.hand, tile)?;
                p.discards.push(tile);
                self.after_kong = false;
                self.drawn = None;
                self.window(Phase::Response, seat, Some(tile), now);
                self.event(out, kind, seat, Some(tile), &[], self.wall.len(), now);
            }
            ActGangAn => {
                for _ in 0..4 {
                    remove(&mut p.hand, tile)?;
                }
                p.melds.push(Meld {
                    kind,
                    tile,
                    offer: 0,
                });
                self.window(Phase::SelfAct, seat, None, now);
                self.event(out, kind, seat, Some(tile), &[], self.wall.len(), now);
                self.draw(seat, true, now, out);
            }
            ActGangJia => {
                remove(&mut p.hand, tile)?;
                self.drawn = None;
                self.after_kong = false;
                self.window(Phase::RobKong, seat, Some(tile), now);
                self.event(out, kind, seat, Some(tile), &[], self.wall.len(), now);
            }
            _ => return Err(GameError::BadAction),
        }
        Ok(())
    }

    fn resolve(&mut self, now: Instant, out: &mut Vec<SeatFrame>) -> Result<(), GameError> {
        let source = self.current;
        let tile = self.offered.ok_or(GameError::BadAction)?;
        if let Some((seat, claim)) = winning_claim(source, &self.claims) {
            let kind = ActionType::try_from(claim.r#type).map_err(|_| GameError::BadAction)?;
            if kind == ActHu {
                return self.finish_hu(seat, out);
            }
            let (mid, offer) = if kind == ActChi {
                let mid = Tile::try_from(claim.chi_mid).map_err(|_| GameError::BadAction)?;
                (
                    mid,
                    (i16::from(tile.wire()) - i16::from(mid.wire()) + 2) as u8,
                )
            } else {
                (tile, ((seat + 4 - source) % 4) as u8)
            };
            let meld = Meld {
                kind,
                tile: mid,
                offer,
            };
            let mut used = meld.tiles()?;
            remove(&mut used, tile)?;
            for &t in &used {
                remove(&mut self.players[seat].hand, t)?;
            }
            self.players[seat].melds.push(meld);
            self.players[source].discards.pop();
            self.drawn = None;
            self.after_kong = false;
            self.window(Phase::SelfAct, seat, None, now);
            self.event(out, kind, seat, Some(tile), &used, self.wall.len(), now);
            if kind == ActGangMing {
                self.draw(seat, true, now, out);
            }
        } else if self.phase == Phase::RobKong {
            let meld = self.players[source]
                .melds
                .iter_mut()
                .find(|m| m.kind == ActPeng && m.tile == tile)
                .ok_or(GameError::BadAction)?;
            meld.kind = ActGangJia;
            meld.offer += 4;
            self.window(Phase::SelfAct, source, None, now);
            self.draw(source, true, now, out);
        } else {
            let next = (source + 1) % 4;
            self.window(Phase::SelfAct, next, None, now);
            self.draw(next, false, now, out);
        }
        Ok(())
    }
    fn draw(&mut self, seat: usize, kong: bool, now: Instant, out: &mut Vec<SeatFrame>) {
        self.after_kong = kong;
        let mut tail = kong;
        loop {
            let tile = if tail {
                self.wall.pop_back()
            } else {
                self.wall.pop_front()
            };
            let Some(tile) = tile else {
                self.finish(
                    S2cSettle {
                        scores: vec![0; 4],
                        ..Default::default()
                    },
                    out,
                );
                return;
            };
            if tile.is_flower() {
                if self.wall.is_empty() {
                    self.finish(
                        S2cSettle {
                            scores: vec![0; 4],
                            ..Default::default()
                        },
                        out,
                    );
                    return;
                }
                self.players[seat].flowers.push(tile);
                self.event(out, ActBuhua, seat, Some(tile), &[], self.wall.len(), now);
                tail = true;
                self.after_kong = false;
            } else {
                self.players[seat].hand.push(tile);
                self.players[seat].hand.sort_unstable();
                self.drawn = Some(tile);
                self.event(out, ActDraw, seat, Some(tile), &[], self.wall.len(), now);
                return;
            }
        }
    }
    fn finish_hu(&mut self, seat: usize, out: &mut Vec<SeatFrame>) -> Result<(), GameError> {
        let score = self.count_fan(seat)?;
        let (winner, kind, discarder, scores) = if !score.can_win_with_min_fan(self.rules.min_fan) {
            let mut scores = vec![10; 4];
            scores[seat] = -30;
            (0, 4, self.current, scores)
        } else {
            let self_draw = self.phase == Phase::SelfAct;
            let mut scores = vec![-8; 4];
            for (i, pay) in scores.iter_mut().enumerate() {
                if i != seat && (self_draw || i == self.current) {
                    *pay -= score.total;
                }
            }
            scores[seat] = 0;
            scores[seat] = -scores.iter().sum::<i32>();
            (
                seat,
                if self_draw {
                    1
                } else if self.phase == Phase::RobKong {
                    3
                } else {
                    2
                },
                if self_draw { 0 } else { self.current },
                scores,
            )
        };
        self.finish(
            S2cSettle {
                winner: winner as u32,
                hu_kind: kind,
                fan: score.total,
                fans: score.fans,
                scores,
                discarder: discarder as u32,
                hands: Vec::new(),
                match_id: String::new(),
                competition: None,
                mode: MatchMode::Unknown.into(),
            },
            out,
        );
        Ok(())
    }
    fn finish(&mut self, mut result: S2cSettle, out: &mut Vec<SeatFrame>) {
        for p in &self.players {
            result.hands.extend(bytes(&p.hand));
            result.hands.push(0xff);
        }
        self.phase = Phase::Over;
        self.turn += 1;
        for seat in 0..4 {
            out.push(frame(seat, Cmd::S2cSettle, &result));
        }
        self.settlement = Some(result);
    }
    /// 超时、断线代打也生成普通玩家动作，使恢复日志不依赖重启时的在线状态。
    pub(super) fn automatic_action(
        &self,
        hosted: [bool; 4],
        now: Instant,
    ) -> Result<Option<(usize, C2sAction)>, GameError> {
        for (seat, host) in hosted.into_iter().enumerate() {
            if !self.waiting(seat) || (!host && now < self.clock.deadline(seat)) {
                continue;
            }
            let action = if self.phase == Phase::SelfAct {
                let tile = self
                    .drawn
                    .or_else(|| self.players[seat].hand.last().copied())
                    .ok_or(GameError::BadAction)?;
                self.action(ActDiscard, Some(tile), None)
            } else {
                self.action(ActPass, None, None)
            };
            return Ok(Some((seat, action)));
        }
        Ok(None)
    }

    /// 每次处理当前窗口的到期或托管座位；不会把前一窗口的超时带到新窗口。
    pub fn tick(&mut self, hosted: [bool; 4], now: Instant) -> Result<Vec<SeatFrame>, GameError> {
        let turn = self.turn;
        let mut out = Vec::new();
        while self.turn == turn
            && let Some((seat, a)) = self.automatic_action(hosted, now)?
        {
            out.extend(self.apply(seat, a, now)?);
        }
        Ok(out)
    }
}
