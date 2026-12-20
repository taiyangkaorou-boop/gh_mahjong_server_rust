//! 紧凑二进制编码，消除 JSONB 中字节数组膨胀，同时兼容读取旧版 JSON 待办。
use super::{MatchRecord, ReplayFrame, journal::conflict};
use prost::encoding::{decode_varint, encode_varint};

const VERSION: u8 = 1;
const MAX_FRAMES: usize = 100_000;
const MAX_BYTES: usize = 16 * 1024 * 1024;

fn take<'a>(input: &mut &'a [u8], len: usize) -> Result<&'a [u8], sqlx::Error> {
    if len > input.len() {
        return Err(conflict());
    }
    let (head, tail) = input.split_at(len);
    *input = tail;
    Ok(head)
}

fn take_varint(input: &mut &[u8]) -> Result<u64, sqlx::Error> {
    decode_varint(input).map_err(|_| conflict())
}

fn take_len(input: &mut &[u8], limit: usize) -> Result<usize, sqlx::Error> {
    let n = usize::try_from(take_varint(input)?).map_err(|_| conflict())?;
    if n > limit || n > input.len() {
        return Err(conflict());
    }
    Ok(n)
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    encode_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

fn take_i32(input: &mut &[u8]) -> Result<i32, sqlx::Error> {
    let raw: [u8; 4] = take(input, 4)?.try_into().map_err(|_| conflict())?;
    Ok(i32::from_le_bytes(raw))
}

fn take_i64(input: &mut &[u8]) -> Result<i64, sqlx::Error> {
    let raw: [u8; 8] = take(input, 8)?.try_into().map_err(|_| conflict())?;
    Ok(i64::from_le_bytes(raw))
}

fn encode_replay_into(frames: &[ReplayFrame], out: &mut Vec<u8>) {
    out.push(VERSION);
    encode_varint(frames.len() as u64, out);
    for frame in frames {
        encode_varint(frame.at_ms, out);
        if let Some(tile) = frame.private_tile {
            out.push(1);
            out.push(tile);
        } else {
            out.push(0);
        }
        push_bytes(out, &frame.envelope);
    }
}

fn decode_replay_exact(input: &mut &[u8]) -> Result<Vec<ReplayFrame>, sqlx::Error> {
    if take(input, 1)? != [VERSION] {
        return Err(conflict());
    }
    let count = usize::try_from(take_varint(input)?).map_err(|_| conflict())?;
    if count > MAX_FRAMES {
        return Err(conflict());
    }
    let mut frames = Vec::with_capacity(count.min(256));
    for _ in 0..count {
        let at_ms = take_varint(input)?;
        let private_tile = match take(input, 1)?[0] {
            0 => None,
            1 => Some(take(input, 1)?[0]),
            _ => return Err(conflict()),
        };
        let len = take_len(input, MAX_BYTES)?;
        let envelope = take(input, len)?.to_vec();
        frames.push(ReplayFrame {
            at_ms,
            envelope,
            private_tile,
        });
    }
    Ok(frames)
}

/// 将单座位牌谱编码为紧凑二进制格式。
pub(crate) fn encode_replay(frames: &[ReplayFrame]) -> Vec<u8> {
    let approx = 16 + frames.iter().map(|f| f.envelope.len() + 6).sum::<usize>();
    let mut out = Vec::with_capacity(approx);
    encode_replay_into(frames, &mut out);
    out
}

/// 解码单座位二进制牌谱，拒绝未知版本、截断及尾随字节。
pub(crate) fn decode_replay(mut data: &[u8]) -> Result<Vec<ReplayFrame>, sqlx::Error> {
    let frames = decode_replay_exact(&mut data)?;
    if !data.is_empty() {
        return Err(conflict());
    }
    Ok(frames)
}

/// 将待归档整盘记录编码为紧凑二进制格式。
pub(crate) fn encode_match_record(m: &MatchRecord) -> Vec<u8> {
    let approx = 64
        + m.id.len()
        + m.room.len()
        + m.frames
            .iter()
            .flat_map(|v| v.iter())
            .map(|f| f.envelope.len() + 6)
            .sum::<usize>();
    let mut out = Vec::with_capacity(approx);
    out.push(VERSION);
    push_bytes(&mut out, m.id.as_bytes());
    push_bytes(&mut out, m.room.as_bytes());
    for uid in m.players {
        out.extend_from_slice(&uid.to_le_bytes());
    }
    for score in m.scores {
        out.extend_from_slice(&score.to_le_bytes());
    }
    out.extend_from_slice(&m.hu_kind.to_le_bytes());
    out.extend_from_slice(&m.fan.to_le_bytes());
    for seat_frames in &m.frames {
        let mut encoded = Vec::new();
        encode_replay_into(seat_frames, &mut encoded);
        push_bytes(&mut out, &encoded);
    }
    out
}

/// 解码待归档记录；以 `{` 开头的旧版 JSON 待办自动回退到 serde_json。
pub(crate) fn decode_match_record(mut data: &[u8]) -> Result<MatchRecord, sqlx::Error> {
    if data.first() == Some(&b'{') {
        return serde_json::from_slice(data).map_err(|_| conflict());
    }
    if take(&mut data, 1)? != [VERSION] {
        return Err(conflict());
    }
    let id_len = take_len(&mut data, 256)?;
    let id = std::str::from_utf8(take(&mut data, id_len)?)
        .map_err(|_| conflict())?
        .to_owned();
    let room_len = take_len(&mut data, 64)?;
    let room = std::str::from_utf8(take(&mut data, room_len)?)
        .map_err(|_| conflict())?
        .to_owned();
    let players = [
        take_i64(&mut data)?,
        take_i64(&mut data)?,
        take_i64(&mut data)?,
        take_i64(&mut data)?,
    ];
    let scores = [
        take_i32(&mut data)?,
        take_i32(&mut data)?,
        take_i32(&mut data)?,
        take_i32(&mut data)?,
    ];
    let hu_kind = take_i32(&mut data)?;
    let fan = take_i32(&mut data)?;
    let mut decode_seat = || -> Result<Vec<ReplayFrame>, sqlx::Error> {
        let len = take_len(&mut data, MAX_BYTES)?;
        decode_replay(take(&mut data, len)?)
    };
    let frames = [
        decode_seat()?,
        decode_seat()?,
        decode_seat()?,
        decode_seat()?,
    ];
    if !data.is_empty() {
        return Err(conflict());
    }
    Ok(MatchRecord {
        id,
        room,
        players,
        scores,
        hu_kind,
        fan,
        frames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_replay_round_trips_shrinks_and_rejects_corruption() {
        assert!(decode_replay(&encode_replay(&[])).unwrap().is_empty());
        let sample = vec![
            ReplayFrame {
                at_ms: 0,
                envelope: vec![0x08, 0x01, 0x10, 0x52, 0x1a, 0x20],
                private_tile: Some(0x19),
            },
            ReplayFrame {
                at_ms: 1234,
                envelope: vec![0x10, 0x51, 0x1a, 0x12, 0x00, 0xff],
                private_tile: None,
            },
            ReplayFrame {
                at_ms: 99_999,
                envelope: vec![0x01; 34],
                private_tile: Some(0),
            },
        ];
        let bin = encode_replay(&sample);
        let decoded = decode_replay(&bin).unwrap();
        assert_eq!(decoded.len(), sample.len());
        for (a, b) in decoded.iter().zip(&sample) {
            assert_eq!(a.at_ms, b.at_ms);
            assert_eq!(a.envelope, b.envelope);
            assert_eq!(a.private_tile, b.private_tile);
        }
        let realistic: Vec<_> = (0..150)
            .map(|i| ReplayFrame {
                at_ms: i * 1000,
                envelope: vec![0x12; 34],
                private_tile: (i == 0).then_some(0x11),
            })
            .collect();
        let json_len = serde_json::to_vec(&realistic).unwrap().len();
        let bin_len = encode_replay(&realistic).len();
        assert!(
            bin_len * 10 < json_len * 4,
            "expected binary {bin_len} < 40% of JSON {json_len}"
        );
        // Reject bad version, truncated buffer, and trailing bytes.
        let mut bad = bin.clone();
        bad[0] = 99;
        assert!(decode_replay(&bad).is_err());
        assert!(decode_replay(&bin[..bin.len() - 1]).is_err());
        let mut trailing = bin.clone();
        trailing.push(0);
        assert!(decode_replay(&trailing).is_err());
    }

    #[test]
    fn match_record_codec_round_trips_and_reads_legacy_json() {
        let record = MatchRecord {
            id: "a".repeat(32),
            room: "123456".into(),
            players: [11, 22, -1, -2],
            scores: [32, -16, -8, -8],
            hu_kind: 2,
            fan: 8,
            frames: std::array::from_fn(|seat| {
                vec![ReplayFrame {
                    at_ms: seat as u64 * 10,
                    envelope: vec![16, 82, seat as u8],
                    private_tile: (seat == 0).then_some(0x25),
                }]
            }),
        };
        let encoded = encode_match_record(&record);
        let decoded = decode_match_record(&encoded).unwrap();
        assert_eq!(decoded.id, record.id);
        assert_eq!(decoded.room, record.room);
        assert_eq!(decoded.players, record.players);
        assert_eq!(decoded.scores, record.scores);
        assert_eq!(decoded.hu_kind, record.hu_kind);
        assert_eq!(decoded.fan, record.fan);
        assert_eq!(decoded.frames[0][0].private_tile, Some(0x25));
        assert_eq!(decoded.frames[3][0].envelope, [16, 82, 3]);
        // Legacy JSON fallback.
        let legacy = serde_json::to_vec(&record).unwrap();
        assert_eq!(decode_match_record(&legacy).unwrap().id, record.id);
        assert!(decode_match_record(&[]).is_err());
        assert!(decode_match_record(&[99, 1, 2]).is_err());
    }
}
