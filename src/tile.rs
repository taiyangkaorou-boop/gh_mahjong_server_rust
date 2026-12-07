//! 客户端使用花色和点数两个半字节，引擎使用连续编号 1 到 42。
use thiserror::Error;

/// 经过校验的协议牌值。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tile(u8);

/// 无效的协议牌值或引擎牌号。
#[derive(Debug, Error, PartialEq, Eq)]
#[error("invalid tile {0}")]
pub struct InvalidTile(pub u32);

impl TryFrom<u32> for Tile {
    type Error = InvalidTile;

    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        match raw {
            0x11..=0x19 | 0x21..=0x29 | 0x31..=0x39 | 0x41..=0x44 | 0x51..=0x53 | 0x61..=0x68 => {
                Ok(Self(raw as u8))
            }
            _ => Err(InvalidTile(raw)),
        }
    }
}

impl Tile {
    /// 返回发给旧版客户端的单字节编码。
    pub fn wire(self) -> u8 {
        self.0
    }

    /// 返回 C++ 引擎的连续牌号。
    pub fn id(self) -> u8 {
        const OFFSETS: [u8; 7] = [0, 0, 9, 18, 27, 31, 34];
        OFFSETS[(self.0 >> 4) as usize] + (self.0 & 15)
    }

    /// 从引擎牌号恢复协议牌值。
    pub fn from_id(id: u8) -> Result<Self, InvalidTile> {
        let raw = match id {
            1..=9 => 0x10 + id,
            10..=18 => 0x20 + id - 9,
            19..=27 => 0x30 + id - 18,
            28..=31 => 0x40 + id - 27,
            32..=34 => 0x50 + id - 31,
            35..=42 => 0x60 + id - 34,
            _ => return Err(InvalidTile(id.into())),
        };
        Ok(Self(raw))
    }

    /// 花牌须从尾部补牌。
    pub fn is_flower(self) -> bool {
        self.0 >> 4 == 6
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn all_42_tiles_round_trip_and_invalid_values_do_not_alias() {
        let valid: Vec<_> = (0..=255).filter_map(|n| Tile::try_from(n).ok()).collect();
        assert_eq!(valid.len(), 42);
        for (index, tile) in valid.into_iter().enumerate() {
            assert_eq!(tile.id(), (index + 1) as u8);
            assert_eq!(Tile::from_id(tile.id()), Ok(tile));
        }
        for n in [0, 0x10, 0x1a, 0x45, 0x54, 0x69, 0x111, u32::MAX] {
            assert_eq!(Tile::try_from(n), Err(InvalidTile(n)));
        }
        assert!(Tile::from_id(0).is_err());
        assert!(Tile::from_id(43).is_err());
    }
}
