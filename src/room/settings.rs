//! 好友房局内设置解析、校验、持久化快照与协议转换。
//!
//! ```
//! use gh_mahjong_server_rust::{
//!     proto::{
//!         C2sRoomCreate, ClockPreset, FalseHuPolicy, FlowerPolicy, HintsPolicy, RoomGameMode,
//!         RoomSettings,
//!     },
//!     room::settings::RoomConfig,
//! };
//!
//! let req = C2sRoomCreate {
//!     settings: Some(RoomSettings {
//!         clock_preset: ClockPreset::Fast.into(),
//!         game_mode: RoomGameMode::East.into(),
//!         min_fan: Some(4),
//!         hints_policy: HintsPolicy::Disabled.into(),
//!         flower_policy: FlowerPolicy::NoFlowers.into(),
//!         false_hu_policy: FalseHuPolicy::Forbid.into(),
//!         ..Default::default()
//!     }),
//!     password: "secret".into(),
//!     ..Default::default()
//! };
//! let cfg = RoomConfig::from_create(&req).unwrap();
//! assert_eq!((cfg.turn_sec, cfg.extra_sec), (5, 60));
//! assert_eq!(cfg.total_hands(), 4);
//! assert_eq!(cfg.min_fan, 4);
//! assert!(!cfg.is_hints_enabled());
//! assert!(!cfg.has_flowers());
//! assert!(!cfg.is_false_hu_allowed());
//! assert!(cfg.verify_password("secret"));
//! assert!(!cfg.verify_password("wrong"));
//! ```
use super::{
    competition::Competition,
    state_machine::{GameError, GameRules},
};
use crate::proto::{
    C2sRoomCreate, ChatPolicy, ClockPreset, Code, FalseHuPolicy, FlowerPolicy, HintsPolicy,
    RoomGameMode, RoomSettings, SeatOrderPolicy, SeatRotationPolicy, WatchPolicy,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;

/// 默认单次免费决策秒数（20+60）。
pub const DEFAULT_TURN_SECS: u32 = 20;
/// 默认每人整局储备秒数（20+60）。
pub const DEFAULT_EXTRA_SECS: u32 = 60;
/// 自定义与显式单次免费决策秒数下限。
pub const MIN_TURN_SECS: u32 = 5;
/// 单次免费决策秒数上限（1 小时）。
pub const MAX_TURN_SECS: u32 = 3_600;
/// 局内储备秒数上限（24 小时）。
pub const MAX_EXTRA_SECS: u32 = 86_400;
/// 标准国标起和番门槛。
pub const DEFAULT_MIN_FAN: u32 = 8;
/// 自定义起和番门槛上限。
pub const MAX_MIN_FAN: u32 = 88;
/// 房间密码最大字节长度。
pub const MAX_ROOM_PASSWORD_LEN: usize = 32;
/// 仅用于恢复早期 v0.3.x 活动房间存档的下限。
pub(crate) const LEGACY_MIN_TURN_SECS: u64 = 3;

/// 写入活动房间日志的扩展规则快照。标准默认配置会省略此字段以兼容旧存档。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PersistedRules {
    pub min_fan: u32,
    pub is_hints_enabled: bool,
    pub watch_policy: i32,
    pub seat_order: i32,
    pub seat_rotation: i32,
    pub chat_policy: i32,
    pub has_flowers: bool,
    pub is_false_hu_allowed: bool,
    pub is_bots_allowed: bool,
    pub is_friends_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_hash: Option<[u8; 32]>,
}

impl PersistedRules {
    pub fn validate(&self) -> Result<(), GameError> {
        if self.min_fan > MAX_MIN_FAN {
            return Err(GameError::BadAction);
        }
        let watch = WatchPolicy::try_from(self.watch_policy).map_err(|_| GameError::BadAction)?;
        let order = SeatOrderPolicy::try_from(self.seat_order).map_err(|_| GameError::BadAction)?;
        let rotation =
            SeatRotationPolicy::try_from(self.seat_rotation).map_err(|_| GameError::BadAction)?;
        let chat = ChatPolicy::try_from(self.chat_policy).map_err(|_| GameError::BadAction)?;
        if matches!(watch, WatchPolicy::Unspecified)
            || matches!(order, SeatOrderPolicy::Unspecified)
            || matches!(rotation, SeatRotationPolicy::Unspecified)
            || matches!(chat, ChatPolicy::Unspecified)
        {
            return Err(GameError::BadAction);
        }
        Ok(())
    }

    pub fn game_rules(&self) -> GameRules {
        GameRules {
            min_fan: self.min_fan,
            has_flowers: self.has_flowers,
            is_false_hu_allowed: self.is_false_hu_allowed,
        }
    }
}

/// 经服务端校验后的房间局内配置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoomConfig {
    pub clock_preset: ClockPreset,
    pub turn_sec: u32,
    pub extra_sec: u32,
    pub game_mode: RoomGameMode,
    /// 仅当旧客户端未传 `settings` 且设置 `sixteen = true` 时为真，
    /// 以保留 `CompetitionView.total_hands == 0` 的旧协议编码。
    pub is_legacy_sixteen: bool,
    pub min_fan: u32,
    pub hints_policy: HintsPolicy,
    pub watch_policy: WatchPolicy,
    pub seat_order: SeatOrderPolicy,
    pub seat_rotation: SeatRotationPolicy,
    pub chat_policy: ChatPolicy,
    pub flower_policy: FlowerPolicy,
    pub false_hu_policy: FalseHuPolicy,
    pub is_bots_allowed: bool,
    pub is_friends_only: bool,
    pub(crate) password_hash: Option<[u8; 32]>,
}

fn hash_password(password: &str) -> [u8; 32] {
    Sha256::digest(password.as_bytes()).into()
}

fn parse_optional_password(password: &str) -> Result<Option<[u8; 32]>, Code> {
    if password.is_empty() {
        return Ok(None);
    }
    if password.trim().is_empty() || password.len() > MAX_ROOM_PASSWORD_LEN {
        return Err(Code::BadAction);
    }
    Ok(Some(hash_password(password)))
}

fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

impl RoomConfig {
    /// 返回预设等待时间对应的 `(turn_sec, extra_sec)`。
    pub fn preset_clock(preset: ClockPreset) -> Option<(u32, u32)> {
        match preset {
            ClockPreset::Standard => Some((20, 60)),
            ClockPreset::NoReserve => Some((20, 0)),
            ClockPreset::Fast => Some((5, 60)),
            ClockPreset::Long => Some((200, 200)),
            ClockPreset::Unspecified | ClockPreset::Custom => None,
        }
    }

    /// 根据 `(turn_sec, extra_sec)` 反推匹配的预设档位；均不匹配时归为自定义。
    pub fn classify_clock_preset(turn_sec: u32, extra_sec: u32) -> ClockPreset {
        match (turn_sec, extra_sec) {
            (20, 60) => ClockPreset::Standard,
            (20, 0) => ClockPreset::NoReserve,
            (5, 60) => ClockPreset::Fast,
            (200, 200) => ClockPreset::Long,
            _ => ClockPreset::Custom,
        }
    }

    /// 根据总盘数返回对应的游戏模式。
    pub fn mode_for_hands(hands: u8) -> Option<RoomGameMode> {
        match hands {
            1 => Some(RoomGameMode::Single),
            4 => Some(RoomGameMode::East),
            8 => Some(RoomGameMode::South),
            16 => Some(RoomGameMode::Full),
            _ => None,
        }
    }

    /// 默认单局配置（20+60，单局，标准国标规则）。
    pub fn default_single() -> Self {
        Self {
            clock_preset: ClockPreset::Standard,
            turn_sec: DEFAULT_TURN_SECS,
            extra_sec: DEFAULT_EXTRA_SECS,
            game_mode: RoomGameMode::Single,
            is_legacy_sixteen: false,
            min_fan: DEFAULT_MIN_FAN,
            hints_policy: HintsPolicy::Enabled,
            watch_policy: WatchPolicy::AllowLive,
            seat_order: SeatOrderPolicy::Manual,
            seat_rotation: SeatRotationPolicy::Wmo,
            chat_policy: ChatPolicy::Allow,
            flower_policy: FlowerPolicy::WithFlowers,
            false_hu_policy: FalseHuPolicy::Penalty,
            is_bots_allowed: true,
            is_friends_only: false,
            password_hash: None,
        }
    }

    /// 休闲/旧匹配队列使用的房间配置。
    pub fn for_matchmaking(sixteen: bool) -> Self {
        let mut cfg = Self::default_single();
        cfg.game_mode = if sixteen {
            RoomGameMode::Full
        } else {
            RoomGameMode::Single
        };
        cfg.is_legacy_sixteen = sixteen;
        if sixteen {
            cfg.hints_policy = HintsPolicy::Disabled;
            cfg.watch_policy = WatchPolicy::DelayedOnly;
            cfg.chat_policy = ChatPolicy::MuteInPlay;
            cfg.is_bots_allowed = false;
        }
        cfg
    }

    /// 排位赛使用的房间配置，仅接受 4、8、16 盘。
    pub fn for_ranked(hands: u8) -> Result<Self, Code> {
        let game_mode = match hands {
            4 => RoomGameMode::East,
            8 => RoomGameMode::South,
            16 => RoomGameMode::Full,
            _ => return Err(Code::BadAction),
        };
        Ok(Self {
            game_mode,
            hints_policy: HintsPolicy::Disabled,
            watch_policy: WatchPolicy::DelayedOnly,
            chat_policy: ChatPolicy::MuteInPlay,
            is_bots_allowed: false,
            ..Self::default_single()
        })
    }

    /// 从建房请求解析并校验房间局内设置，兼容未携带 `settings` 的旧客户端。
    ///
    /// ```
    /// use gh_mahjong_server_rust::{
    ///     proto::{C2sRoomCreate, ClockPreset, Code, RoomSettings},
    ///     room::settings::RoomConfig,
    /// };
    ///
    /// let bad = C2sRoomCreate {
    ///     settings: Some(RoomSettings {
    ///         clock_preset: ClockPreset::Custom.into(),
    ///         turn_sec: 4,
    ///         extra_sec: 0,
    ///         ..Default::default()
    ///     }),
    ///     ..Default::default()
    /// };
    /// assert_eq!(RoomConfig::from_create(&bad), Err(Code::BadAction));
    /// ```
    pub fn from_create(req: &C2sRoomCreate) -> Result<Self, Code> {
        let password_hash = parse_optional_password(&req.password)?;
        if let Some(s) = &req.settings {
            let raw_preset = ClockPreset::try_from(s.clock_preset).map_err(|_| Code::BadAction)?;
            if req.turn_sec != 0 && s.turn_sec != 0 && req.turn_sec != s.turn_sec {
                return Err(Code::BadAction);
            }
            if req.extra_sec != 0 && s.extra_sec != 0 && req.extra_sec != s.extra_sec {
                return Err(Code::BadAction);
            }
            let turn_input = if s.turn_sec != 0 {
                s.turn_sec
            } else {
                req.turn_sec
            };
            let extra_input = if s.extra_sec != 0 {
                s.extra_sec
            } else {
                req.extra_sec
            };

            let (clock_preset, turn_sec, extra_sec) = if let Some((pt, pe)) =
                Self::preset_clock(raw_preset)
            {
                if (turn_input != 0 && turn_input != pt) || (extra_input != 0 && extra_input != pe)
                {
                    return Err(Code::BadAction);
                }
                (raw_preset, pt, pe)
            } else if raw_preset == ClockPreset::Custom {
                if !(MIN_TURN_SECS..=MAX_TURN_SECS).contains(&turn_input)
                    || extra_input > MAX_EXTRA_SECS
                {
                    return Err(Code::BadAction);
                }
                (ClockPreset::Custom, turn_input, extra_input)
            } else if turn_input == 0 && extra_input == 0 {
                (ClockPreset::Standard, DEFAULT_TURN_SECS, DEFAULT_EXTRA_SECS)
            } else {
                let turn = if turn_input == 0 {
                    DEFAULT_TURN_SECS
                } else {
                    turn_input
                };
                let extra = if extra_input == 0 {
                    DEFAULT_EXTRA_SECS
                } else {
                    extra_input
                };
                if !(MIN_TURN_SECS..=MAX_TURN_SECS).contains(&turn) || extra > MAX_EXTRA_SECS {
                    return Err(Code::BadAction);
                }
                (Self::classify_clock_preset(turn, extra), turn, extra)
            };

            let raw_mode = RoomGameMode::try_from(s.game_mode).map_err(|_| Code::BadAction)?;
            let hands_mode = match s.total_hands {
                0 => None,
                1 => Some(RoomGameMode::Single),
                4 => Some(RoomGameMode::East),
                8 => Some(RoomGameMode::South),
                16 => Some(RoomGameMode::Full),
                _ => return Err(Code::BadAction),
            };
            let game_mode = if raw_mode != RoomGameMode::Unspecified {
                if hands_mode.is_some_and(|m| m != raw_mode) {
                    return Err(Code::BadAction);
                }
                if req.sixteen && raw_mode != RoomGameMode::Full {
                    return Err(Code::BadAction);
                }
                raw_mode
            } else if let Some(m) = hands_mode {
                if req.sixteen && m != RoomGameMode::Full {
                    return Err(Code::BadAction);
                }
                m
            } else if req.sixteen {
                RoomGameMode::Full
            } else {
                RoomGameMode::Single
            };

            let min_fan = s.min_fan.unwrap_or(DEFAULT_MIN_FAN);
            if min_fan > MAX_MIN_FAN {
                return Err(Code::BadAction);
            }

            let hints_policy =
                match HintsPolicy::try_from(s.hints_policy).map_err(|_| Code::BadAction)? {
                    HintsPolicy::Unspecified | HintsPolicy::Enabled => HintsPolicy::Enabled,
                    HintsPolicy::Disabled => HintsPolicy::Disabled,
                };
            let watch_policy =
                match WatchPolicy::try_from(s.watch_policy).map_err(|_| Code::BadAction)? {
                    WatchPolicy::Unspecified | WatchPolicy::AllowLive => WatchPolicy::AllowLive,
                    WatchPolicy::DelayedOnly => WatchPolicy::DelayedOnly,
                    WatchPolicy::Disabled => WatchPolicy::Disabled,
                };
            let seat_order = match SeatOrderPolicy::try_from(s.seat_order)
                .map_err(|_| Code::BadAction)?
            {
                SeatOrderPolicy::Unspecified | SeatOrderPolicy::Manual => SeatOrderPolicy::Manual,
                SeatOrderPolicy::Random => SeatOrderPolicy::Random,
            };
            let seat_rotation =
                match SeatRotationPolicy::try_from(s.seat_rotation).map_err(|_| Code::BadAction)? {
                    SeatRotationPolicy::Unspecified | SeatRotationPolicy::Wmo => {
                        SeatRotationPolicy::Wmo
                    }
                    SeatRotationPolicy::Fixed => SeatRotationPolicy::Fixed,
                };
            let chat_policy =
                match ChatPolicy::try_from(s.chat_policy).map_err(|_| Code::BadAction)? {
                    ChatPolicy::Unspecified | ChatPolicy::Allow => ChatPolicy::Allow,
                    ChatPolicy::MuteInPlay => ChatPolicy::MuteInPlay,
                    ChatPolicy::Disabled => ChatPolicy::Disabled,
                };
            let flower_policy = match FlowerPolicy::try_from(s.flower_policy)
                .map_err(|_| Code::BadAction)?
            {
                FlowerPolicy::Unspecified | FlowerPolicy::WithFlowers => FlowerPolicy::WithFlowers,
                FlowerPolicy::NoFlowers => FlowerPolicy::NoFlowers,
            };
            let false_hu_policy =
                match FalseHuPolicy::try_from(s.false_hu_policy).map_err(|_| Code::BadAction)? {
                    FalseHuPolicy::Unspecified | FalseHuPolicy::Penalty => FalseHuPolicy::Penalty,
                    FalseHuPolicy::Forbid => FalseHuPolicy::Forbid,
                };

            let is_series = matches!(
                game_mode,
                RoomGameMode::East | RoomGameMode::South | RoomGameMode::Full
            );
            let is_bots_allowed = if is_series {
                if s.allow_bots == Some(true) {
                    return Err(Code::BadAction);
                }
                false
            } else {
                s.allow_bots.unwrap_or(true)
            };
            if s.has_password && password_hash.is_none() {
                return Err(Code::BadAction);
            }

            Ok(Self {
                clock_preset,
                turn_sec,
                extra_sec,
                game_mode,
                is_legacy_sixteen: false,
                min_fan,
                hints_policy,
                watch_policy,
                seat_order,
                seat_rotation,
                chat_policy,
                flower_policy,
                false_hu_policy,
                is_bots_allowed,
                is_friends_only: s.friends_only,
                password_hash,
            })
        } else {
            let turn_sec = if req.turn_sec == 0 {
                DEFAULT_TURN_SECS
            } else if (MIN_TURN_SECS..=MAX_TURN_SECS).contains(&req.turn_sec) {
                req.turn_sec
            } else {
                return Err(Code::BadAction);
            };
            let extra_sec = if req.extra_sec == 0 {
                DEFAULT_EXTRA_SECS
            } else if req.extra_sec <= MAX_EXTRA_SECS {
                req.extra_sec
            } else {
                return Err(Code::BadAction);
            };
            let clock_preset = Self::classify_clock_preset(turn_sec, extra_sec);
            let game_mode = if req.sixteen {
                RoomGameMode::Full
            } else {
                RoomGameMode::Single
            };
            Ok(Self {
                clock_preset,
                turn_sec,
                extra_sec,
                game_mode,
                is_legacy_sixteen: req.sixteen,
                is_bots_allowed: !req.sixteen,
                password_hash,
                ..Self::default_single()
            })
        }
    }

    /// 从持久化存档恢复房间配置，允许早期 v0.3.x 的 `free_secs >= 3` 记录。
    pub(crate) fn from_restored(
        free_secs: u64,
        reserve_secs: u64,
        competition: Option<&Competition>,
        rules: Option<&PersistedRules>,
    ) -> Result<Self, GameError> {
        if !(LEGACY_MIN_TURN_SECS..=u64::from(MAX_TURN_SECS)).contains(&free_secs)
            || reserve_secs > u64::from(MAX_EXTRA_SECS)
        {
            return Err(GameError::BadAction);
        }
        let turn_sec = free_secs as u32;
        let extra_sec = reserve_secs as u32;
        let (game_mode, is_legacy_sixteen) = match competition {
            None => (RoomGameMode::Single, false),
            Some(c) => (
                Self::mode_for_hands(c.total_hands()).ok_or(GameError::BadAction)?,
                c.is_legacy_encoding(),
            ),
        };
        let mut cfg = Self {
            clock_preset: Self::classify_clock_preset(turn_sec, extra_sec),
            turn_sec,
            extra_sec,
            game_mode,
            is_legacy_sixteen,
            is_bots_allowed: competition.is_none(),
            ..Self::default_single()
        };
        if let Some(r) = rules {
            r.validate()?;
            cfg.min_fan = r.min_fan;
            cfg.hints_policy = if r.is_hints_enabled {
                HintsPolicy::Enabled
            } else {
                HintsPolicy::Disabled
            };
            cfg.watch_policy =
                WatchPolicy::try_from(r.watch_policy).map_err(|_| GameError::BadAction)?;
            cfg.seat_order =
                SeatOrderPolicy::try_from(r.seat_order).map_err(|_| GameError::BadAction)?;
            cfg.seat_rotation =
                SeatRotationPolicy::try_from(r.seat_rotation).map_err(|_| GameError::BadAction)?;
            cfg.chat_policy =
                ChatPolicy::try_from(r.chat_policy).map_err(|_| GameError::BadAction)?;
            cfg.flower_policy = if r.has_flowers {
                FlowerPolicy::WithFlowers
            } else {
                FlowerPolicy::NoFlowers
            };
            cfg.false_hu_policy = if r.is_false_hu_allowed {
                FalseHuPolicy::Penalty
            } else {
                FalseHuPolicy::Forbid
            };
            cfg.is_bots_allowed = r.is_bots_allowed && !cfg.is_series();
            cfg.is_friends_only = r.is_friends_only;
            cfg.password_hash = r.password_hash;
        }
        if competition.is_some_and(Competition::is_fixed_seats) {
            cfg.seat_rotation = SeatRotationPolicy::Fixed;
        }
        Ok(cfg)
    }

    /// 导出需要写入日志的扩展规则；全默认时返回 `None` 以保持旧存档格式不变。
    pub(crate) fn persisted_rules(&self) -> Option<PersistedRules> {
        let default_bots = !self.is_series();
        let is_default = self.min_fan == DEFAULT_MIN_FAN
            && self.is_hints_enabled()
            && self.watch_policy == WatchPolicy::AllowLive
            && self.seat_order == SeatOrderPolicy::Manual
            && self.seat_rotation == SeatRotationPolicy::Wmo
            && self.chat_policy == ChatPolicy::Allow
            && self.has_flowers()
            && self.is_false_hu_allowed()
            && self.is_bots_allowed == default_bots
            && !self.is_friends_only
            && self.password_hash.is_none();
        if is_default {
            return None;
        }
        Some(PersistedRules {
            min_fan: self.min_fan,
            is_hints_enabled: self.is_hints_enabled(),
            watch_policy: self.watch_policy.into(),
            seat_order: self.seat_order.into(),
            seat_rotation: self.seat_rotation.into(),
            chat_policy: self.chat_policy.into(),
            has_flowers: self.has_flowers(),
            is_false_hu_allowed: self.is_false_hu_allowed(),
            is_bots_allowed: self.is_bots_allowed,
            is_friends_only: self.is_friends_only,
            password_hash: self.password_hash,
        })
    }

    /// 提取传给单局状态机的规则子集。
    ///
    /// ```
    /// use gh_mahjong_server_rust::room::settings::RoomConfig;
    ///
    /// let rules = RoomConfig::default_single().game_rules();
    /// assert_eq!(rules.min_fan, 8);
    /// assert!(rules.has_flowers);
    /// assert!(rules.is_false_hu_allowed);
    /// ```
    pub fn game_rules(self) -> GameRules {
        GameRules {
            min_fan: self.min_fan,
            has_flowers: self.has_flowers(),
            is_false_hu_allowed: self.is_false_hu_allowed(),
        }
    }

    /// 当前模式对应的总盘数（1/4/8/16）。
    pub fn total_hands(self) -> u8 {
        match self.game_mode {
            RoomGameMode::East => 4,
            RoomGameMode::South => 8,
            RoomGameMode::Full => 16,
            RoomGameMode::Unspecified | RoomGameMode::Single => 1,
        }
    }

    /// 是否为多盘系列赛（东风/半庄/全庄）。
    pub fn is_series(self) -> bool {
        self.total_hands() > 1
    }

    /// 是否为 16 盘全庄战（兼容旧字段 `sixteen`）。
    pub fn is_sixteen(self) -> bool {
        self.total_hands() == 16
    }

    /// 是否下发听牌与起和番辅助提示。
    pub fn is_hints_enabled(self) -> bool {
        self.hints_policy == HintsPolicy::Enabled
    }

    /// 是否使用 8 张花牌（144 张牌墙）。
    pub fn has_flowers(self) -> bool {
        self.flower_policy == FlowerPolicy::WithFlowers
    }

    /// 是否允许错和并按标准规则罚分。
    pub fn is_false_hu_allowed(self) -> bool {
        self.false_hu_policy == FalseHuPolicy::Penalty
    }

    /// 多盘模式是否固定座位不按 WMO 每圈换座。
    pub fn is_fixed_seat_rotation(self) -> bool {
        self.seat_rotation == SeatRotationPolicy::Fixed
    }

    /// 开局是否随机打乱四家初始座次。
    pub fn is_random_seats(self) -> bool {
        self.seat_order == SeatOrderPolicy::Random
    }

    /// 是否设置了进房密码。
    pub fn has_password(&self) -> bool {
        self.password_hash.is_some()
    }

    /// 校验进房或观战密码（无密码房间总是返回 `true`）。
    ///
    /// ```
    /// use gh_mahjong_server_rust::{
    ///     proto::C2sRoomCreate,
    ///     room::settings::RoomConfig,
    /// };
    ///
    /// let cfg = RoomConfig::from_create(&C2sRoomCreate {
    ///     password: "abcd".into(),
    ///     ..Default::default()
    /// })
    /// .unwrap();
    /// assert!(cfg.has_password());
    /// assert!(cfg.verify_password("abcd"));
    /// assert!(!cfg.verify_password("dcba"));
    /// ```
    pub fn verify_password(&self, candidate: &str) -> bool {
        match &self.password_hash {
            None => true,
            Some(expected) => constant_time_eq(expected, &hash_password(candidate)),
        }
    }

    /// 单次免费决策时间。
    pub fn free(self) -> Duration {
        Duration::from_secs(u64::from(self.turn_sec))
    }

    /// 局内储备时间。
    pub fn reserve(self) -> Duration {
        Duration::from_secs(u64::from(self.extra_sec))
    }

    /// 转换为下发给客户端的 Protobuf `RoomSettings`（不包含明文密码）。
    pub fn to_proto(&self) -> RoomSettings {
        RoomSettings {
            clock_preset: self.clock_preset.into(),
            turn_sec: self.turn_sec,
            extra_sec: self.extra_sec,
            game_mode: self.game_mode.into(),
            total_hands: u32::from(self.total_hands()),
            min_fan: Some(self.min_fan),
            hints_policy: self.hints_policy.into(),
            watch_policy: self.watch_policy.into(),
            seat_order: self.seat_order.into(),
            seat_rotation: self.seat_rotation.into(),
            chat_policy: self.chat_policy.into(),
            flower_policy: self.flower_policy.into(),
            false_hu_policy: self.false_hu_policy.into(),
            allow_bots: Some(self.is_bots_allowed),
            friends_only: self.is_friends_only,
            has_password: self.has_password(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_settings(settings: RoomSettings) -> C2sRoomCreate {
        C2sRoomCreate {
            settings: Some(settings),
            ..Default::default()
        }
    }

    #[test]
    fn default_create_uses_standard_20_plus_60_and_single_hand() {
        let cfg = RoomConfig::from_create(&C2sRoomCreate::default()).unwrap();
        assert_eq!(cfg, RoomConfig::default_single());
        assert_eq!(cfg.clock_preset, ClockPreset::Standard);
        assert_eq!((cfg.turn_sec, cfg.extra_sec), (20, 60));
        assert_eq!(cfg.game_mode, RoomGameMode::Single);
        assert_eq!(cfg.total_hands(), 1);
        assert!(!cfg.is_series());
        assert!(!cfg.is_sixteen());
        assert!(!cfg.is_legacy_sixteen);
        assert_eq!(cfg.min_fan, 8);
        assert!(cfg.is_hints_enabled());
        assert_eq!(cfg.watch_policy, WatchPolicy::AllowLive);
        assert!(!cfg.is_random_seats());
        assert!(!cfg.is_fixed_seat_rotation());
        assert_eq!(cfg.chat_policy, ChatPolicy::Allow);
        assert!(cfg.has_flowers());
        assert!(cfg.is_false_hu_allowed());
        assert!(cfg.is_bots_allowed);
        assert!(!cfg.is_friends_only);
        assert!(!cfg.has_password());
        assert!(cfg.persisted_rules().is_none());
        assert_eq!(
            cfg.to_proto(),
            RoomSettings {
                clock_preset: ClockPreset::Standard.into(),
                turn_sec: 20,
                extra_sec: 60,
                game_mode: RoomGameMode::Single.into(),
                total_hands: 1,
                min_fan: Some(8),
                hints_policy: HintsPolicy::Enabled.into(),
                watch_policy: WatchPolicy::AllowLive.into(),
                seat_order: SeatOrderPolicy::Manual.into(),
                seat_rotation: SeatRotationPolicy::Wmo.into(),
                chat_policy: ChatPolicy::Allow.into(),
                flower_policy: FlowerPolicy::WithFlowers.into(),
                false_hu_policy: FalseHuPolicy::Penalty.into(),
                allow_bots: Some(true),
                friends_only: false,
                has_password: false,
            }
        );
    }

    #[test]
    fn all_clock_presets_resolve_and_reject_conflicting_seconds() {
        for (preset, expected_turn, expected_extra) in [
            (ClockPreset::Standard, 20, 60),
            (ClockPreset::NoReserve, 20, 0),
            (ClockPreset::Fast, 5, 60),
            (ClockPreset::Long, 200, 200),
        ] {
            let cfg = RoomConfig::from_create(&with_settings(RoomSettings {
                clock_preset: preset.into(),
                ..Default::default()
            }))
            .unwrap();
            assert_eq!(cfg.clock_preset, preset);
            assert_eq!(
                (cfg.turn_sec, cfg.extra_sec),
                (expected_turn, expected_extra)
            );
            assert_eq!(cfg.free(), Duration::from_secs(u64::from(expected_turn)));
            assert_eq!(
                cfg.reserve(),
                Duration::from_secs(u64::from(expected_extra))
            );

            let matching = RoomConfig::from_create(&with_settings(RoomSettings {
                clock_preset: preset.into(),
                turn_sec: expected_turn,
                extra_sec: expected_extra,
                ..Default::default()
            }))
            .unwrap();
            assert_eq!(matching, cfg);

            assert_eq!(
                RoomConfig::from_create(&with_settings(RoomSettings {
                    clock_preset: preset.into(),
                    turn_sec: expected_turn + 1,
                    ..Default::default()
                })),
                Err(Code::BadAction)
            );
            assert_eq!(
                RoomConfig::from_create(&with_settings(RoomSettings {
                    clock_preset: preset.into(),
                    extra_sec: expected_extra + 1,
                    ..Default::default()
                })),
                Err(Code::BadAction)
            );
        }
    }

    #[test]
    fn custom_clock_validates_bounds_and_allows_zero_reserve() {
        for (turn, extra) in [(5, 0), (5, 60), (15, 0), (20, 60), (3_600, 86_400)] {
            let cfg = RoomConfig::from_create(&with_settings(RoomSettings {
                clock_preset: ClockPreset::Custom.into(),
                turn_sec: turn,
                extra_sec: extra,
                ..Default::default()
            }))
            .unwrap();
            assert_eq!(cfg.clock_preset, ClockPreset::Custom);
            assert_eq!((cfg.turn_sec, cfg.extra_sec), (turn, extra));
        }

        for (turn, extra) in [(0, 60), (4, 0), (4, 60), (3_601, 0), (20, 86_401)] {
            assert_eq!(
                RoomConfig::from_create(&with_settings(RoomSettings {
                    clock_preset: ClockPreset::Custom.into(),
                    turn_sec: turn,
                    extra_sec: extra,
                    ..Default::default()
                })),
                Err(Code::BadAction),
                "expected rejection for custom {turn}+{extra}"
            );
        }
    }

    #[test]
    fn all_game_modes_and_total_hands_resolve_and_reject_conflicts() {
        for (mode, hands, series, sixteen) in [
            (RoomGameMode::Single, 1, false, false),
            (RoomGameMode::East, 4, true, false),
            (RoomGameMode::South, 8, true, false),
            (RoomGameMode::Full, 16, true, true),
        ] {
            let by_mode = RoomConfig::from_create(&with_settings(RoomSettings {
                game_mode: mode.into(),
                ..Default::default()
            }))
            .unwrap();
            assert_eq!(by_mode.game_mode, mode);
            assert_eq!(by_mode.total_hands(), hands);
            assert_eq!(by_mode.is_series(), series);
            assert_eq!(by_mode.is_sixteen(), sixteen);
            assert!(!by_mode.is_legacy_sixteen);
            assert_eq!(by_mode.is_bots_allowed, !series);

            let by_hands = RoomConfig::from_create(&with_settings(RoomSettings {
                total_hands: u32::from(hands),
                ..Default::default()
            }))
            .unwrap();
            assert_eq!(by_hands, by_mode);
        }

        for bad in [2, 3, 5, 12, 32] {
            assert_eq!(
                RoomConfig::from_create(&with_settings(RoomSettings {
                    total_hands: bad,
                    ..Default::default()
                })),
                Err(Code::BadAction)
            );
        }
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                clock_preset: 99,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                game_mode: 99,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                game_mode: RoomGameMode::East.into(),
                total_hands: 8,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&C2sRoomCreate {
                sixteen: true,
                settings: Some(RoomSettings {
                    game_mode: RoomGameMode::East.into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            Err(Code::BadAction)
        );
    }

    #[test]
    fn extended_options_validate_bounds_enums_passwords_and_persisted_rules() {
        let req = C2sRoomCreate {
            settings: Some(RoomSettings {
                game_mode: RoomGameMode::South.into(),
                min_fan: Some(1),
                hints_policy: HintsPolicy::Disabled.into(),
                watch_policy: WatchPolicy::Disabled.into(),
                seat_order: SeatOrderPolicy::Random.into(),
                seat_rotation: SeatRotationPolicy::Fixed.into(),
                chat_policy: ChatPolicy::MuteInPlay.into(),
                flower_policy: FlowerPolicy::NoFlowers.into(),
                false_hu_policy: FalseHuPolicy::Forbid.into(),
                allow_bots: Some(false),
                friends_only: true,
                ..Default::default()
            }),
            password: "room-pass".into(),
            ..Default::default()
        };
        let cfg = RoomConfig::from_create(&req).unwrap();
        assert_eq!(cfg.min_fan, 1);
        assert!(!cfg.is_hints_enabled());
        assert_eq!(cfg.watch_policy, WatchPolicy::Disabled);
        assert!(cfg.is_random_seats());
        assert!(cfg.is_fixed_seat_rotation());
        assert_eq!(cfg.chat_policy, ChatPolicy::MuteInPlay);
        assert!(!cfg.has_flowers());
        assert!(!cfg.is_false_hu_allowed());
        assert!(!cfg.is_bots_allowed);
        assert!(cfg.is_friends_only);
        assert!(cfg.has_password());
        assert!(cfg.verify_password("room-pass"));
        assert!(!cfg.verify_password("other"));

        let proto = cfg.to_proto();
        assert!(proto.has_password);
        assert_eq!(proto.min_fan, Some(1));

        let persisted = cfg.persisted_rules().unwrap();
        let json = serde_json::to_string(&persisted).unwrap();
        assert!(!json.contains("room-pass"));
        let decoded: PersistedRules = serde_json::from_str(&json).unwrap();
        let comp = Competition::with_options([1, 2, 3, 4], false, 8, true).unwrap();
        let restored = RoomConfig::from_restored(20, 60, Some(&comp), Some(&decoded)).unwrap();
        assert_eq!(restored, cfg);

        // Invalid min_fan, enums, password, allow_bots on series, has_password without password.
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                min_fan: Some(89),
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                hints_policy: 9,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                watch_policy: 9,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                seat_order: 9,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                seat_rotation: 9,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                chat_policy: 9,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                flower_policy: 9,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                false_hu_policy: 9,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                game_mode: RoomGameMode::East.into(),
                allow_bots: Some(true),
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&with_settings(RoomSettings {
                has_password: true,
                ..Default::default()
            })),
            Err(Code::BadAction)
        );
        for bad_pw in ["   ", &"x".repeat(MAX_ROOM_PASSWORD_LEN + 1)] {
            assert_eq!(
                RoomConfig::from_create(&C2sRoomCreate {
                    password: bad_pw.into(),
                    ..Default::default()
                }),
                Err(Code::BadAction)
            );
        }
    }

    #[test]
    fn legacy_requests_preserve_compatibility_and_validate_turn_min() {
        let legacy_full = RoomConfig::from_create(&C2sRoomCreate {
            turn_sec: 15,
            extra_sec: 45,
            sixteen: true,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(legacy_full.clock_preset, ClockPreset::Custom);
        assert_eq!((legacy_full.turn_sec, legacy_full.extra_sec), (15, 45));
        assert_eq!(legacy_full.game_mode, RoomGameMode::Full);
        assert!(legacy_full.is_legacy_sixteen);
        assert!(!legacy_full.is_bots_allowed);

        assert_eq!(
            RoomConfig::from_create(&C2sRoomCreate {
                turn_sec: 4,
                extra_sec: 60,
                ..Default::default()
            }),
            Err(Code::BadAction)
        );
        assert_eq!(
            RoomConfig::from_create(&C2sRoomCreate {
                turn_sec: 120,
                extra_sec: 86_401,
                ..Default::default()
            }),
            Err(Code::BadAction)
        );
    }

    #[test]
    fn restore_accepts_legacy_turn_and_infers_mode_from_competition() {
        let single = RoomConfig::from_restored(3, 0, None, None).unwrap();
        assert_eq!(single.turn_sec, 3);
        assert_eq!(single.extra_sec, 0);
        assert_eq!(single.game_mode, RoomGameMode::Single);
        assert!(!single.is_legacy_sixteen);

        let east_comp = Competition::with_hands([1, 2, 3, 4], false, 4).unwrap();
        let east = RoomConfig::from_restored(20, 0, Some(&east_comp), None).unwrap();
        assert_eq!(east.clock_preset, ClockPreset::NoReserve);
        assert_eq!(east.game_mode, RoomGameMode::East);
        assert!(!east.is_legacy_sixteen);

        let legacy_comp = Competition::new([1, 2, 3, 4], false);
        let legacy = RoomConfig::from_restored(20, 60, Some(&legacy_comp), None).unwrap();
        assert_eq!(legacy.clock_preset, ClockPreset::Standard);
        assert_eq!(legacy.game_mode, RoomGameMode::Full);
        assert!(legacy.is_legacy_sixteen);

        assert!(RoomConfig::from_restored(2, 60, None, None).is_err());
        assert!(RoomConfig::from_restored(3_601, 60, None, None).is_err());
        assert!(RoomConfig::from_restored(20, 86_401, None, None).is_err());
    }
}
