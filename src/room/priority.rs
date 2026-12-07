//! 所有响应方表态后，从放铳者的下家起按优先级和座次截胡。
use crate::proto::{ActionType, C2sAction};

pub(super) fn winning_claim(
    source: usize,
    claims: &[Option<C2sAction>; 4],
) -> Option<(usize, C2sAction)> {
    for kind in [
        ActionType::ActHu,
        ActionType::ActGangMing,
        ActionType::ActPeng,
        ActionType::ActChi,
    ] {
        for distance in 1..4 {
            let seat = (source + distance) % 4;
            if let Some(action) = claims[seat].filter(|c| c.r#type == kind as i32) {
                return Some((seat, action));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use ActionType::*;
    fn claim(kind: ActionType) -> Option<C2sAction> {
        Some(C2sAction {
            r#type: kind.into(),
            ..Default::default()
        })
    }
    #[test]
    fn hu_beats_melds_and_uses_clockwise_distance_across_seat_zero() {
        assert_eq!(
            winning_claim(2, &[claim(ActHu), claim(ActHu), None, claim(ActPeng)])
                .unwrap()
                .0,
            0
        );
        assert_eq!(
            winning_claim(3, &[claim(ActChi), claim(ActPeng), claim(ActHu), None])
                .unwrap()
                .0,
            2
        );
        assert_eq!(
            winning_claim(3, &[claim(ActChi), claim(ActPeng), None, None])
                .unwrap()
                .0,
            1
        );
        assert!(winning_claim(0, &[None, claim(ActPass), None, None]).is_none());
    }
}
