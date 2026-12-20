//! 投票与座位顺序无关。断线真人保留表决权，待恢复期间暂停倒计时。
use super::*;

const VOTING_TIME: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(super) struct Ballot {
    state: S2cDissolveState,
    pub(super) deadline: Instant,
}

impl Ballot {
    fn begin(room: &str, seats: [i64; 4], uid: i64, now: Instant) -> Self {
        Self {
            deadline: now + VOTING_TIME,
            state: S2cDissolveState {
                room_id: room.into(),
                vote_id: format!("{:032x}", rand::random::<u128>()),
                eligible: seats.into_iter().filter(|&u| u > 0).collect(),
                agreed: vec![uid],
                proposer: uid,
                status: DissolveStatus::Pending.into(),
                remaining_ms: millis(VOTING_TIME),
                ..Default::default()
            },
        }
    }

    pub(super) fn restore(
        room: &str,
        seats: [i64; 4],
        bytes: &[u8],
        now: Instant,
    ) -> Result<Option<Self>, GameError> {
        if bytes.is_empty() {
            return Ok(None);
        }
        let state = S2cDissolveState::decode(bytes).map_err(|_| GameError::BadAction)?;
        let voters = seats.into_iter().filter(|&uid| uid > 0).collect::<Vec<_>>();
        if state.vote_id.len() != 32
            || !state.vote_id.bytes().all(|b| b.is_ascii_hexdigit())
            || state.room_id != room
            || state.status() != DissolveStatus::Pending
            || state.remaining_ms > millis(VOTING_TIME)
            || state.rejected_by != 0
            || voters.len() != state.eligible.len()
            || voters.iter().any(|uid| !state.eligible.contains(uid))
            || !state.agreed.contains(&state.proposer)
            || state.agreed.len() >= voters.len()
            || state
                .agreed
                .iter()
                .enumerate()
                .any(|(i, uid)| !voters.contains(uid) || state.agreed[..i].contains(uid))
        {
            return Err(GameError::BadAction);
        }
        Ok(Some(Self {
            deadline: now + Duration::from_millis(state.remaining_ms.into()),
            state,
        }))
    }

    pub(super) fn restart_wait(&mut self, now: Instant) {
        self.deadline = now + Duration::from_millis(self.state.remaining_ms.into());
    }

    fn snapshot(&self, now: Instant) -> S2cDissolveState {
        let mut state = self.state.clone();
        state.remaining_ms = millis(self.deadline.saturating_duration_since(now));
        state
    }

    fn respond(&mut self, uid: i64, id: &str, agree: bool, now: Instant) -> Result<(), Code> {
        if now >= self.deadline || self.state.vote_id != id {
            return Err(Code::BadState);
        }
        if !self.state.eligible.contains(&uid) {
            return Err(Code::PermDenied);
        }
        if self.state.agreed.contains(&uid) {
            return if agree { Ok(()) } else { Err(Code::BadState) };
        }
        if agree {
            self.state.agreed.push(uid)
        } else {
            self.state.rejected_by = uid;
            self.state.status = DissolveStatus::Rejected.into();
        }
        Ok(())
    }
}

impl Room {
    pub(super) fn vote_state(&self, now: Instant) -> Option<S2cDissolveState> {
        self.ballot.as_ref().map(|b| b.snapshot(now))
    }
    pub(super) fn encode_vote(&self, now: Instant) -> Vec<u8> {
        self.vote_state(now)
            .map(|s| s.encode_to_vec())
            .unwrap_or_default()
    }
    pub(super) fn pause_vote_since(&mut self, since: Instant) {
        if let Some(b) = &mut self.ballot {
            b.deadline += since.elapsed();
        }
    }
    fn announce_vote(&self, state: &S2cDissolveState) {
        let encoded = crate::network::peer::encode_envelope(&Envelope::with_body(
            0,
            Cmd::S2cDissolveState,
            Code::Ok,
            state,
        ));
        for uid in self.seats {
            if !self.offline.contains(&uid)
                && let Some(p) = self.members.get(&uid)
            {
                p.send_encoded(encoded.clone());
            }
        }
    }
    pub(super) fn finish_vote(&mut self, status: DissolveStatus, rejected_by: i64) {
        if let Some(mut vote) = self.ballot.take() {
            vote.state.status = status.into();
            vote.state.rejected_by = rejected_by;
            vote.state.remaining_ms = 0;
            self.announce_vote(&vote.state);
        }
    }
    async fn persist_vote(
        &mut self,
        now: Instant,
        state: Option<&S2cDissolveState>,
        passed: bool,
    ) -> Result<Duration, Code> {
        let Some(db) = self.backend.store() else {
            return Ok(Duration::ZERO);
        };
        let hand = self.current_match().ok_or(Code::BadState)?;
        let payload = state.map(|s| s.encode_to_vec()).unwrap_or_default();
        let competition = self.competition.as_ref().map(|c| c.id.as_str());
        let elapsed = self.game.as_ref().map(|round| round.elapsed(now));
        durable(db, &self.id, hand, || {
            db.persist_vote(&self.id, hand, competition, &payload, passed, elapsed)
        })
        .await?;
        // 只排除等待写入的时间。投票不改变行牌窗口或下一盘的实际剩余时间。
        let committed = Instant::now();
        let wait = committed.saturating_duration_since(now);
        if let (Some(r), Some(elapsed)) = (&mut self.game, elapsed) {
            r.checkpoint(elapsed, committed);
            r.dirty_vote_clock = true;
        }
        if let Some((end, _)) = &mut self.between {
            *end += wait;
        }
        Ok(wait)
    }
    pub(super) async fn expire_vote(&mut self, now: Instant) -> Result<(), Code> {
        self.persist_vote(now, None, false).await?;
        self.finish_vote(DissolveStatus::Expired, 0);
        Ok(())
    }
    pub(super) async fn vote(
        &mut self,
        uid: i64,
        msg: C2sDissolve,
        now: Instant,
    ) -> Result<Update, Code> {
        self.seat(uid)?;
        if !self.locked() || self.paused.is_some() || self.offline.contains(&uid) {
            return Err(Code::BadState);
        }
        let agree = msg.agree.ok_or(Code::BadAction)?;
        let mut ballot = if msg.vote_id.is_empty() {
            if !agree {
                return Err(Code::BadAction);
            }
            if self.ballot.is_some() {
                return Err(Code::BadState);
            }
            Ballot::begin(&self.id, self.seats, uid, now)
        } else {
            let mut b = self.ballot.clone().ok_or(Code::BadState)?;
            b.respond(uid, &msg.vote_id, agree, now)?;
            b
        };
        let passed = ballot.state.agreed.len() == ballot.state.eligible.len();
        let mut state = ballot.snapshot(now);
        let pending = agree && !passed;
        let waited = self
            .persist_vote(now, pending.then_some(&state), passed)
            .await?;
        if pending {
            ballot.deadline += waited;
            self.ballot = Some(ballot);
        } else {
            self.ballot = None;
            state.remaining_ms = 0;
            if passed {
                state.status = DissolveStatus::Passed.into();
            }
        }
        self.announce_vote(&state);
        if !passed {
            return Ok(Update::none());
        }
        // 仍发送正式版的离桌事件，早期客户端也能正确释放房间。
        for uid in self.members.keys() {
            self.exit(*uid, false);
        }
        let mut removed = self
            .members
            .keys()
            .copied()
            .chain(self.seats)
            .chain([self.owner])
            .filter(|&uid| uid > 0)
            .collect::<Vec<_>>();
        removed.sort_unstable();
        removed.dedup();
        Ok(Update {
            closed: true,
            removed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restoring_a_vote_preserves_the_remaining_time_and_requires_the_same_uids() {
        let now = Instant::now();
        let mut state =
            Ballot::begin("123456", [1, 2, 3, 4], 1, now).snapshot(now + Duration::from_secs(18));
        let encoded = state.encode_to_vec();
        let mut vote = Ballot::restore("123456", [4, 3, 1, 2], &encoded, now)
            .unwrap()
            .unwrap();
        let start = now + Duration::from_secs(70);
        vote.restart_wait(start);
        assert_eq!(vote.snapshot(start).remaining_ms, 42_000);
        assert!(Ballot::restore("123456", [4, 3, 1, 5], &encoded, now).is_err());
        assert!(Ballot::restore("654321", [1, 2, 3, 4], &encoded, now).is_err());
        for agreed in [vec![1, 1], vec![2], vec![1, 5], vec![1, 2, 3, 4]] {
            state.agreed = agreed;
            assert!(Ballot::restore("123456", [1, 2, 3, 4], &state.encode_to_vec(), now).is_err());
        }
    }

    #[test]
    fn vote_checks_current_id_duplicates_and_timeout_without_counting_bots() {
        let now = Instant::now();
        let mut vote = Ballot::begin("001234", [1, 2, 3, -4], 1, now);
        let id = vote.state.vote_id.clone();
        assert_eq!(vote.state.eligible, [1, 2, 3]);
        assert_eq!(vote.respond(4, &id, true, now), Err(Code::PermDenied));
        assert_eq!(vote.respond(2, "stale", true, now), Err(Code::BadState));
        vote.respond(2, &id, true, now).unwrap();
        vote.respond(2, &id, true, now).unwrap();
        assert_eq!(vote.state.agreed, [1, 2]);
        assert_eq!(vote.respond(2, &id, false, now), Err(Code::BadState));
        assert_eq!(
            vote.respond(3, &id, true, now + VOTING_TIME),
            Err(Code::BadState)
        );
        vote.respond(3, &id, false, now).unwrap();
        assert_eq!(vote.state.status(), DissolveStatus::Rejected);
        assert_eq!(vote.state.rejected_by, 3);
    }
}
