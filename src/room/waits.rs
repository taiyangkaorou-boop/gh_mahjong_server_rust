//! 听口只依赖发给本人的快照，计算入口无法读取牌墙或其他玩家手牌。
use crate::{
    ffi::{HandContext, Meld, RuleError},
    proto::{ActionType, ClaimHint, DiscardHint, S2cGameSnapshot, WaitHint},
    tile::Tile,
};
use ActionType::*;
use std::collections::HashMap;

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

/// 已经过 `waits()` 初筛且尚有未见张的听口候选，可独立移出异步线程做算番复核。
pub(super) struct WaitBatch {
    melds: Vec<Meld>,
    seat: u8,
    prevailing: u8,
    min_fan: u32,
    public: [u8; 256],
    known: [u8; 256],
    entries: Vec<(u32, Vec<Tile>, Vec<Tile>)>,
}

impl WaitBatch {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 仅执行轻量初筛与未见张过滤；非听牌局面直接返回空批次，无需切换阻塞线程。
#[cfg(test)]
pub(super) fn collect_candidates(view: &S2cGameSnapshot) -> Result<WaitBatch, RuleError> {
    collect_candidates_with_min_fan(view, super::settings::DEFAULT_MIN_FAN)
}

pub(super) fn collect_candidates_with_min_fan(
    view: &S2cGameSnapshot,
    min_fan: u32,
) -> Result<WaitBatch, RuleError> {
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
    let prevailing = (view.wind - 0x41) as u8;
    let seat = view.seat as u8;
    let mut entries = Vec::new();
    for discard in discards {
        let mut standing = hand.clone();
        if discard != 0 {
            let i = standing
                .iter()
                .position(|x| u32::from(x.wire()) == discard)
                .ok_or(RuleError::InvalidHand)?;
            standing.remove(i);
        }
        let ctx = HandContext {
            standing: &standing,
            melds: &melds,
            flowers: &[],
            seat,
            prevailing,
            self_draw: false,
            fourth_tile: false,
            last_wall_tile: false,
            kong: false,
        };
        let waits: Vec<Tile> = ctx
            .waits()?
            .into_iter()
            .filter(|win| 4u8.saturating_sub(known[usize::from(win.wire())]) > 0)
            .collect();
        if !waits.is_empty() {
            entries.push((discard, standing, waits));
        }
    }
    Ok(WaitBatch {
        melds,
        seat,
        prevailing,
        min_fan,
        public,
        known,
        entries,
    })
}

#[allow(clippy::too_many_arguments)]
fn score_wait_entries(
    melds: &[Meld],
    seat: u8,
    prevailing: u8,
    min_fan: u32,
    public: &[u8; 256],
    known: &[u8; 256],
    entries: Vec<(u32, Vec<Tile>, Vec<Tile>)>,
    include_below_min: bool,
) -> Result<Vec<WaitHint>, RuleError> {
    let mut out = Vec::new();
    for (discard, standing, waits) in entries {
        let mut ctx = HandContext {
            standing: &standing,
            melds,
            flowers: &[],
            seat,
            prevailing,
            self_draw: false,
            fourth_tile: false,
            last_wall_tile: false,
            kong: false,
        };
        for win in waits {
            let i = usize::from(win.wire());
            let remaining = 4u8.saturating_sub(known[i]);
            if remaining == 0 {
                continue;
            }
            let tile = u32::from(win.wire());
            ctx.fourth_tile =
                public[i] + u8::from(tile == discard) == 3 && !standing.contains(&win);
            ctx.self_draw = false;
            let discard_score = ctx.score(win)?;
            let discard_fan = discard_score.non_flower_fan();
            let discard_win = discard_score.can_win_with_min_fan(min_fan);
            ctx.self_draw = true;
            let self_draw_score = ctx.score(win)?;
            let self_draw_fan = self_draw_score.non_flower_fan();
            let self_draw = self_draw_score.can_win_with_min_fan(min_fan);
            if include_below_min || self_draw || discard_win {
                out.push(WaitHint {
                    discard,
                    tile,
                    remaining: remaining.into(),
                    self_draw,
                    discard_win,
                    discard_fan,
                    self_draw_fan,
                });
            }
        }
    }
    Ok(out)
}

/// 对候选听口做完整的起和番算番验证（仅返回达标听口，供 bot 与既有接口复用）。
pub(super) fn score_candidates(batch: WaitBatch) -> Result<Vec<WaitHint>, RuleError> {
    score_wait_entries(
        &batch.melds,
        batch.seat,
        batch.prevailing,
        batch.min_fan,
        &batch.public,
        &batch.known,
        batch.entries,
        false,
    )
}

struct ClaimBatch {
    action_type: i32,
    tile: u32,
    chi_mid: u32,
    waits: WaitBatch,
}

const TERMINAL_HONORS: [usize; 13] = [0, 8, 9, 17, 18, 26, 27, 28, 29, 30, 31, 32, 33];
const SUIT_PERMS: [[usize; 3]; 6] = [
    [0, 1, 2], [0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0],
];
const MAX_TENPAI_EVALS: usize = 160;

fn suit_patterns(counts: &[u8; 34], offset: usize, max_m: usize) -> Vec<i32> {
    let mut best = vec![-1i32; max_m + 1];
    let mut work = [0u8; 9];
    work.copy_from_slice(&counts[offset..offset + 9]);
    fn dfs(work: &mut [u8; 9], mut pos: usize, m: usize, t: usize, max_m: usize, best: &mut [i32]) {
        while pos < 9 && work[pos] == 0 {
            pos += 1;
        }
        if pos >= 9 {
            let cm = m.min(max_m);
            let ct = t.min(max_m - cm) as i32;
            if ct > best[cm] {
                best[cm] = ct;
            }
            return;
        }
        let c = work[pos];
        if c >= 3 {
            work[pos] -= 3;
            dfs(work, pos, m + 1, t, max_m, best);
            work[pos] += 3;
        }
        if pos <= 6 && work[pos + 1] > 0 && work[pos + 2] > 0 {
            work[pos] -= 1;
            work[pos + 1] -= 1;
            work[pos + 2] -= 1;
            dfs(work, pos, m + 1, t, max_m, best);
            work[pos] += 1;
            work[pos + 1] += 1;
            work[pos + 2] += 1;
        }
        if c >= 2 && m + t < max_m {
            work[pos] -= 2;
            dfs(work, pos, m, t + 1, max_m, best);
            work[pos] += 2;
        }
        if pos <= 7 && work[pos + 1] > 0 && m + t < max_m {
            work[pos] -= 1;
            work[pos + 1] -= 1;
            dfs(work, pos, m, t + 1, max_m, best);
            work[pos] += 1;
            work[pos + 1] += 1;
        }
        if pos <= 6 && work[pos + 2] > 0 && m + t < max_m {
            work[pos] -= 1;
            work[pos + 2] -= 1;
            dfs(work, pos, m, t + 1, max_m, best);
            work[pos] += 1;
            work[pos + 2] += 1;
        }
        work[pos] -= 1;
        dfs(work, pos, m, t, max_m, best);
        work[pos] += 1;
    }
    dfs(&mut work, 0, 0, 0, max_m, &mut best);
    best
}

fn standard_shanten_no_pair(counts: &[u8; 34], need: usize) -> i32 {
    let mut hon_m = 0usize;
    let mut hon_t = 0usize;
    for &c in &counts[27..34] {
        if c >= 3 {
            hon_m += 1;
        } else if c == 2 {
            hon_t += 1;
        }
    }
    let p0 = suit_patterns(counts, 0, need);
    let p1 = suit_patterns(counts, 9, need);
    let p2 = suit_patterns(counts, 18, need);
    let mut best = (2 * need) as i32;
    for (m0, &t0) in p0.iter().enumerate() {
        if t0 < 0 {
            continue;
        }
        for (m1, &t1) in p1.iter().enumerate().take(need - m0 + 1) {
            if t1 < 0 {
                continue;
            }
            for (m2, &t2) in p2.iter().enumerate().take(need - m0 - m1 + 1) {
                if t2 < 0 {
                    continue;
                }
                let m = (m0 + m1 + m2 + hon_m).min(need);
                let t = (t0 as usize + t1 as usize + t2 as usize + hon_t).min(need - m);
                let s = (2 * (need - m)) as i32 - t as i32;
                if s < best {
                    best = s;
                }
            }
        }
    }
    best
}

fn standard_shanten(counts: &mut [u8; 34], meld_count: usize) -> i32 {
    if meld_count >= 4 {
        return if counts.iter().any(|&c| c >= 2) { -1 } else { 0 };
    }
    let need = 4 - meld_count;
    let mut best = standard_shanten_no_pair(counts, need);
    for i in 0..34 {
        if counts[i] >= 2 {
            counts[i] -= 2;
            let s = standard_shanten_no_pair(counts, need) - 1;
            counts[i] += 2;
            if s < best {
                best = s;
            }
        }
    }
    best
}

fn calc_shanten(counts: &[u8; 34], meld_count: usize) -> i32 {
    let mut work = *counts;
    let mut best = standard_shanten(&mut work, meld_count);
    if meld_count == 0 {
        let pairs: i32 = work.iter().map(|&c| (c / 2) as i32).sum();
        best = best.min(6 - pairs);
        let unique = TERMINAL_HONORS.iter().filter(|&&i| work[i] >= 1).count() as i32;
        let has_pair = i32::from(TERMINAL_HONORS.iter().any(|&i| work[i] >= 2));
        best = best.min(13 - unique - has_pair);
        let honors = work[27..34].iter().filter(|&&c| c >= 1).count() as i32;
        for [s1, s2, s3] in SUIT_PERMS {
            let mut suited = 0i32;
            for r in [0, 3, 6] {
                suited += i32::from(work[s1 * 9 + r] >= 1);
            }
            for r in [1, 4, 7] {
                suited += i32::from(work[s2 * 9 + r] >= 1);
            }
            for r in [2, 5, 8] {
                suited += i32::from(work[s3 * 9 + r] >= 1);
            }
            best = best.min(13 - (honors + suited));
        }
    }
    if meld_count <= 1 {
        for [s1, s2, s3] in SUIT_PERMS {
            let mut removed = Vec::with_capacity(9);
            for (s, rs) in [(s1, [0, 3, 6]), (s2, [1, 4, 7]), (s3, [2, 5, 8])] {
                for r in rs {
                    let idx = s * 9 + r;
                    if work[idx] >= 1 {
                        work[idx] -= 1;
                        removed.push(idx);
                    }
                }
            }
            let s = (9 - removed.len() as i32) + standard_shanten(&mut work, meld_count + 3);
            for idx in removed {
                work[idx] += 1;
            }
            best = best.min(s);
        }
    }
    best
}

fn counts_to_tiles(counts: &[u8; 34]) -> Vec<Tile> {
    let mut out = Vec::with_capacity(14);
    for (idx, &n) in counts.iter().enumerate() {
        if let Ok(t) = Tile::from_id((idx + 1) as u8) {
            out.extend(std::iter::repeat_n(t, n.into()));
        }
    }
    out
}

struct OneShantenBatch {
    melds: Vec<Meld>,
    seat: u8,
    prevailing: u8,
    min_fan: u32,
    public: [u8; 256],
    known: [u8; 256],
    targets: Vec<(u32, [u8; 34])>,
}

/// 非排位房间快照使用的完整决策批次（含不足 8 番的听口、吃/碰/杠模拟听口及 1 向听 8 番校验）。
pub(super) struct AdviceBatch {
    waits: WaitBatch,
    claims: Vec<ClaimBatch>,
    one_shanten: Option<OneShantenBatch>,
}

impl AdviceBatch {
    pub(super) fn is_empty(&self) -> bool {
        self.waits.is_empty() && self.claims.is_empty() && self.one_shanten.is_none()
    }
}

type WaitEntry = (u32, Vec<Tile>, Vec<Tile>);
pub(super) type AdviceResult = (Vec<WaitHint>, Vec<ClaimHint>, Vec<DiscardHint>);

fn collect_entries_for_state(
    standing_all: &[Tile],
    melds: &[Meld],
    seat: u8,
    prevailing: u8,
    known: &[u8; 256],
    check_discards: bool,
) -> Result<Vec<WaitEntry>, RuleError> {
    let mut discards = if check_discards {
        let mut d: Vec<u32> = standing_all.iter().map(|t| u32::from(t.wire())).collect();
        d.sort_unstable();
        d.dedup();
        d
    } else {
        vec![0]
    };
    if !check_discards && standing_all.len() + 3 * melds.len() != 13 {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for discard in discards.drain(..) {
        let mut standing = standing_all.to_vec();
        if discard != 0 {
            let pos = standing
                .iter()
                .position(|x| u32::from(x.wire()) == discard)
                .ok_or(RuleError::InvalidHand)?;
            standing.remove(pos);
        }
        if standing.len() + 3 * melds.len() != 13 {
            continue;
        }
        let ctx = HandContext {
            standing: &standing,
            melds,
            flowers: &[],
            seat,
            prevailing,
            self_draw: false,
            fourth_tile: false,
            last_wall_tile: false,
            kong: false,
        };
        let waits: Vec<Tile> = ctx
            .waits()?
            .into_iter()
            .filter(|win| 4u8.saturating_sub(known[usize::from(win.wire())]) > 0)
            .collect();
        if !waits.is_empty() {
            entries.push((discard, standing, waits));
        }
    }
    Ok(entries)
}

/// 收集非排位房间的当前听口与合法吃/碰/杠模拟听口候选。
#[cfg(test)]
pub(super) fn collect_advice(view: &S2cGameSnapshot) -> Result<AdviceBatch, RuleError> {
    collect_advice_with_min_fan(view, super::settings::DEFAULT_MIN_FAN)
}

pub(super) fn collect_advice_with_min_fan(
    view: &S2cGameSnapshot,
    min_fan: u32,
) -> Result<AdviceBatch, RuleError> {
    let waits = collect_candidates_with_min_fan(view, min_fan)?;
    let (hand, base_melds) = own_hand(view)?;
    let seat = view.seat as u8;
    let prevailing = (view.wind - 0x41) as u8;
    let mut claims = Vec::new();
    for action in &view.legal_actions {
        let Ok(kind) = ActionType::try_from(action.r#type) else {
            continue;
        };
        if !matches!(
            kind,
            ActChi | ActPeng | ActGangMing | ActGangAn | ActGangJia
        ) {
            continue;
        }
        let mut standing = hand.clone();
        let mut melds = base_melds.clone();
        let mut public = waits.public;
        let known = waits.known;
        let remove_one = |s: &mut Vec<Tile>, t: Tile| -> Result<(), RuleError> {
            let pos = s
                .iter()
                .position(|&x| x == t)
                .ok_or(RuleError::InvalidHand)?;
            s.remove(pos);
            Ok(())
        };
        let check_discards = match kind {
            ActChi => {
                let offered = Tile::try_from(view.offered_tile).map_err(|_| RuleError::InvalidHand)?;
                let mid = Tile::try_from(action.chi_mid).map_err(|_| RuleError::InvalidHand)?;
                let offer = (i16::from(offered.wire()) - i16::from(mid.wire()) + 2) as u8;
                let meld = Meld {
                    kind: ActChi,
                    tile: mid,
                    offer,
                };
                for t in meld.tiles()? {
                    if t != offered {
                        remove_one(&mut standing, t)?;
                        public[usize::from(t.wire())] = public[usize::from(t.wire())].saturating_add(1);
                    }
                }
                melds.push(meld);
                true
            }
            ActPeng => {
                let offered = Tile::try_from(view.offered_tile).map_err(|_| RuleError::InvalidHand)?;
                let offer = ((view.seat + 4 - view.current) % 4) as u8;
                for _ in 0..2 {
                    remove_one(&mut standing, offered)?;
                    public[usize::from(offered.wire())] =
                        public[usize::from(offered.wire())].saturating_add(1);
                }
                melds.push(Meld {
                    kind: ActPeng,
                    tile: offered,
                    offer,
                });
                true
            }
            ActGangMing => {
                let offered = Tile::try_from(view.offered_tile).map_err(|_| RuleError::InvalidHand)?;
                let offer = ((view.seat + 4 - view.current) % 4) as u8;
                for _ in 0..3 {
                    remove_one(&mut standing, offered)?;
                    public[usize::from(offered.wire())] =
                        public[usize::from(offered.wire())].saturating_add(1);
                }
                melds.push(Meld {
                    kind: ActGangMing,
                    tile: offered,
                    offer,
                });
                false
            }
            ActGangAn => {
                let t = Tile::try_from(action.tile).map_err(|_| RuleError::InvalidHand)?;
                for _ in 0..4 {
                    remove_one(&mut standing, t)?;
                }
                melds.push(Meld {
                    kind: ActGangAn,
                    tile: t,
                    offer: 0,
                });
                false
            }
            ActGangJia => {
                let t = Tile::try_from(action.tile).map_err(|_| RuleError::InvalidHand)?;
                remove_one(&mut standing, t)?;
                public[usize::from(t.wire())] = public[usize::from(t.wire())].saturating_add(1);
                let Some(meld) = melds.iter_mut().find(|m| m.kind == ActPeng && m.tile == t) else {
                    continue;
                };
                meld.kind = ActGangJia;
                meld.offer += 4;
                false
            }
            _ => continue,
        };
        let entries =
            collect_entries_for_state(&standing, &melds, seat, prevailing, &known, check_discards)?;
        if !entries.is_empty() {
            claims.push(ClaimBatch {
                action_type: action.r#type,
                tile: action.tile,
                chi_mid: action.chi_mid,
                waits: WaitBatch {
                    melds,
                    seat,
                    prevailing,
                    min_fan,
                    public,
                    known,
                    entries,
                },
            });
        }
    }
    let mut one_shanten = None;
    let total_tiles = hand.len() + 3 * base_melds.len();
    if waits.is_empty() && matches!(total_tiles, 13 | 14) {
        let mut counts = [0u8; 34];
        for t in &hand {
            counts[usize::from(t.id() - 1)] += 1;
        }
        let mut targets = Vec::new();
        if total_tiles == 13 {
            if calc_shanten(&counts, base_melds.len()) == 1 {
                targets.push((0, counts));
            }
        } else {
            let mut discards: Vec<u32> = view
                .legal_actions
                .iter()
                .filter(|a| a.r#type == ActDiscard as i32 && a.tile != 0)
                .map(|a| a.tile)
                .collect();
            if discards.is_empty() {
                discards = hand.iter().map(|t| u32::from(t.wire())).collect();
            }
            discards.sort_unstable();
            discards.dedup();
            let mut min_shanten = i32::MAX;
            let mut evaluated = Vec::new();
            for d in discards {
                let Ok(t) = Tile::try_from(d) else {
                    continue;
                };
                let idx = usize::from(t.id() - 1);
                if counts[idx] == 0 {
                    continue;
                }
                counts[idx] -= 1;
                let s = calc_shanten(&counts, base_melds.len());
                if s <= min_shanten {
                    if s < min_shanten {
                        min_shanten = s;
                        evaluated.clear();
                    }
                    evaluated.push((d, counts));
                }
                counts[idx] += 1;
            }
            if min_shanten == 1 {
                targets = evaluated;
            }
        }
        if !targets.is_empty() {
            one_shanten = Some(OneShantenBatch {
                melds: base_melds,
                seat,
                prevailing,
                min_fan,
                public: waits.public,
                known: waits.known,
                targets,
            });
        }
    }
    Ok(AdviceBatch {
        waits,
        claims,
        one_shanten,
    })
}

fn eval_one_shanten_targets(os: OneShantenBatch) -> Result<Vec<DiscardHint>, RuleError> {
    let mut known34 = [0u8; 34];
    for (idx, slot) in known34.iter_mut().enumerate() {
        if let Ok(t) = Tile::from_id((idx + 1) as u8) {
            *slot = os.known[usize::from(t.wire())];
        }
    }
    let mut tenpai_cache: HashMap<[u8; 34], (bool, u32)> = HashMap::new();
    let mut eval_count = 0usize;
    let meld_count = os.melds.len();
    let mut hints = Vec::with_capacity(os.targets.len());

    for (discard, counts13) in os.targets {
        let mut ukeire = 0u32;
        let mut qualifying_ukeire = 0u32;
        let mut max_fan = 0u32;
        for draw_idx in 0..34 {
            let rem = 4u8.saturating_sub(known34[draw_idx]);
            if rem == 0 || counts13[draw_idx] >= 4 {
                continue;
            }
            let mut counts14 = counts13;
            counts14[draw_idx] += 1;
            if calc_shanten(&counts14, meld_count) > 0 {
                continue;
            }
            ukeire += u32::from(rem);
            let mut qualifies = false;
            let mut best_draw_fan = 0u32;
            let mut known_after_draw = os.known;
            if let Ok(draw_tile) = Tile::from_id((draw_idx + 1) as u8) {
                let w = usize::from(draw_tile.wire());
                known_after_draw[w] = known_after_draw[w].saturating_add(1);
            }
            for d2_idx in 0..34 {
                if counts14[d2_idx] == 0 {
                    continue;
                }
                let mut counts_after = counts14;
                counts_after[d2_idx] -= 1;
                if calc_shanten(&counts_after, meld_count) != 0 {
                    continue;
                }
                let (has_8, fan) = if let Some(&cached) = tenpai_cache.get(&counts_after) {
                    cached
                } else if eval_count >= MAX_TENPAI_EVALS {
                    (false, 0)
                } else {
                    eval_count += 1;
                    let standing = counts_to_tiles(&counts_after);
                    let mut ctx = HandContext {
                        standing: &standing,
                        melds: &os.melds,
                        flowers: &[],
                        seat: os.seat,
                        prevailing: os.prevailing,
                        self_draw: false,
                        fourth_tile: false,
                        last_wall_tile: false,
                        kong: false,
                    };
                    let mut ok8 = false;
                    let mut top_fan = 0u32;
                    for win in ctx.waits()? {
                        let wi = usize::from(win.wire());
                        if 4u8.saturating_sub(known_after_draw[wi]) == 0 {
                            continue;
                        }
                        ctx.fourth_tile = os.public[wi] == 3 && !standing.contains(&win);
                        ctx.self_draw = false;
                        let ds = ctx.score(win)?;
                        let df = ds.non_flower_fan();
                        let dw = ds.can_win_with_min_fan(os.min_fan);
                        ctx.self_draw = true;
                        let ss = ctx.score(win)?;
                        let sf = ss.non_flower_fan();
                        let sw = ss.can_win_with_min_fan(os.min_fan);
                        top_fan = top_fan.max(df).max(sf);
                        if dw || sw {
                            ok8 = true;
                        }
                    }
                    tenpai_cache.insert(counts_after, (ok8, top_fan));
                    (ok8, top_fan)
                };
                if has_8 {
                    qualifies = true;
                }
                best_draw_fan = best_draw_fan.max(fan);
            }
            if qualifies {
                qualifying_ukeire += u32::from(rem);
            }
            max_fan = max_fan.max(best_draw_fan);
        }
        hints.push(DiscardHint {
            discard,
            shanten: 1,
            ukeire,
            qualifying_ukeire,
            max_fan,
            verified_8fan: true,
        });
    }
    hints.sort_by(|a, b| {
        b.qualifying_ukeire
            .cmp(&a.qualifying_ukeire)
            .then_with(|| b.ukeire.cmp(&a.ukeire))
            .then_with(|| b.max_fan.cmp(&a.max_fan))
    });
    Ok(hints)
}

/// 计算完整非花番数（含不足 8 番听口）、各吃/碰/杠模拟听口及 1 向听 8 番校验。
pub(super) fn score_advice(batch: AdviceBatch) -> Result<AdviceResult, RuleError> {
    let wait_hints = score_wait_entries(
        &batch.waits.melds,
        batch.waits.seat,
        batch.waits.prevailing,
        batch.waits.min_fan,
        &batch.waits.public,
        &batch.waits.known,
        batch.waits.entries,
        true,
    )?;
    let mut claim_hints = Vec::with_capacity(batch.claims.len());
    for claim in batch.claims {
        let waits = score_wait_entries(
            &claim.waits.melds,
            claim.waits.seat,
            claim.waits.prevailing,
            claim.waits.min_fan,
            &claim.waits.public,
            &claim.waits.known,
            claim.waits.entries,
            true,
        )?;
        claim_hints.push(ClaimHint {
            r#type: claim.action_type,
            tile: claim.tile,
            chi_mid: claim.chi_mid,
            waits,
        });
    }
    let discard_hints = match batch.one_shanten {
        Some(os) => eval_one_shanten_targets(os)?,
        None => Vec::new(),
    };
    Ok((wait_hints, claim_hints, discard_hints))
}

/// 只报告常规条件下达到指定起和门槛的摸、和方式；海底、杠上等由实际窗口裁定。
pub(super) fn hints_with_min_fan(
    view: &S2cGameSnapshot,
    min_fan: u32,
) -> Result<Vec<WaitHint>, RuleError> {
    score_candidates(collect_candidates_with_min_fan(view, min_fan)?)
}

/// 只报告常规条件下达到起和门槛的摸、和方式；海底、杠上等由实际窗口裁定。
#[cfg(test)]
pub(super) fn hints(view: &S2cGameSnapshot) -> Result<Vec<WaitHint>, RuleError> {
    hints_with_min_fan(view, super::settings::DEFAULT_MIN_FAN)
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
    #[test]
    fn two_stage_candidates_skip_non_tenpai_and_match_hints() {
        let mut non_tenpai = ready();
        non_tenpai.hand = vec![
            0x11, 0x11, 0x13, 0x15, 0x17, 0x22, 0x24, 0x26, 0x31, 0x33, 0x35, 0x41, 0x42,
        ];
        assert!(collect_candidates(&non_tenpai).unwrap().is_empty());
        let mut tenpai = ready();
        assert!(!collect_candidates(&tenpai).unwrap().is_empty());
        assert_eq!(
            score_candidates(collect_candidates(&tenpai).unwrap()).unwrap(),
            hints(&tenpai).unwrap()
        );
        tenpai.hand.push(0x41);
        tenpai.legal_actions = vec![C2sAction {
            r#type: ActDiscard as i32,
            tile: 0x41,
            ..Default::default()
        }];
        let batch = collect_candidates(&tenpai).unwrap();
        assert!(!batch.is_empty());
        assert_eq!(score_candidates(batch).unwrap(), hints(&tenpai).unwrap());
    }

    #[test]
    fn advice_reports_exact_fans_cheap_waits_and_claim_tenpai() {
        let mut cheap = ready();
        cheap.hand = vec![
            0x11, 0x12, 0x13, 0x24, 0x25, 0x26, 0x36, 0x37, 0x38, 0x17, 0x18, 0x19, 0x42,
        ];
        cheap.seats[1].flowers = (0x61..=0x68).collect();
        assert!(hints(&cheap).unwrap().is_empty());
        let (wait_hints, claim_hints, _) = score_advice(collect_advice(&cheap).unwrap()).unwrap();
        assert!(claim_hints.is_empty());
        let east_wait = wait_hints.iter().find(|w| w.tile == 0x42).unwrap();
        assert!(!east_wait.discard_win && !east_wait.self_draw);
        assert!(east_wait.discard_fan < 8 && east_wait.self_draw_fan < 8);

        let tenpai = ready();
        let high_hints = hints(&tenpai).unwrap();
        assert!(!high_hints.is_empty());
        assert!(high_hints[0].discard_fan >= 8 || high_hints[0].self_draw_fan >= 8);

        let mut claim_view = S2cGameSnapshot {
            seat: 1,
            current: 0,
            phase: 2,
            wind: 0x41,
            offered_tile: 0x52,
            seats: vec![GameSeatView::default(); 4],
            hand: vec![
                0x11, 0x12, 0x13, 0x11, 0x12, 0x13, 0x11, 0x12, 0x13, 0x52, 0x52, 0x41, 0x41,
            ],
            legal_actions: vec![C2sAction {
                r#type: ActPeng as i32,
                tile: 0x52,
                ..Default::default()
            }],
            ..Default::default()
        };
        claim_view.seats[0].discards.push(0x52);
        let (_, claims, _) = score_advice(collect_advice(&claim_view).unwrap()).unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].r#type, ActPeng as i32);
        assert!(claims[0].waits.iter().any(|w| w.tile == 0x41 && w.discard_win));
    }

    #[test]
    fn one_shanten_advice_distinguishes_8fan_qualifying_ukeire() {
        // 14 张一向听：清一色万字路线 + 一张无关客风西（0x43）
        let view = S2cGameSnapshot {
            seat: 0,
            current: 0,
            phase: 1,
            wind: 0x41,
            seats: vec![GameSeatView::default(); 4],
            hand: vec![
                0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x18, 0x18, 0x12, 0x12, 0x15, 0x17, 0x19, 0x43,
            ],
            legal_actions: vec![
                C2sAction {
                    r#type: ActDiscard as i32,
                    tile: 0x43,
                    ..Default::default()
                },
                C2sAction {
                    r#type: ActDiscard as i32,
                    tile: 0x11,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let (wait_hints, _, discard_hints) = score_advice(collect_advice(&view).unwrap()).unwrap();
        assert!(wait_hints.is_empty());
        assert!(!discard_hints.is_empty());
        let top = &discard_hints[0];
        assert_eq!(top.discard, 0x43);
        assert_eq!(top.shanten, 1);
        assert!(top.verified_8fan);
        assert!(top.ukeire > 0);
        assert!(top.qualifying_ukeire > 0);
        assert!(top.max_fan >= 8);
    }

    #[test]
    fn hints_respect_custom_min_fan_threshold() {
        let mut cheap = ready();
        cheap.hand = vec![
            0x11, 0x12, 0x13, 0x24, 0x25, 0x26, 0x36, 0x37, 0x38, 0x17, 0x18, 0x19, 0x42,
        ];
        assert!(hints(&cheap).unwrap().is_empty());
        let low = hints_with_min_fan(&cheap, 1).unwrap();
        assert!(low.iter().any(|w| w.tile == 0x42 && w.self_draw));
    }
}
