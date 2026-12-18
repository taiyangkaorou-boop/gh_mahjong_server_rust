//! 听口只依赖发给本人的快照，计算入口无法读取牌墙或其他玩家手牌。
use crate::{
    ffi::{HandContext, Meld, RuleError},
    proto::{ActionType, S2cGameSnapshot, WaitHint},
    tile::Tile,
};
use ActionType::*;

fn tile(b: u8) -> Result<Tile, RuleError> {
    let t = Tile::try_from(u32::from(b)).map_err(|_| RuleError::InvalidHand)?;
    // 花牌单独记录，不能作为 34 种普通牌的下标。
    if t.is_flower() {
        return Err(RuleError::InvalidHand);
    }
    Ok(t)
}

/// 拆出本人立牌和副露，供听口计算与电脑策略共享。
pub(super) fn own_hand(view: &S2cGameSnapshot) -> Result<(Vec<Tile>, Vec<Meld>), RuleError> {
    let own = view
        .seats
        .get(view.seat as usize)
        .ok_or(RuleError::InvalidHand)?;
    if view.seats.len() != 4
        || view.hand.len() > 14
        || own.melds.len() > 4
        || !(0x41..=0x44).contains(&view.wind)
    {
        return Err(RuleError::InvalidHand);
    }
    let hand = view
        .hand
        .iter()
        .copied()
        .map(tile)
        .collect::<Result<Vec<_>, _>>()?;
    let mut melds = Vec::new();
    for m in &own.melds {
        let meld = Meld {
            kind: ActionType::try_from(m.r#type).map_err(|_| RuleError::InvalidHand)?,
            tile: tile(*m.tiles.get(1).ok_or(RuleError::InvalidHand)?)?,
            offer: u8::try_from(m.offer).map_err(|_| RuleError::InvalidHand)?,
        };
        if !meld
            .tiles()?
            .iter()
            .map(|t| t.wire())
            .eq(m.tiles.iter().copied())
        {
            return Err(RuleError::InvalidHand);
        }
        melds.push(meld);
    }
    Ok((hand, melds))
}

/// 只报告常规条件下达到起和门槛的摸、和方式；海底、杠上等由实际窗口裁定。
pub(super) fn hints(view: &S2cGameSnapshot) -> Result<Vec<WaitHint>, RuleError> {
    let (hand, melds) = own_hand(view)?;
    let mut public = [0u8; 256];
    let mut known = [0u8; 256];
    let mut observe = |b: u8, visible: bool| -> Result<(), RuleError> {
        let i = usize::from(tile(b)?.wire());
        if known[i] >= 4 {
            return Err(RuleError::InvalidHand);
        }
        known[i] += 1;
        public[i] += u8::from(visible);
        Ok(())
    };
    for &b in &view.hand {
        observe(b, false)?;
    }
    for (s, seat) in view.seats.iter().enumerate() {
        for &b in &seat.discards {
            observe(b, true)?;
        }
        for m in &seat.melds {
            let concealed = m.r#type == ActGangAn as i32;
            if concealed && s != view.seat as usize {
                continue;
            }
            for &b in &m.tiles {
                observe(b, !concealed)?;
            }
        }
    }
    // 抢杠窗口中第四张已亮出，副露尚保留为碰。
    if view.phase == 3 && view.offered_tile != 0 {
        observe(
            u8::try_from(view.offered_tile).map_err(|_| RuleError::InvalidHand)?,
            true,
        )?;
    }
    let mut discards = match hand.len() + 3 * melds.len() {
        13 => vec![0],
        14 => view
            .legal_actions
            .iter()
            .filter(|a| a.r#type == ActDiscard as i32)
            .map(|a| a.tile)
            .collect(),
        _ => return Err(RuleError::InvalidHand),
    };
    discards.sort_unstable();
    discards.dedup();
    let mut out = Vec::new();
    for discard in discards {
        let mut standing = hand.clone();
        if discard != 0 {
            let i = standing
                .iter()
                .position(|x| u32::from(x.wire()) == discard)
                .ok_or(RuleError::InvalidHand)?;
            standing.remove(i);
        }
        let mut ctx = HandContext {
            standing: &standing,
            melds: &melds,
            flowers: &[],
            seat: view.seat as u8,
            prevailing: (view.wind - 0x41) as u8,
            self_draw: false,
            fourth_tile: false,
            last_wall_tile: false,
            kong: false,
        };
        for win in ctx.waits()? {
            let i = usize::from(win.wire());
            let remaining = 4u8.saturating_sub(known[i]);
            if remaining == 0 {
                continue;
            }
            let tile = u32::from(win.wire());
            ctx.fourth_tile =
                public[i] + u8::from(tile == discard) == 3 && !standing.contains(&win);
            ctx.self_draw = false;
            let discard_win = ctx.score(win)?.can_win();
            ctx.self_draw = true;
            let self_draw = ctx.score(win)?.can_win();
            if self_draw || discard_win {
                out.push(WaitHint {
                    discard,
                    tile,
                    remaining: remaining.into(),
                    self_draw,
                    discard_win,
                });
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{C2sAction, GameSeatView, MeldView};
    fn ready() -> S2cGameSnapshot {
        S2cGameSnapshot {
            seat: 1,
            wind: 0x41,
            seats: vec![GameSeatView::default(); 4],
            hand: vec![
                0x11, 0x12, 0x13, 0x11, 0x12, 0x13, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x41,
            ],
            ..Default::default()
        }
    }
    #[test]
    fn hints_reject_five_visible_copies_and_malformed_discard_values() {
        let mut view = ready();
        view.seats[2].discards = vec![0x41; 4];
        assert!(hints(&view).is_err());
        view.seats[2].discards = vec![0xff];
        assert!(hints(&view).is_err());
        view.seats[2].discards = vec![0x42; 256];
        assert!(hints(&view).is_err());
    }

    #[test]
    fn unseen_count_ignores_hidden_information_and_counts_a_discard_once() {
        let mut v = ready();
        v.seats[2].melds.push(MeldView {
            r#type: ActGangAn as i32,
            tiles: vec![],
            offer: 0,
        });
        assert_eq!(hints(&v).unwrap()[0].remaining, 3);
        v.seats[2].discards.push(0x41);
        v.hand.push(0x41);
        v.legal_actions = vec![
            C2sAction {
                r#type: ActDiscard as i32,
                tile: 0x41,
                ..Default::default()
            };
            2
        ];
        let waits = hints(&v).unwrap();
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0].discard, 0x41);
        assert_eq!(waits[0].remaining, 1);
        v.seats[2].discards.push(0x41);
        assert!(hints(&v).unwrap().is_empty());
    }
    #[test]
    fn flowers_do_not_lift_cheap_wait_above_minimum_and_bad_input_is_rejected() {
        let mut v = ready();
        v.hand = vec![
            0x11, 0x12, 0x13, 0x24, 0x25, 0x26, 0x36, 0x37, 0x38, 0x17, 0x18, 0x19, 0x42,
        ];
        v.seats[1].flowers = (0x61..=0x68).collect();
        assert!(hints(&v).unwrap().is_empty());
        v.hand.pop();
        assert!(hints(&v).is_err());
        assert!(hints(&S2cGameSnapshot::default()).is_err());
    }
}
