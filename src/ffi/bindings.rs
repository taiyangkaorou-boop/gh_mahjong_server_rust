use std::ffi::c_int;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct RawMeld {
    pub kind: u8,
    pub tile: u8,
    pub offer: u8,
}

#[repr(C)]
pub(super) struct RawHand {
    pub counts: [u8; 34],
    pub melds: [RawMeld; 4],
    pub meld_count: u8,
    pub last: u8,
    pub flowers: u8,
    pub prevailing: u8,
    pub seat_wind: u8,
    pub self_draw: u8,
    pub fourth_tile: u8,
    pub last_wall_tile: u8,
    pub kong: u8,
}

#[repr(C)]
pub(super) struct RawScore {
    pub total: i32,
    pub occurrences: [u8; 83],
    pub points: [u8; 83],
}

#[repr(C)]
#[derive(Default)]
pub(super) struct RawOptions {
    pub discard: u64,
    pub chi: u64,
    pub peng: u64,
    pub open_kong: u64,
    pub closed_kong: u64,
    pub added_kong: u64,
}

// SAFETY: C types, field order and array sizes follow cpp_engine/include/rule_engine.h.
unsafe extern "C" {
    pub(super) fn gbmj_score_hand(input: *const RawHand, out: *mut RawScore) -> c_int;
    pub(super) fn gbmj_waits(input: *const RawHand, out: *mut u64) -> c_int;
    pub(super) fn gbmj_meld_options(
        counts: *const u8,
        pungs: u64,
        offered: u8,
        may_chi: u8,
        out: *mut RawOptions,
    ) -> c_int;
}
