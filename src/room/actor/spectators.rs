//! 每一帧都是完整的公开牌面。延迟队列只存脱敏后的帧，所有延迟观众共用一份。
use super::*;
use std::collections::VecDeque;
const DELAY: Duration = Duration::from_secs(15);
const MAX_FRAMES: usize = 512;

struct Delivery {
    due: Instant,
    viewers: Vec<i64>,
    encoded: axum::body::Bytes,
}

#[derive(Default)]
pub(super) struct Audience {
    watchers: HashMap<i64, WatchMode>,
    frames: VecDeque<Delivery>,
    revision: u64,
}
impl Audience {
    pub(super) fn counts(&self) -> (usize, usize) {
        (
            self.watchers.len(),
            self.watchers
                .values()
                .filter(|&&m| m == WatchMode::Delayed)
                .count(),
        )
    }
    pub(super) fn is_empty(&self) -> bool {
        self.watchers.is_empty()
    }
    pub(super) fn delayed(&self, uid: i64) -> bool {
        self.watchers.get(&uid) == Some(&WatchMode::Delayed)
    }
    pub(super) fn next_due(&self) -> Option<Instant> {
        self.frames.front().map(|f| f.due)
    }
    pub(super) fn remove(&mut self, uid: i64) {
        if self.watchers.remove(&uid) == Some(WatchMode::Delayed) {
            self.frames.retain_mut(|f| {
                f.viewers.retain(|&id| id != uid);
                !f.viewers.is_empty()
            });
        }
    }
    fn enqueue(&mut self, due: Instant, viewers: Vec<i64>, encoded: axum::body::Bytes) {
        if viewers.is_empty() {
            return;
        }
        // 极端加速对局只允许跳至下一个到期的完整牌面，绝不提前发出队尾最新帧。
        if self.frames.len() >= MAX_FRAMES {
            self.frames.pop_front();
        }
        self.frames.push_back(Delivery {
            due,
            viewers,
            encoded,
        });
    }
    pub(super) fn deliver(&mut self, now: Instant, members: &HashMap<i64, Peer>) -> bool {
        let mut sent = false;
        while self.next_due().is_some_and(|due| due <= now) {
            let Some(frame) = self.frames.pop_front() else {
                break;
            };
            for viewer in frame.viewers {
                if self.delayed(viewer)
                    && let Some(peer) = members.get(&viewer)
                {
                    peer.send_encoded(frame.encoded.clone());
                }
            }
            sent = true;
        }
        sent
    }
}

fn public_event(msg: &Envelope) -> Result<WatchEvent, GameError> {
    let event = msg
        .decode_body::<S2cGameEvent>()
        .map_err(|_| GameError::BadAction)?;
    let kind = ActionType::try_from(event.r#type).map_err(|_| GameError::BadAction)?;
    let visible = matches!(
        kind,
        ActionType::ActDiscard
            | ActionType::ActChi
            | ActionType::ActPeng
            | ActionType::ActGangMing
            | ActionType::ActGangJia
            | ActionType::ActBuhua
    );
    Ok(WatchEvent {
        r#type: event.r#type,
        seat: event.seat,
        tile: if visible { event.tile } else { 0 },
        tiles: if visible { event.tiles } else { Vec::new() },
    })
}

impl Audience {
    pub(super) fn publish(
        &mut self,
        mut frame: S2cWatchFrame,
        members: &HashMap<i64, Peer>,
        only: Option<i64>,
        now: Instant,
    ) {
        self.revision = self.revision.saturating_add(1);
        frame.revision = self.revision;
        let encoded = crate::network::peer::encode_envelope(&Envelope::with_body(
            0,
            Cmd::S2cWatchFrame,
            Code::Ok,
            &frame,
        ));
        let mut delayed = Vec::new();
        for (&uid, &mode) in &self.watchers {
            if only.is_some_and(|id| id != uid) {
                continue;
            }
            if mode == WatchMode::Delayed {
                delayed.push(uid)
            } else if let Some(peer) = members.get(&uid) {
                peer.send_encoded(encoded.clone());
            }
        }
        // 从玩家可见的时刻计时，不能把存档锁等待折抵为观战延迟。
        self.enqueue(now + DELAY, delayed, encoded);
    }
}

impl Room {
    pub(super) fn restrict_live(&self, uid: i64) -> bool {
        self.audience.delayed(uid)
            || (self.seat(uid).is_err()
                && (self.competition.as_ref().is_some_and(|c| c.ranked)
                    || (self.locked() && self.config.watch_policy == WatchPolicy::DelayedOnly)))
    }
    pub(super) fn can_add_member(&self, uid: i64) -> bool {
        if self.members.contains_key(&uid) || self.seat(uid).is_ok() || self.owner == uid {
            return true;
        }
        // 恢复时原玩家还没有连接，保留所有真人座位和未入座房主的名额。
        let reserved = self
            .seats
            .iter()
            .filter(|&&u| u > 0 && !self.members.contains_key(&u))
            .count()
            + usize::from(
                self.seat(self.owner).is_err() && !self.members.contains_key(&self.owner),
            );
        self.members.len() + reserved < 8
    }
    pub(super) fn watch(&mut self, peer: Peer, mode: WatchMode, seq: u32) -> Result<(), Code> {
        let uid = peer.uid();
        if self.seat(uid).is_ok()
            || (mode != WatchMode::Off && self.config.watch_policy == WatchPolicy::Disabled)
            || (mode == WatchMode::Live
                && (self.config.watch_policy == WatchPolicy::DelayedOnly
                    || self.competition.as_ref().is_some_and(|c| c.ranked)))
        {
            return Err(Code::PermDenied);
        }
        if mode == WatchMode::Off && !self.members.contains_key(&uid) {
            return Err(Code::BadState);
        }
        if !self.can_add_member(uid) {
            return Err(Code::RoomFull);
        }
        let initial = if mode == WatchMode::Off {
            None
        } else {
            Some(self.public_frame(&[], None).map_err(|_| Code::BadState)?)
        };
        self.audience.remove(uid);
        self.members.insert(uid, peer.clone());
        self.offline.remove(&uid);
        peer.send(Envelope::with_body(
            seq,
            Cmd::S2cWatchState,
            Code::Ok,
            &S2cWatchState {
                room_id: self.id.clone(),
                mode: mode.into(),
                delay_ms: if mode == WatchMode::Delayed {
                    millis(DELAY)
                } else {
                    0
                },
            },
        ));
        if let Some(frame) = initial {
            self.audience.watchers.insert(uid, mode);
            self.audience
                .publish(frame, &self.members, Some(uid), Instant::now());
        }
        Ok(())
    }

    pub(super) fn public_frame(
        &self,
        frames: &[SeatFrame],
        finished: Option<&Game>,
    ) -> Result<S2cWatchFrame, GameError> {
        let game = finished.or_else(|| self.game.as_ref().map(|r| &r.game));
        let board = game.map(Game::public_board).transpose()?;
        let events = frames
            .iter()
            .filter(|f| f.seat == 0 && f.envelope.cmd == Cmd::S2cGameEvent as i32)
            .map(|f| public_event(&f.envelope))
            .collect::<Result<Vec<_>, _>>()?;
        let result = game
            .and_then(|g| g.settlement.as_ref())
            .map(|r| PublicSettlement {
                match_id: r.match_id.clone(),
                hu_kind: r.hu_kind,
                fan: r.fan,
                winner: r.winner,
                scores: r.scores.clone(),
            });
        Ok(S2cWatchFrame {
            room_id: self.id.clone(),
            revision: 0,
            players: self.seats.to_vec(),
            mode: self.mode.into(),
            board,
            events,
            result,
            competition: self.competition.as_ref().map(Competition::view),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn spectator_capacity_reserves_all_unconnected_players_during_recovery() {
        let header = Header {
            version: 1,
            room: "000111".into(),
            owner: 1,
            seats: [1, 2, 3, 4],
            names: Default::default(),
            free_secs: 10,
            reserve_secs: 20,
            practice_test: false,
            bot_level: 0,
            mode: MatchMode::Ranked.into(),
            competition: Some(Competition::new([1, 2, 3, 4], true)),
            id: "a".repeat(32),
            wall: Game::shuffled_wall(&mut rand::rng())
                .into_iter()
                .map(Tile::wire)
                .collect(),
            result: vec![],
            ballot: vec![],
            vote_elapsed: None,
            rules: None,
        };
        let room = RoomHandle::restore(Backend::Memory, header, &[], None)
            .unwrap()
            .launch(Instant::now());
        let mut inboxes = Vec::new();
        for uid in 5..=9 {
            let (viewer, mut rx, _) = Peer::new(uid, format!("v{uid}"));
            let result = room
                .request(
                    viewer,
                    Command::Watch {
                        mode: WatchMode::Delayed,
                        seq: 5,
                        join: true,
                        password: String::new(),
                    },
                )
                .await;
            if uid == 9 {
                assert!(matches!(result, Err(Code::RoomFull)));
            } else {
                result.unwrap();
                assert_eq!(rx.try_recv().unwrap().cmd, Cmd::S2cWatchState as i32);
                assert!(rx.try_recv().is_err());
                inboxes.push(rx);
            }
        }
        for uid in 1..=4 {
            let (player, _rx, _) = Peer::new(uid, format!("p{uid}"));
            room.request(player.clone(), Command::Online(player))
                .await
                .unwrap();
        }
        let view = room.admin(None).await.unwrap();
        assert_eq!(
            (view.spectators, view.delayed_spectators, view.recovery_ms),
            (4, 4, 0)
        );
        assert!(inboxes.iter_mut().all(|rx| rx.try_recv().is_err()));
        room.stop().await;
    }

    #[test]
    fn spectators_never_receive_a_draw_or_concealed_kong_value() {
        for kind in [
            ActionType::ActDraw,
            ActionType::ActGangAn,
            ActionType::ActDiscard,
        ] {
            let msg = Envelope::with_body(
                0,
                Cmd::S2cGameEvent,
                Code::Ok,
                &S2cGameEvent {
                    r#type: kind.into(),
                    seat: 0,
                    tile: 0x35,
                    tiles: vec![0x35; 4],
                    ..Default::default()
                },
            );
            let event = public_event(&msg).unwrap();
            assert_eq!(event.tile != 0, kind == ActionType::ActDiscard);
            assert_eq!(event.tiles.is_empty(), kind != ActionType::ActDiscard);
        }
    }
    #[test]
    fn changing_subscription_drops_only_that_viewers_pending_frames() {
        let mut audience = Audience {
            watchers: HashMap::from([(1, WatchMode::Delayed), (2, WatchMode::Delayed)]),
            ..Default::default()
        };
        let now = Instant::now();
        let (a, mut arx, _) = Peer::new(1, "a".into());
        let (b, mut brx, _) = Peer::new(2, "b".into());
        let members = HashMap::from([(1, a), (2, b)]);
        audience.publish(S2cWatchFrame::default(), &members, None, now);
        audience.remove(1);
        audience.watchers.insert(1, WatchMode::Delayed);
        assert!(audience.deliver(now + DELAY, &members));
        assert!(arx.try_recv().is_err());
        assert_eq!(brx.try_recv().unwrap().cmd, Cmd::S2cWatchFrame as i32);
        assert!(audience.next_due().is_none());
    }
    #[test]
    fn spectator_backlog_is_capped_and_does_not_release_a_future_frame() {
        let now = Instant::now();
        let mut audience = Audience::default();
        let (peer, mut rx, _) = Peer::new(1, "observer".into());
        let members = HashMap::from([(1, peer)]);
        audience.watchers.insert(1, WatchMode::Delayed);
        for seq in 0..=MAX_FRAMES {
            audience.enqueue(
                now + DELAY + Duration::from_millis(seq as u64),
                vec![1],
                crate::network::peer::encode_envelope(&Envelope {
                    seq: seq as u32,
                    ..Default::default()
                }),
            );
        }
        assert_eq!(audience.frames.len(), MAX_FRAMES);
        assert!(!audience.deliver(now + DELAY, &members));
        assert!(audience.deliver(now + DELAY + Duration::from_millis(1), &members));
        assert_eq!(rx.try_recv().unwrap().seq, 1);
        assert!(rx.try_recv().is_err());
    }
}
