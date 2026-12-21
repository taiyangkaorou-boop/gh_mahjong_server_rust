//! 比赛按初始参赛顺序计分，发牌时投影到当盘门风。原版固定十六盘，新排位可选择一至四圈。
use crate::proto::CompetitionView;
use serde::{Deserialize, Serialize};

// 世界麻将组织《麻将竞赛规则》附件四座位调换表，每行是各圈首盘的东南西北家。
const OPENING: [[usize; 4]; 4] = [[0, 1, 2, 3], [1, 0, 3, 2], [2, 3, 1, 0], [3, 2, 0, 1]];
pub(crate) const HANDS: u8 = 16;
pub(crate) const BREAK_SECS: u64 = 10;
pub(crate) const RECOVERY_SECS: u64 = 60;

/// 当前比赛及已结算积分。盘号从 1 开始，圈风从 0 开始。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Competition {
    pub id: String,
    pub ranked: bool,
    pub players: [i64; 4],
    pub hand: u8,
    // 零代表原版固定十六盘，保留旧存档和原客户端的编码。
    #[serde(default, skip_serializing_if = "is_legacy")]
    requested_hands: u8,
    // 好友多盘房间可选固定座次轮庄（不按 WMO 附件四每圈换座）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    fixed_seats: bool,
    totals: [i32; 4],
    pub settled: bool,
}

fn is_legacy(hands: &u8) -> bool {
    *hands == 0
}

impl Competition {
    pub fn new(players: [i64; 4], ranked: bool) -> Self {
        Self {
            id: format!("{:032x}", rand::random::<u128>()),
            ranked,
            players,
            hand: 1,
            requested_hands: 0,
            fixed_seats: false,
            totals: [0; 4],
            settled: false,
        }
    }

    pub fn with_options(
        players: [i64; 4],
        ranked: bool,
        hands: u8,
        is_fixed_seats: bool,
    ) -> Option<Self> {
        if !matches!(hands, 4 | 8 | 16) || (ranked && is_fixed_seats) {
            return None;
        }
        let c = Self {
            requested_hands: hands,
            fixed_seats: is_fixed_seats,
            ..Self::new(players, ranked)
        };
        c.valid_progress().then_some(c)
    }

    pub fn with_hands(players: [i64; 4], ranked: bool, hands: u8) -> Option<Self> {
        Self::with_options(players, ranked, hands, false)
    }

    pub fn is_fixed_seats(&self) -> bool {
        self.fixed_seats
    }

    pub fn ranked(players: [i64; 4], hands: u8) -> Option<Self> {
        Self::with_hands(players, true, hands)
    }

    pub fn is_legacy_encoding(&self) -> bool {
        self.requested_hands == 0
    }

    pub fn total_hands(&self) -> u8 {
        if self.requested_hands == 0 {
            HANDS
        } else {
            self.requested_hands
        }
    }

    pub fn wind(&self) -> u8 {
        (self.hand - 1) / 4
    }

    fn order(&self) -> [usize; 4] {
        let mut order = if self.fixed_seats {
            OPENING[0]
        } else {
            OPENING[usize::from(self.wind())]
        };
        order.rotate_left(usize::from((self.hand - 1) % 4));
        order
    }

    pub fn seats(&self) -> [i64; 4] {
        self.order().map(|i| self.players[i])
    }

    pub fn complete(&self) -> bool {
        self.hand == self.total_hands() && self.settled
    }

    /// 恢复时先核对盘号和原始阵容，再用盘号索引换座表。
    pub fn valid_progress(&self) -> bool {
        (self.requested_hands == 0 || matches!(self.requested_hands, 4 | 8 | 16))
            && (!self.ranked || !self.fixed_seats)
            && (1..=self.total_hands()).contains(&self.hand)
            && self.id.len() == 32
            && self.id.bytes().all(|b| b.is_ascii_hexdigit())
            && self
                .players
                .iter()
                .enumerate()
                .all(|(i, &uid)| uid > 0 && !self.players[..i].contains(&uid))
            && self.totals.into_iter().map(i64::from).sum::<i64>() == 0
            && (self.hand != 1 || self.settled || self.totals == [0; 4])
    }

    pub fn advance(&mut self) -> bool {
        if !self.settled || self.hand >= self.total_hands() {
            return false;
        }
        self.hand += 1;
        self.settled = false;
        true
    }

    pub fn settle(&mut self, scores: [i32; 4]) -> bool {
        if self.settled
            || !(1..=self.total_hands().min(HANDS)).contains(&self.hand)
            || scores.into_iter().map(i64::from).sum::<i64>() != 0
        {
            return false;
        }
        let mut updated = self.totals;
        for (seat, player) in self.order().into_iter().enumerate() {
            let Some(value) = updated[player].checked_add(scores[seat]) else {
                return false;
            };
            updated[player] = value;
        }
        self.totals = updated;
        self.settled = true;
        true
    }

    /// 以十二分之一分为单位，二、三、四人并列都能精确均分。
    pub fn view(&self) -> CompetitionView {
        let scores = self.order().map(|i| self.totals[i]);
        let ranks = scores.map(|points| 1 + scores.iter().filter(|&&v| v > points).count() as u32);
        let standard = if self.complete() {
            ranks
                .map(|rank| {
                    let count = ranks.iter().filter(|&&r| r == rank).count();
                    let start = rank as usize - 1;
                    [48, 24, 12, 0][start..start + count].iter().sum::<u32>() / count as u32
                })
                .to_vec()
        } else {
            Vec::new()
        };
        CompetitionView {
            total_hands: self.requested_hands.into(),
            id: self.id.clone(),
            ranked: self.ranked,
            hand: u32::from(self.hand),
            players: self.seats().to_vec(),
            totals: scores.to_vec(),
            ranks: ranks.to_vec(),
            complete: self.complete(),
            standard_twelfths: standard,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn explicit_formats_finish_on_time_and_survive_serialization() {
        let roster = [1, 2, 3, 4];
        for n in [1, 2, 3, 5, 12, 17, 255] {
            assert!(Competition::ranked(roster, n).is_none());
        }
        assert!(Competition::ranked([1, 1, 2, 3], 4).is_none());
        assert!(Competition::ranked([1, -2, 3, 4], 4).is_none());
        for hands in [4, 8, 16] {
            let mut c = Competition::ranked(roster, hands).unwrap();
            for n in 1..=hands {
                c = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
                assert_eq!(c.view().total_hands, u32::from(hands));
                assert!(c.settle([0; 4]));
                assert_eq!(c.complete(), n == hands);
                assert_eq!(c.view().standard_twelfths.is_empty(), n < hands);
                assert_eq!(c.advance(), n < hands);
            }
        }
        let legacy = Competition::new(roster, true);
        assert_eq!(legacy.total_hands(), 16);
        assert_eq!(legacy.view().total_hands, 0);
        assert!(legacy.is_legacy_encoding());
    }

    #[test]
    fn non_ranked_series_formats_support_east_south_and_full_progression() {
        let roster = [10, 20, 30, 40];
        for n in [0, 1, 2, 3, 5, 12, 17, 255] {
            assert!(Competition::with_hands(roster, false, n).is_none());
        }
        for (hands, expected_last_wind) in [(4, 0), (8, 1), (16, 3)] {
            let mut c = Competition::with_hands(roster, false, hands).unwrap();
            assert!(!c.ranked);
            assert!(!c.is_legacy_encoding());
            assert_eq!(c.total_hands(), hands);
            for n in 1..=hands {
                assert!(c.valid_progress());
                c = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
                assert_eq!(c.wind(), (n - 1) / 4);
                assert!(c.wind() <= expected_last_wind);
                let v = c.view();
                assert!(!v.ranked);
                assert_eq!(v.total_hands, u32::from(hands));
                assert!(c.settle([0; 4]));
                assert_eq!(c.complete(), n == hands);
                assert_eq!(c.view().standard_twelfths.is_empty(), n < hands);
                assert_eq!(c.advance(), n < hands);
            }
            assert_eq!(c.view().standard_twelfths.iter().sum::<u32>(), 84);
        }
    }

    #[test]
    fn fixed_seat_rotation_keeps_neighbors_constant_and_rejects_ranked() {
        let roster = [11, 12, 13, 14];
        assert!(Competition::with_options(roster, true, 8, true).is_none());
        let mut c = Competition::with_options(roster, false, 16, true).unwrap();
        assert!(c.is_fixed_seats());
        let mut dealers = Vec::new();
        for n in 1..=16 {
            c = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
            assert!(c.valid_progress());
            let seats = c.seats();
            dealers.push(seats[0]);
            assert!(c.settle([0; 4]));
            assert_eq!(c.advance(), n < 16);
        }
        assert_eq!(
            dealers,
            [
                11, 12, 13, 14, 11, 12, 13, 14, 11, 12, 13, 14, 11, 12, 13, 14
            ]
        );
    }

    #[test]
    fn each_player_deals_once_per_wind_and_keeps_own_score() {
        let mut c = Competition::new([11, 12, 13, 14], true);
        let mut dealers = Vec::new();
        for n in 1..=16 {
            assert_eq!(c.wind(), (n - 1) / 4);
            assert!(!c.advance());
            let seats = c.seats();
            dealers.push(seats[0]);
            let scores = seats.map(|uid| if uid == 11 { 3 } else { -1 });
            assert!(c.settle(scores));
            assert!(!c.settle(scores));
            let v = c.view();
            assert_eq!(v.totals, scores.map(|x| x * i32::from(n)));
            assert_eq!(v.complete, n == 16);
            assert_eq!(c.advance(), n < 16);
        }
        assert_eq!(
            dealers,
            [
                11, 12, 13, 14, 12, 11, 14, 13, 13, 14, 12, 11, 14, 13, 11, 12
            ]
        );
        assert_eq!(c.view().standard_twelfths.iter().sum::<u32>(), 84);
    }

    #[test]
    fn recovery_rejects_invalid_settlement_without_partially_updating_totals() {
        let mut c = Competition::new([1, 2, 3, 4], true);
        assert!(!c.settle([1, 0, 0, 0]));
        assert!(!c.settled);
        assert_eq!(c.totals, [0; 4]);
        c.totals = [0, i32::MAX, -i32::MAX, 0];
        let previous = c.totals;
        assert!(!c.settle([-1, 1, 0, 0]));
        assert_eq!(c.totals, previous);
        assert!(!c.settled);
    }

    #[test]
    fn tied_positions_share_points_without_rounding() {
        for (scores, ranks, points) in [
            ([3, 1, -1, -3], [1, 2, 3, 4], [48, 24, 12, 0]),
            ([2, 2, -2, -2], [1, 1, 3, 3], [36, 36, 6, 6]),
            ([1, 1, 1, -3], [1, 1, 1, 4], [28, 28, 28, 0]),
            ([0; 4], [1; 4], [21; 4]),
        ] {
            let mut c = Competition::new([1, 2, 3, 4], true);
            c.hand = 16;
            assert!(c.view().standard_twelfths.is_empty());
            c.settle(scores);
            let v = c.view();
            assert_eq!(v.ranks, ranks);
            assert_eq!(v.standard_twelfths, points);
        }
    }
}
