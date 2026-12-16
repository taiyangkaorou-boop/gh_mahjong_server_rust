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
}
