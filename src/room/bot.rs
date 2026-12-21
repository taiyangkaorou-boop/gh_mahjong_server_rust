//! 电脑玩家只接收与真人相同的本人快照。
use crate::{
    ffi::{HandContext, RuleError},
    proto::*,
    tile::Tile,
};
use ActionType::*;

fn junk(tile: Tile, hand: &[Tile], seat: u32, wind: u32) -> i32 {
    let n = hand.iter().filter(|&&t| t == tile).count();
    let x = tile.wire();
    if x >= 0x41 {
        let valuable = x >= 0x51 || u32::from(x) == wind || u32::from(x) == 0x41 + seat;
        return match (n >= 2, valuable) {
            (true, true) => -100,
            (true, false) => -20,
            (false, true) => 50,
            (false, false) => 100,
        };
    }
    if n >= 3 {
        return -80;
    }
    if n == 2 {
        return -40;
    }
    let neighbor = |d| {
        hand.iter()
            .any(|t| t.wire() >> 4 == x >> 4 && t.wire().abs_diff(x) == d)
    };
    if neighbor(1) {
        -30
    } else if neighbor(2) {
        10
    } else if matches!(x & 15, 1 | 9) {
        80
    } else {
        40
    }
}

pub(super) fn practice_action(view: &S2cGameSnapshot) -> Option<C2sAction> {
    if !view.awaiting_action {
        return None;
    }
    let actions = || {
        view.legal_actions
            .iter()
            .filter(|a| a.turn_id == view.turn_id)
    };
    for kind in [ActHu, ActGangAn, ActGangJia, ActGangMing, ActPeng, ActChi] {
        if let Some(action) = actions().find(|a| a.r#type == kind as i32) {
            return Some(*action);
        }
    }
    let mut discards = actions().filter(|a| a.r#type == ActDiscard as i32);
    discards
        .clone()
        .find(|a| a.tile == view.drawn_tile)
        .or_else(|| discards.next())
        .or_else(|| actions().find(|a| a.r#type == ActPass as i32))
        .copied()
}

#[cfg(test)]
mod practice_tests {
    use super::*;
    #[test]
    fn chooses_legal_claim_then_drawn_discard_or_pass() {
        let action = |kind, tile, turn_id| C2sAction {
            r#type: kind as i32,
            tile,
            turn_id,
            chi_mid: 18,
        };
        let mut view = S2cGameSnapshot {
            turn_id: 7,
            awaiting_action: true,
            drawn_tile: 19,
            legal_actions: vec![action(ActHu, 17, 6), action(ActPass, 0, 7)],
            ..Default::default()
        };
        for (kind, tile) in [
            (ActDiscard, 17),
            (ActDiscard, 19),
            (ActChi, 18),
            (ActPeng, 18),
            (ActGangMing, 18),
            (ActHu, 18),
        ] {
            let next = action(kind, tile, 7);
            view.legal_actions.push(next);
            assert_eq!(practice_action(&view), Some(next));
        }
        view.legal_actions.truncate(2);
        assert_eq!(practice_action(&view), Some(action(ActPass, 0, 7)));
        view.awaiting_action = false;
        assert_eq!(practice_action(&view), None);
    }
}

/// 简单档沿用测试桌策略；普通档按牌型取舍；困难档优先保证起和番并比较有效进张。
#[cfg(test)]
pub(super) fn choose(view: &S2cGameSnapshot, level: u32) -> Result<Option<C2sAction>, RuleError> {
    choose_with_min_fan(view, level, super::settings::DEFAULT_MIN_FAN)
}

pub(super) fn choose_with_min_fan(
    view: &S2cGameSnapshot,
    level: u32,
    min_fan: u32,
) -> Result<Option<C2sAction>, RuleError> {
    if !view.awaiting_action {
        return Ok(None);
    }
    if view.legal_actions.iter().any(|a| a.turn_id != view.turn_id) {
        return Err(RuleError::InvalidHand);
    }
    match level {
        0 | 1 => Ok(practice_action(view)),
        2 => decide(view, min_fan),
        3 => {
            if let Some(hu) = view.legal_actions.iter().find(|a| a.r#type == ActHu as i32) {
                return Ok(Some(*hu));
            }
            let hints = super::waits::hints_with_min_fan(view, min_fan)?;
            let mut best = None;
            for action in &view.legal_actions {
                // 已有达标听口时保留门清，避免一次无关的吃碰破坏起和番。
                let discard = match action.r#type() {
                    ActPass => 0,
                    ActDiscard => action.tile,
                    _ => continue,
                };
                let quality = hints
                    .iter()
                    .filter(|h| h.discard == discard)
                    .map(|h| h.remaining * (u32::from(h.self_draw) + 3 * u32::from(h.discard_win)))
                    .sum::<u32>();
                if quality > 0 && best.is_none_or(|(score, _)| quality > score) {
                    best = Some((quality, *action));
                }
            }
            if let Some((_, action)) = best {
                return Ok(Some(action));
            }
            decide(view, min_fan)
        }
        _ => Err(RuleError::InvalidHand),
    }
}

fn decide(view: &S2cGameSnapshot, min_fan: u32) -> Result<Option<C2sAction>, RuleError> {
    let find = |kind: ActionType| {
        view.legal_actions
            .iter()
            .find(|a| a.r#type == kind as i32)
            .copied()
    };
    let (hand, melds) = super::waits::own_hand(view)?;
    if let Some(hu) = find(ActHu) {
        // 沿用旧 AI 的保守报和策略：仅靠海底或绝张凑满八番时继续打。
        let self_draw = view.phase == 1;
        let win = Tile::try_from(if self_draw {
            view.drawn_tile
        } else {
            view.offered_tile
        })
        .map_err(|_| RuleError::InvalidHand)?;
        let mut standing = hand.clone();
        if self_draw {
            let pos = standing
                .iter()
                .position(|&t| t == win)
                .ok_or(RuleError::InvalidHand)?;
            standing.remove(pos);
        }
        let ctx = HandContext {
            standing: &standing,
            melds: &melds,
            flowers: &[],
            seat: view.seat as u8,
            prevailing: view.wind.saturating_sub(0x41) as u8,
            self_draw,
            fourth_tile: false,
            last_wall_tile: false,
            kong: view.kong_draw || view.phase == 3,
        };
        if ctx.score(win)?.can_win_with_min_fan(min_fan)
            && (self_draw || ctx.waits()?.contains(&win))
        {
            return Ok(Some(hu));
        }
    }
    for kind in [ActGangAn, ActGangJia, ActGangMing] {
        if let Some(a) = find(kind) {
            return Ok(Some(a));
        }
    }
    if find(ActPass).is_some() {
        let mut counts = [0u8; 34];
        for t in &hand {
            counts[(t.id() - 1) as usize] += 1;
        }
        let pairs = counts.iter().filter(|&&n| n >= 2).count();
        if pairs + melds.iter().filter(|m| m.kind != ActChi).count() >= 3
            && let Some(a) = find(ActPeng)
        {
            return Ok(Some(a));
        }
        for a in view
            .legal_actions
            .iter()
            .rev()
            .filter(|a| a.r#type == ActChi as i32)
        {
            if (a.chi_mid - 1..=a.chi_mid + 1).any(|x| {
                x != a.tile && view.hand.iter().filter(|&&v| u32::from(v) == x).count() == 1
            }) {
                return Ok(Some(*a));
            }
        }
        return Ok(find(ActPass));
    }
    let mut best = None;
    for action in view
        .legal_actions
        .iter()
        .filter(|a| a.r#type == ActDiscard as i32)
    {
        let tile = Tile::try_from(action.tile).map_err(|_| RuleError::InvalidHand)?;
        let mut standing = hand.clone();
        let pos = standing
            .iter()
            .position(|&t| t == tile)
            .ok_or(RuleError::InvalidHand)?;
        standing.remove(pos);
        let waits = HandContext {
            standing: &standing,
            melds: &melds,
            flowers: &[],
            seat: view.seat as u8,
            prevailing: view.wind.saturating_sub(0x41) as u8,
            self_draw: false,
            fourth_tile: false,
            last_wall_tile: false,
            kong: false,
        }
        .waits()?
        .len();
        let rank = (
            waits,
            if waits == 0 {
                junk(tile, &hand, view.seat, view.wind)
            } else {
                0
            },
        );
        if best.is_none_or(|(old, _)| rank > old) {
            best = Some((rank, *action));
        }
    }
    Ok(best.map(|(_, action)| action))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_bot_levels_finish_seeded_hands_using_only_live_legal_actions() {
        use crate::room::state_machine::Game;
        use rand::{SeedableRng, rngs::StdRng};
        use std::time::{Duration, Instant};
        for level in 1..=3 {
            for seed in [4, 21, 89, 127] {
                let now = Instant::now();
                let wall = Game::shuffled_wall(&mut StdRng::seed_from_u64(seed));
                let (mut game, _) =
                    Game::deal(wall, now, Duration::from_secs(10), Duration::ZERO).unwrap();
                for _ in 0..700 {
                    if game.settlement.is_some() {
                        break;
                    }
                    let seat = (0..4).find(|&s| game.awaiting(s)).unwrap();
                    let view = game.snapshot(seat, now).unwrap();
                    let decision = choose(&view, level).unwrap().unwrap();
                    assert_eq!(decision.turn_id, game.turn());
                    assert!(view.legal_actions.contains(&decision));
                    game.apply(seat, decision, now).unwrap();
                }
                let result = game.settlement.unwrap();
                assert_ne!(
                    result.hu_kind, 4,
                    "invalid bot win on level={level} seed={seed}"
                );
                assert_eq!(result.scores.iter().sum::<i32>(), 0);
            }
        }
    }

    #[test]
    fn strategies_reject_stale_actions_and_flower_tiles_in_the_concealed_hand() {
        let mut view = S2cGameSnapshot {
            hand: vec![
                0x61, 0x11, 0x12, 0x13, 0x15, 0x16, 0x17, 0x18, 0x19, 0x21, 0x22, 0x23, 0x24,
            ],
            seats: vec![GameSeatView::default(); 4],
            wind: 0x41,
            turn_id: 6,
            awaiting_action: true,
            legal_actions: vec![C2sAction {
                turn_id: 6,
                r#type: ActPass.into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(choose(&view, 2).is_err());
        view.hand[0] = 0x11;
        view.legal_actions[0].turn_id = 5;
        for level in [1, 2, 3] {
            assert!(choose(&view, level).is_err());
        }
    }
    #[test]
    fn levels_use_only_the_legal_options_and_keep_an_eight_fan_wait() {
        let action = |kind, tile| C2sAction {
            r#type: kind as i32,
            tile,
            ..Default::default()
        };
        let mut v = S2cGameSnapshot {
            turn_id: 0,
            seat: 1,
            wind: 0x41,
            seats: vec![GameSeatView::default(); 4],
            hand: vec![
                0x11, 0x12, 0x13, 0x11, 0x12, 0x13, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x41,
            ],
            legal_actions: vec![action(ActChi, 0x14), action(ActPass, 0)],
            awaiting_action: true,
            ..Default::default()
        };
        v.legal_actions[0].chi_mid = 0x15;
        assert_eq!(choose(&v, 1).unwrap(), Some(v.legal_actions[0]));
        assert!(v.legal_actions.contains(&choose(&v, 2).unwrap().unwrap()));
        assert_eq!(choose(&v, 3).unwrap(), Some(v.legal_actions[1]));
        assert!(choose(&v, 4).is_err());
        v.awaiting_action = false;
        assert_eq!(choose(&v, 3).unwrap(), None);
    }
    #[test]
    fn isolated_winds_precede_valuable_pairs_and_suited_neighbors() {
        let h = [0x41, 0x41, 0x42, 0x14, 0x15].map(|v| Tile::try_from(v).unwrap());
        assert!(junk(h[2], &h, 0, 0x41) > junk(h[3], &h, 0, 0x41));
        assert!(junk(h[3], &h, 0, 0x41) > junk(h[0], &h, 0, 0x41));
        assert!(junk(h[2], &h, 0, 0x42) < junk(h[2], &h, 0, 0x41));
    }

    #[test]
    fn bot_respects_custom_min_fan_and_no_flower_wall() {
        use crate::room::state_machine::{Game, GameRules};
        use rand::{SeedableRng, rngs::StdRng};
        use std::time::{Duration, Instant};

        let now = Instant::now();
        let wall = Game::shuffled_wall_with_flowers(&mut StdRng::seed_from_u64(55), false);
        let (mut game, _) = Game::deal_with_rules(
            wall,
            now,
            Duration::from_secs(20),
            Duration::ZERO,
            1,
            GameRules {
                min_fan: 1,
                has_flowers: false,
                is_false_hu_allowed: false,
            },
        )
        .unwrap();
        for _ in 0..600 {
            if game.settlement.is_some() {
                break;
            }
            let seat = (0..4).find(|&s| game.awaiting(s)).unwrap();
            let view = game.snapshot(seat, now).unwrap();
            let decision = choose_with_min_fan(&view, 3, 1).unwrap().unwrap();
            game.apply(seat, decision, now).unwrap();
        }
        assert!(game.settlement.is_some());
    }
}
