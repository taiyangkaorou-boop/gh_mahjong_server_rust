//! 多个集成测试复用的公共辅助函数（按 Rust 官方建议放在 tests/common/mod.rs）。
use gh_mahjong_server_rust::{
    ffi::{HandContext, Meld},
    proto::{C2sRoomCreate, Cmd, Code, Envelope},
    room::state_machine::Game,
    tile::Tile,
};
use prost::Message;
use rand::{SeedableRng, rngs::StdRng};

/// 经由完整的 Protobuf `Envelope` 编码与解码往返解析建房请求。
pub fn round_trip_create(req: &C2sRoomCreate) -> C2sRoomCreate {
    let bytes = Envelope::with_body(1, Cmd::C2sRoomCreate, Code::Ok, req).encode_to_vec();
    Envelope::decode(bytes.as_slice())
        .unwrap()
        .decode_body::<C2sRoomCreate>()
        .unwrap()
}

/// 生成确定性种子的带花/无花牌墙。
pub fn seeded_wall(seed: u64, has_flowers: bool) -> Vec<Tile> {
    Game::shuffled_wall_with_flowers(&mut StdRng::seed_from_u64(seed), has_flowers)
}

/// 返回一个常规非花仅 6 番（低于标准 8 番起和）、带 8 张花牌（总番 14）的低番和型。
#[allow(dead_code)]
pub fn low_fan_6_hand() -> (Vec<Tile>, Vec<Meld>, Vec<Tile>, Tile) {
    let standing = [29, 29, 29, 1, 2, 3, 10, 11, 12, 23, 24, 25, 7]
        .into_iter()
        .map(|id| Tile::from_id(id).unwrap())
        .collect();
    let flowers = (35..=42).map(|id| Tile::from_id(id).unwrap()).collect();
    let win = Tile::from_id(7).unwrap();
    let _ = HandContext {
        standing: &[],
        melds: &[],
        flowers: &[],
        seat: 0,
        prevailing: 0,
        self_draw: false,
        fourth_tile: false,
        last_wall_tile: false,
        kong: false,
    };
    (standing, Vec::new(), flowers, win)
}
