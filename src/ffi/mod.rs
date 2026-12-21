//! 规则引擎的安全边界。C++ 每次调用独占牌型上下文，不跨房间共享可变状态。
mod bindings;
use crate::{
    proto::{ActionType, FanItem},
    tile::Tile,
};
use bindings::*;
use thiserror::Error;

/// 引擎输入错误与运行错误分开处理，避免把内部失败判作玩家错和。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum RuleError {
    #[error("invalid hand or tile context")]
    InvalidHand,
    #[error("native rule engine error ({0})")]
    Engine(i32),
}

fn check(code: i32) -> Result<(), RuleError> {
    match code {
        0 => Ok(()),
        -1 => Err(RuleError::InvalidHand),
        other => Err(RuleError::Engine(other)),
    }
}

/// 副露用中间牌（吃）或重复牌（碰杠）表示。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meld {
    pub kind: ActionType,
    pub tile: Tile,
    pub offer: u8,
}

impl Meld {
    /// 返回副露中按顺序展开的牌。
    pub fn tiles(self) -> Result<Vec<Tile>, RuleError> {
        match self.kind {
            ActionType::ActChi
                if self.tile.wire() < 0x40 && (2..=8).contains(&(self.tile.wire() & 15)) =>
            {
                [self.tile.wire() - 1, self.tile.wire(), self.tile.wire() + 1]
                    .into_iter()
                    .map(|v| Tile::try_from(u32::from(v)).map_err(|_| RuleError::InvalidHand))
                    .collect()
            }
            ActionType::ActPeng => Ok(vec![self.tile; 3]),
            ActionType::ActGangMing | ActionType::ActGangAn | ActionType::ActGangJia => {
                Ok(vec![self.tile; 4])
            }
            _ => Err(RuleError::InvalidHand),
        }
    }
}

/// 用于听牌或和牌的立牌、副露和牌局条件。standing 始终排除外加的那张和牌。
pub struct HandContext<'a> {
    pub standing: &'a [Tile],
    pub melds: &'a [Meld],
    pub flowers: &'a [Tile],
    pub seat: u8,
    /// 圈风与门风分别传入，均以东南西北对应 0 到 3。
    pub prevailing: u8,
    pub self_draw: bool,
    pub fourth_tile: bool,
    pub last_wall_tile: bool,
    pub kong: bool,
}

/// 引擎返回的总番和逐项番数，与旧客户端的 FanItem 一致。
#[derive(Clone, Debug, Default)]
pub struct Score {
    pub total: i32,
    pub fans: Vec<FanItem>,
}

impl Score {
    /// 非花番总数（扣除 id == 81 的花牌番）。
    pub fn non_flower_fan(&self) -> u32 {
        (self.total
            - self
                .fans
                .iter()
                .filter(|f| f.id == 81)
                .map(|f| f.score as i32)
                .sum::<i32>())
            .max(0) as u32
    }

    /// 花牌计入支付总番，起和门槛只计非花番；`min_fan == 0` 时仍要求已成合法和型（非花番大于 0）。
    ///
    /// ```
    /// use gh_mahjong_server_rust::{ffi::Score, proto::FanItem};
    ///
    /// let score = Score {
    ///     total: 10,
    ///     fans: vec![
    ///         FanItem { id: 60, score: 2 },
    ///         FanItem { id: 81, score: 1 },
    ///         FanItem { id: 81, score: 1 },
    ///         FanItem { id: 81, score: 1 },
    ///         FanItem { id: 81, score: 1 },
    ///         FanItem { id: 81, score: 1 },
    ///         FanItem { id: 81, score: 1 },
    ///         FanItem { id: 81, score: 1 },
    ///         FanItem { id: 81, score: 1 },
    ///     ],
    /// };
    /// assert_eq!(score.non_flower_fan(), 2);
    /// assert!(!score.can_win());
    /// assert!(score.can_win_with_min_fan(0));
    /// assert!(score.can_win_with_min_fan(2));
    /// assert!(!score.can_win_with_min_fan(4));
    /// ```
    pub fn can_win_with_min_fan(&self, min_fan: u32) -> bool {
        let non_flower = self.non_flower_fan();
        non_flower > 0 && non_flower >= min_fan
    }

    /// 花牌计入支付总番，标准国标起和门槛只计非花番（>= 8）。
    pub fn can_win(&self) -> bool {
        self.can_win_with_min_fan(8)
    }
}

fn counts(tiles: &[Tile]) -> Result<[u8; 34], RuleError> {
    if tiles.len() > 14 {
        return Err(RuleError::InvalidHand);
    }
    let mut counts = [0; 34];
    for tile in tiles {
        let n = counts
            .get_mut(usize::from(tile.id() - 1))
            .ok_or(RuleError::InvalidHand)?;
        *n += 1;
        if *n > 4 {
            return Err(RuleError::InvalidHand);
        }
    }
    Ok(counts)
}

impl HandContext<'_> {
    fn raw(&self, win: Option<Tile>) -> Result<RawHand, RuleError> {
        if self.melds.len() > 4
            || self.standing.len() + self.melds.len() * 3 != 13
            || self.seat > 3
            || self.prevailing > 3
            || win.is_some_and(Tile::is_flower)
            || self.flowers.len() > 8
        {
            return Err(RuleError::InvalidHand);
        }
        let mut melds = [RawMeld::default(); 4];
        for (slot, meld) in melds.iter_mut().zip(self.melds) {
            *slot = RawMeld {
                kind: meld.kind as u8,
                tile: meld.tile.id(),
                offer: meld.offer,
            };
        }
        let mut flowers = 0;
        for tile in self.flowers {
            if !tile.is_flower() {
                return Err(RuleError::InvalidHand);
            }
            let bit = 1 << (tile.id() - 35);
            if flowers & bit != 0 {
                return Err(RuleError::InvalidHand);
            }
            flowers |= bit;
        }
        Ok(RawHand {
            counts: counts(self.standing)?,
            melds,
            meld_count: self.melds.len() as u8,
            last: win.map_or(0, Tile::id),
            flowers,
            prevailing: 28 + self.prevailing,
            seat_wind: 28 + self.seat,
            self_draw: self.self_draw.into(),
            fourth_tile: self.fourth_tile.into(),
            last_wall_tile: self.last_wall_tile.into(),
            kong: self.kong.into(),
        })
    }

    /// 验证和型，计算番种；未成和型时返回零分。
    pub fn score(&self, win: Tile) -> Result<Score, RuleError> {
        let raw = self.raw(Some(win))?;
        let mut out = RawScore {
            total: 0,
            occurrences: [0; 83],
            points: [0; 83],
        };
        // SAFETY: 两个 repr(C) 对象在调用期间有效且不重叠，C++ 不保存指针。
        check(unsafe { gbmj_score_hand(&raw, &mut out) })?;
        let mut fans = Vec::new();
        for (id, &n) in out.occurrences.iter().enumerate().skip(1) {
            fans.extend(std::iter::repeat_n(
                FanItem {
                    id: id as u32,
                    score: out.points[id].into(),
                },
                n.into(),
            ));
        }
        Ok(Score {
            total: out.total,
            fans,
        })
    }

    /// 返回成和型的进张，花牌不能进入听口。
    pub fn waits(&self) -> Result<Vec<Tile>, RuleError> {
        let raw = self.raw(None)?;
        let mut mask = 0;
        // SAFETY: 本地对象和输出掩码的地址有效，双方使用相同的 64 位表示。
        check(unsafe { gbmj_waits(&raw, &mut mask) })?;
        tiles_in(mask).collect()
    }
}

fn tiles_in(mask: u64) -> impl Iterator<Item = Result<Tile, RuleError>> {
    (1..=34)
        .filter(move |id| mask & (1 << (id - 1)) != 0)
        .map(|id| Tile::from_id(id).map_err(|_| RuleError::InvalidHand))
}

/// 查询出牌和副露候选。响应顺位、海底禁杠等阶段条件由房间状态机决定。
pub fn meld_options(
    hand: &[Tile],
    melds: &[Meld],
    offered: Option<Tile>,
    may_chi: bool,
) -> Result<Vec<(ActionType, Tile)>, RuleError> {
    let counts = counts(hand)?;
    let mut pungs = 0;
    for meld in melds.iter().filter(|m| m.kind == ActionType::ActPeng) {
        if meld.tile.is_flower() {
            return Err(RuleError::InvalidHand);
        }
        pungs |= 1 << (meld.tile.id() - 1);
    }
    let mut out = RawOptions::default();
    // SAFETY: counts 是固定 34 字节数组，out 由调用方独占且与只读输入不重叠。
    check(unsafe {
        gbmj_meld_options(
            counts.as_ptr(),
            pungs,
            offered.map_or(0, Tile::id),
            may_chi.into(),
            &mut out,
        )
    })?;
    let mut actions = Vec::new();
    for (kind, mask) in [
        (ActionType::ActDiscard, out.discard),
        (ActionType::ActChi, out.chi),
        (ActionType::ActPeng, out.peng),
        (ActionType::ActGangMing, out.open_kong),
        (ActionType::ActGangAn, out.closed_kong),
        (ActionType::ActGangJia, out.added_kong),
    ] {
        for tile in tiles_in(mask) {
            actions.push((kind, tile?));
        }
    }
    Ok(actions)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tile(id: u8) -> Tile {
        Tile::from_id(id).unwrap()
    }
    fn context<'a>(standing: &'a [Tile], melds: &'a [Meld]) -> HandContext<'a> {
        HandContext {
            standing,
            melds,
            flowers: &[],
            seat: 0,
            prevailing: 0,
            self_draw: false,
            fourth_tile: false,
            last_wall_tile: false,
            kong: false,
        }
    }
    #[test]
    fn south_round_scores_south_pung_independently_of_seat() {
        let h = [29, 29, 29, 1, 2, 3, 10, 11, 12, 23, 24, 25, 7].map(tile);
        let mut ctx = context(&h, &[]);
        let east = ctx.score(tile(7)).unwrap();
        ctx.prevailing = 1;
        let south = ctx.score(tile(7)).unwrap();
        assert!(!east.fans.iter().any(|fan| fan.id == 60));
        assert!(south.fans.iter().any(|fan| fan.id == 60 && fan.score == 2));
        assert!(!south.fans.iter().any(|fan| fan.id == 61));
        assert!(south.total > east.total);
        ctx.prevailing = 4;
        assert!(matches!(ctx.score(tile(7)), Err(RuleError::InvalidHand)));
    }
    #[test]
    fn reproduces_legacy_18_fan() {
        let melds = [2, 20].map(|id| Meld {
            kind: ActionType::ActChi,
            tile: tile(id),
            offer: 1,
        });
        let hand = [1, 2, 3, 19, 20, 13, 13].map(tile);
        let result = context(&hand, &melds).score(tile(21)).unwrap();
        assert_eq!(result.total, 18);
        assert!(result.can_win());
        assert!(result.can_win_with_min_fan(16));
        assert!(!result.can_win_with_min_fan(24));
    }
    #[test]
    fn custom_min_fan_ignores_flowers_and_rejects_non_winning_hands() {
        let non_winning = Score::default();
        assert!(!non_winning.can_win_with_min_fan(0));

        let flowers_only = Score {
            total: 8,
            fans: vec![FanItem { id: 81, score: 1 }; 8],
        };
        assert_eq!(flowers_only.non_flower_fan(), 0);
        assert!(!flowers_only.can_win_with_min_fan(0));

        let low = Score {
            total: 10,
            fans: [
                vec![FanItem { id: 60, score: 2 }],
                vec![FanItem { id: 81, score: 1 }; 8],
            ]
            .concat(),
        };
        assert!(low.can_win_with_min_fan(0));
        assert!(low.can_win_with_min_fan(1));
        assert!(low.can_win_with_min_fan(2));
        assert!(!low.can_win_with_min_fan(4));
        assert!(!low.can_win());
    }
    #[test]
    fn reproduces_332_fan_and_eight_flowers() {
        let melds = [32, 33, 34, 28].map(|id| Meld {
            kind: ActionType::ActGangAn,
            tile: tile(id),
            offer: 0,
        });
        let hand = [tile(31)];
        let flowers = [35, 36, 37, 38, 39, 40, 41, 42].map(tile);
        let ctx = HandContext {
            flowers: &flowers,
            self_draw: true,
            last_wall_tile: true,
            kong: true,
            ..context(&hand, &melds)
        };
        let score = ctx.score(tile(31)).unwrap();
        assert_eq!(score.total, 332);
        assert_eq!(score.fans.iter().filter(|f| f.id == 81).count(), 8);
    }
    #[test]
    fn retains_mixed_kongs_id_82_worth_five() {
        let melds = [
            Meld {
                kind: ActionType::ActGangAn,
                tile: tile(10),
                offer: 0,
            },
            Meld {
                kind: ActionType::ActGangMing,
                tile: tile(2),
                offer: 1,
            },
        ];
        let hand = [21, 21, 21, 22, 22, 22, 17].map(tile);
        let score = context(&hand, &melds).score(tile(17)).unwrap();
        assert!(score.fans.iter().any(|f| f.id == 82 && f.score == 5));
    }
    #[test]
    fn waits_exclude_flowers_and_wrong_tile_counts_fail() {
        let standing = [3, 3, 4, 4, 4, 5, 5, 5, 6, 6, 6, 6, 7].map(tile);
        let waits = context(&standing, &[]).waits().unwrap();
        assert!(!waits.is_empty());
        assert!(waits.iter().all(|t| !t.is_flower()));
        assert!(context(&[tile(1); 13], &[]).score(tile(2)).is_err());
        assert!(context(&standing[..12], &[]).waits().is_err());
        assert!(context(&standing, &[]).score(tile(42)).is_err());
    }
    #[test]
    fn options_obey_suit_edges_and_pung_kong_counts() {
        let hand = [2, 3, 9, 10, 11, 28, 28, 28].map(tile);
        let actions = meld_options(&hand, &[], Some(tile(1)), true).unwrap();
        assert_eq!(actions, [(ActionType::ActChi, tile(2))]);
        assert!(
            meld_options(&hand, &[], Some(tile(1)), false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            meld_options(&hand, &[], Some(tile(28)), true)
                .unwrap()
                .len(),
            2
        );
    }
    #[test]
    fn native_api_rejects_null_and_out_of_bounds_melds() {
        let mut out = RawScore {
            total: 0,
            occurrences: [0; 83],
            points: [0; 83],
        };
        // SAFETY: API 明确接受空指针并返回输入错误；out 可写且独占。
        assert_eq!(unsafe { gbmj_score_hand(std::ptr::null(), &mut out) }, -1);
        let standing = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13].map(tile);
        let mut raw = context(&standing, &[]).raw(Some(tile(1))).unwrap();
        raw.meld_count = 5;
        // SAFETY: raw 与 out 初始化且不重叠，非法数量应在 C++ 读取数组前被拒绝。
        assert_eq!(unsafe { gbmj_score_hand(&raw, &mut out) }, -1);
    }

    #[test]
    fn pruned_waits_and_score_match_exhaustive_engine_on_all_shapes() {
        use rand::{Rng, SeedableRng, rngs::StdRng};
        let check_hand = |standing: &[Tile], melds: &[Meld]| {
            let ctx = context(standing, melds);
            let waits = ctx.waits().unwrap();
            let mut brute = Vec::new();
            for id in 1..=34u8 {
                let candidate = tile(id);
                let copies = standing.iter().filter(|&&t| t == candidate).count()
                    + melds
                        .iter()
                        .flat_map(|m| m.tiles().unwrap())
                        .filter(|&t| t == candidate)
                        .count();
                if copies >= 4 {
                    continue;
                }
                if ctx.score(candidate).unwrap().total > 0 {
                    brute.push(candidate);
                }
            }
            assert_eq!(waits, brute, "standing={standing:?} melds={melds:?}");
        };
        let cases: Vec<(Vec<u8>, Vec<Meld>)> = vec![
            // Thirteen Orphans: 12-unique single wait and 13-unique 13-way wait
            (
                vec![1, 9, 10, 18, 19, 27, 28, 29, 30, 31, 32, 33, 33],
                vec![],
            ),
            (
                vec![1, 9, 10, 18, 19, 27, 28, 29, 30, 31, 32, 33, 34],
                vec![],
            ),
            // Seven Pairs & Shifting Seven Pairs
            (vec![1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7], vec![]),
            (vec![1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6], vec![]),
            // Lesser & Greater Honors and Knitted Tiles
            (
                vec![1, 4, 7, 11, 14, 17, 21, 24, 28, 29, 30, 31, 32],
                vec![],
            ),
            (
                vec![1, 4, 7, 11, 14, 21, 24, 27, 28, 29, 30, 31, 32],
                vec![],
            ),
            // Knitted Straight (0 melds & 1 meld, complete 9 & 8-of-9)
            (vec![1, 4, 7, 11, 14, 17, 21, 24, 27, 2, 3, 4, 28], vec![]),
            (vec![1, 4, 7, 11, 14, 17, 21, 24, 2, 3, 4, 28, 28], vec![]),
            (
                vec![1, 4, 7, 11, 14, 17, 21, 24, 27, 28],
                vec![Meld {
                    kind: ActionType::ActPeng,
                    tile: tile(2),
                    offer: 1,
                }],
            ),
            // Nine Gates (9-way wait)
            (vec![1, 1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 9, 9], vec![]),
            // Exhausted 4-of-a-kind tile inside hand and inside meld
            (vec![1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6], vec![]),
            (
                vec![5],
                vec![
                    Meld {
                        kind: ActionType::ActGangAn,
                        tile: tile(1),
                        offer: 0,
                    },
                    Meld {
                        kind: ActionType::ActPeng,
                        tile: tile(2),
                        offer: 1,
                    },
                    Meld {
                        kind: ActionType::ActPeng,
                        tile: tile(3),
                        offer: 2,
                    },
                    Meld {
                        kind: ActionType::ActPeng,
                        tile: tile(4),
                        offer: 3,
                    },
                ],
            ),
        ];
        for (standing, melds) in cases {
            let standing: Vec<_> = standing.into_iter().map(tile).collect();
            check_hand(&standing, &melds);
        }
        // Invalid trailing flags must still be rejected even on non-winning hands.
        let non_winning = [1, 3, 5, 7, 9, 10, 12, 14, 16, 18, 28, 29, 30].map(tile);
        assert!(matches!(
            HandContext {
                fourth_tile: true,
                ..context(&non_winning, &[])
            }
            .score(tile(1)),
            Err(RuleError::InvalidHand)
        ));
        assert!(matches!(
            HandContext {
                kong: true,
                self_draw: true,
                ..context(&non_winning, &[])
            }
            .score(tile(2)),
            Err(RuleError::InvalidHand)
        ));
        assert!(matches!(
            HandContext {
                kong: true,
                last_wall_tile: true,
                ..context(&non_winning, &[])
            }
            .score(tile(2)),
            Err(RuleError::InvalidHand)
        ));
        // Seeded random hands across 0..=4 melds.
        let mut rng = StdRng::seed_from_u64(0x5EED_CAFE);
        for _ in 0..300 {
            let meld_count = rng.random_range(0..=4usize);
            let mut deck = [4u8; 34];
            let mut melds = Vec::new();
            for _ in 0..meld_count {
                let kind = rng.random_range(0..3);
                if kind == 0 {
                    let suit = rng.random_range(0..3usize);
                    let mid = rng.random_range(1..=7usize);
                    let idx = suit * 9 + mid;
                    if deck[idx - 1] > 0 && deck[idx] > 0 && deck[idx + 1] > 0 {
                        deck[idx - 1] -= 1;
                        deck[idx] -= 1;
                        deck[idx + 1] -= 1;
                        melds.push(Meld {
                            kind: ActionType::ActChi,
                            tile: tile((idx + 1) as u8),
                            offer: 1,
                        });
                    }
                } else {
                    let idx = rng.random_range(0..34usize);
                    if deck[idx] >= 3 {
                        deck[idx] -= 3;
                        melds.push(Meld {
                            kind: ActionType::ActPeng,
                            tile: tile((idx + 1) as u8),
                            offer: 1,
                        });
                    }
                }
            }
            let need = 13 - melds.len() * 3;
            let mut standing = Vec::with_capacity(need);
            while standing.len() < need {
                let idx = rng.random_range(0..34usize);
                if deck[idx] > 0 {
                    deck[idx] -= 1;
                    standing.push(tile((idx + 1) as u8));
                }
            }
            check_hand(&standing, &melds);
        }
    }
}
