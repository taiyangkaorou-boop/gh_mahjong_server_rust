//! 旧版 WebSocket 的每个二进制消息承载一个 Protobuf Envelope。
use prost::Message;

include!(concat!(env!("OUT_DIR"), "/gbmj.rs"));

impl Envelope {
    /// 构建请求、回包或推送，保留原协议的 seq、cmd 和 code。
    pub fn with_body(seq: u32, cmd: Cmd, code: Code, body: &impl Message) -> Self {
        Self {
            seq,
            cmd: cmd.into(),
            body: body.encode_to_vec(),
            code: code.into(),
        }
    }

    /// 按调用方分派的消息类型读取 body，空 body 代表默认消息。
    pub fn decode_body<M: Message + Default>(&self) -> Result<M, prost::DecodeError> {
        M::decode(self.body.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 字节样本由正式客户端 v0.2.0 的 gbmj.proto 序列化。固定字节可发现双方同时改错字段号的问题。
    fn official_wire<M: Message + Default + PartialEq + std::fmt::Debug>(
        bytes: &[u8],
        expected: M,
    ) {
        assert_eq!(M::decode(bytes).unwrap(), expected);
        assert_eq!(expected.encode_to_vec(), bytes);
    }

    #[test]
    fn official_requests_keep_sixteen_practice_and_room_chat_fields() {
        official_wire(&[8, 1], C2sMatchJoin { sixteen: true });
        official_wire(&[8, 3], C2sPracticeStart { bot_level: 3 });
        official_wire(
            &[24, 1],
            C2sRoomCreate {
                sixteen: true,
                ..Default::default()
            },
        );
        official_wire(
            b"\x0a\x06001234\x10\x01",
            C2sRoomJoin {
                room_id: "001234".into(),
                accept_sixteen: true,
                ..Default::default()
            },
        );
        official_wire(
            &[10, 1, b'x', 16, 1],
            C2sChat {
                text: vec![b'x'],
                room_only: true,
            },
        );
        official_wire(
            &[8, 1],
            C2sGameSync {
                include_waits: true,
            },
        );
    }

    #[test]
    fn official_replies_keep_competition_waits_and_recovery_tags() {
        let competition = Some(CompetitionView {
            ranked: true,
            hand: 5,
            ..Default::default()
        });
        official_wire(
            &[8, 1, 16, 1],
            S2cMatchState {
                queued: true,
                sixteen: true,
                ..Default::default()
            },
        );
        official_wire(
            &[74, 4, 16, 1, 24, 5],
            S2cDeal {
                competition: competition.clone(),
                ..Default::default()
            },
        );
        official_wire(
            &[
                154, 1, 4, 16, 1, 24, 5, 162, 1, 4, 16, 17, 24, 2, 168, 1, 81,
            ],
            S2cGameSnapshot {
                competition: competition.clone(),
                waits: vec![WaitHint {
                    tile: 17,
                    remaining: 2,
                    ..Default::default()
                }],
                recovery_ms: 81,
                ..Default::default()
            },
        );
        official_wire(
            &[72, 1, 82, 4, 16, 1, 24, 5, 88, 21, 96, 55, 104, 3],
            S2cRoomState {
                sixteen: true,
                competition: competition.clone(),
                next_hand_ms: 21,
                recovery_ms: 55,
                bot_level: 3,
                ..Default::default()
            },
        );
        official_wire(
            &[74, 4, 16, 1, 24, 5],
            S2cSettle {
                competition,
                ..Default::default()
            },
        );
    }

    #[test]
    fn matches_legacy_chat_frame_in_both_directions() {
        // Go 的 TestEncodeDecodeRoundTrip 用 seq=7、C2S_CHAT 和字节串 "hi"。
        let wire = [8, 7, 16, 10, 26, 4, 10, 2, b'h', b'i'];
        let env = Envelope::decode(wire.as_slice()).unwrap();
        let chat = C2sChat {
            text: b"hi".to_vec(),
            room_only: false,
        };
        assert_eq!(env.decode_body::<C2sChat>().unwrap(), chat);
        assert_eq!(env, Envelope::with_body(7, Cmd::C2sChat, Code::Ok, &chat));
        assert_eq!(env.encode_to_vec(), wire);
    }

    #[test]
    fn empty_body_decodes_as_default_and_push_seq_is_zero() {
        let env = Envelope::with_body(0, Cmd::C2sRoomStart, Code::Ok, &C2sRoomStart {});
        assert_eq!(env.encode_to_vec(), [16, 45]);
        assert_eq!(env.decode_body::<C2sRoomStart>().unwrap(), C2sRoomStart {});
    }

    #[test]
    fn single_hand_and_legacy_sync_stay_wire_compatible() {
        assert!(
            !C2sRoomCreate::decode([8, 10, 16, 20].as_slice())
                .unwrap()
                .sixteen
        );
        assert!(C2sMatchJoin::default().encode_to_vec().is_empty());
        assert!(C2sGameSync::default().encode_to_vec().is_empty());
        let req = C2sMatchJoin { sixteen: true };
        assert_eq!(
            C2sMatchJoin::decode(req.encode_to_vec().as_slice()).unwrap(),
            req
        );
    }

    #[test]
    fn rejects_malformed_envelope_and_truncated_nested_message() {
        assert!(Envelope::decode([0xff, 0, 1].as_slice()).is_err());
        let env = Envelope::decode([26, 2, 10, 4].as_slice()).unwrap();
        assert!(env.decode_body::<C2sChat>().is_err());
    }

    #[test]
    fn preserves_unknown_command_for_dispatch_and_ignores_unknown_fields() {
        let env = Envelope::decode([16, 119, 40, 42].as_slice()).unwrap();
        assert_eq!(env.cmd, 119);
        assert!(Cmd::try_from(env.cmd).is_err());
    }

    #[test]
    fn room_settings_round_trip_and_keep_legacy_create_wire_unchanged() {
        let legacy = C2sRoomCreate {
            turn_sec: 20,
            extra_sec: 60,
            sixteen: true,
            ..Default::default()
        };
        let encoded_legacy = legacy.encode_to_vec();
        let decoded_legacy = C2sRoomCreate::decode(encoded_legacy.as_slice()).unwrap();
        assert_eq!(decoded_legacy.settings, None);
        assert_eq!(decoded_legacy, legacy);

        let settings = RoomSettings {
            clock_preset: ClockPreset::Long.into(),
            turn_sec: 200,
            extra_sec: 200,
            game_mode: RoomGameMode::South.into(),
            total_hands: 8,
            min_fan: Some(4),
            hints_policy: HintsPolicy::Disabled.into(),
            watch_policy: WatchPolicy::DelayedOnly.into(),
            seat_order: SeatOrderPolicy::Random.into(),
            seat_rotation: SeatRotationPolicy::Fixed.into(),
            chat_policy: ChatPolicy::MuteInPlay.into(),
            flower_policy: FlowerPolicy::NoFlowers.into(),
            false_hu_policy: FalseHuPolicy::Forbid.into(),
            allow_bots: Some(false),
            friends_only: true,
            has_password: true,
        };
        let create = C2sRoomCreate {
            settings: Some(settings),
            password: "pw".into(),
            ..Default::default()
        };
        assert_eq!(
            C2sRoomCreate::decode(create.encode_to_vec().as_slice()).unwrap(),
            create
        );
        let join = C2sRoomJoin {
            room_id: "001234".into(),
            accept_sixteen: true,
            password: "pw".into(),
        };
        assert_eq!(
            C2sRoomJoin::decode(join.encode_to_vec().as_slice()).unwrap(),
            join
        );
        let watch = C2sWatch {
            mode: WatchMode::Delayed.into(),
            room_id: "001234".into(),
            password: "pw".into(),
        };
        assert_eq!(
            C2sWatch::decode(watch.encode_to_vec().as_slice()).unwrap(),
            watch
        );
        let state = S2cRoomState {
            room_id: "001234".into(),
            turn_sec: 200,
            extra_sec: 200,
            settings: Some(settings),
            ..Default::default()
        };
        assert_eq!(
            S2cRoomState::decode(state.encode_to_vec().as_slice()).unwrap(),
            state
        );
    }
}
