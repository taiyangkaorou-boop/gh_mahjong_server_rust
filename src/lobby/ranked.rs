//! 与休闲队列分离。按报名时的服务端积分组桌，每人都必须达到相应的等待时长。
use super::*;
use std::time::Instant;

pub(super) struct Entry {
    pub(super) uid: i64,
    rating: i32,
    pub(super) hands: u8,
    joined: Instant,
}

/// 对每个等待区间扫描相邻的四人，避免穷举四人组合。优先包含最早排队者，再取较小分差。
fn choose(entries: &[Entry], now: Instant) -> Option<[usize; 4]> {
    let mut best = None;
    for format in [4, 8, 16] {
        for (wait, width) in [(0, 100), (15, 200), (30, 400), (60, u32::MAX)] {
            let mut group: Vec<usize> = entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| {
                    (e.hands == format && now.saturating_duration_since(e.joined).as_secs() >= wait)
                        .then_some(i)
                })
                .collect();
            group.sort_by_key(|&i| entries[i].rating);
            let mut interval = std::collections::BTreeSet::new();
            let (mut left, mut right) = (0, 0);
            for range in group.windows(4) {
                let lo = entries[range[0]].rating;
                let hi = entries[range[3]].rating;
                // 还原完整的闭区间，包含两端同分的所有人。左右游标各只走一遍，
                // 按报名顺序取最早四人，分差相同的情况下不跳过更早的同分玩家。
                while right < group.len() && entries[group[right]].rating <= hi {
                    interval.insert(group[right]);
                    right += 1;
                }
                while left < right && entries[group[left]].rating < lo {
                    interval.remove(&group[left]);
                    left += 1;
                }
                if hi.abs_diff(lo) > width {
                    continue;
                }
                let mut first = interval.iter().copied();
                let indices = [first.next()?, first.next()?, first.next()?, first.next()?];
                let ratings = indices.map(|i| entries[i].rating);
                let spread = ratings.iter().max()?.abs_diff(*ratings.iter().min()?);
                let key = (indices[0], spread, indices);
                if best.is_none_or(|b| key < b) {
                    best = Some(key);
                }
            }
        }
    }
    best.map(|(_, _, group)| group)
}

pub(super) fn state(seq: u32, hands: u8, queued: bool) -> Envelope {
    Envelope::with_body(
        seq,
        Cmd::S2cMatchState,
        Code::Ok,
        &S2cMatchState {
            queued,
            sixteen: hands == 16,
            ranked: true,
            total_hands: hands.into(),
        },
    )
}

impl Directory {
    pub(super) fn ranked_hands(&self, uid: i64) -> Option<u8> {
        self.ranked.iter().find(|e| e.uid == uid).map(|e| e.hands)
    }
    pub(super) fn queued(&self, uid: i64) -> bool {
        self.queue.iter().any(|&(id, _)| id == uid) || self.ranked_hands(uid).is_some()
    }
}

impl Lobby {
    pub async fn join_ranked(
        &self,
        p: &Peer,
        hands: u32,
        rating: i32,
        seq: u32,
    ) -> Result<(), Code> {
        if !matches!(hands, 4 | 8 | 16) {
            return Err(Code::BadAction);
        }
        let mut dir = self.dir.lock().await;
        Self::prune(&mut dir);
        let uid = p.uid();
        if dir.closing || !Self::current(&dir, p) || dir.membership.contains_key(&uid) {
            return Err(Code::BadState);
        }
        let hands = hands as u8;
        if dir.queued(uid) {
            if dir.ranked_hands(uid) != Some(hands) {
                return Err(Code::BadState);
            }
        } else {
            dir.ranked.push(Entry {
                uid,
                rating,
                hands,
                joined: Instant::now(),
            });
        }
        p.send(state(seq, hands, true));
        Ok(())
    }

    /// 每轮最多组八桌，首盘持久化由各房间独立完成。满服时所有人保留排队位置。
    pub async fn match_ranked(&self, now: Instant) {
        for _ in 0..8 {
            let mut dir = self.dir.lock().await;
            if dir.closing || dir.ranked.len() < 4 {
                return;
            }
            Self::prune(&mut dir);
            if dir.rooms.len() >= self.max_rooms {
                return;
            }
            let Some(chosen) = choose(&dir.ranked, now) else {
                return;
            };
            let hands = dir.ranked[chosen[0]].hands;
            let uids = chosen.map(|i| dir.ranked[i].uid);
            let [Some(a), Some(b), Some(c), Some(d)] = uids.map(|id| dir.peers.get(&id).cloned())
            else {
                let Directory { ranked, peers, .. } = &mut *dir;
                ranked.retain(|e| peers.contains_key(&e.uid));
                continue;
            };
            let participants = [a.clone(), b, c, d];
            let Ok((id, room)) = self.new_room(&dir, &a, 0, 0, hands == 16) else {
                return;
            };
            // 新建房间的首条命令先入队。重连、离线、退桌不能抢在开桌之前。
            let Ok(ready) = room
                .enqueue(a, Command::Ranked(participants.clone(), hands))
                .await
            else {
                return;
            };
            for uid in uids {
                dir.membership.insert(uid, id.clone());
            }
            dir.rooms.insert(id.clone(), room.clone());
            dir.ranked.retain(|e| !uids.contains(&e.uid));
            drop(dir);
            let lobby = self.clone();
            tokio::spawn(async move {
                let opened = matches!(ready.await, Ok(Ok(_)));
                if !opened {
                    lobby
                        .update(
                            &id,
                            &room,
                            Update {
                                closed: true,
                                removed: uids.to_vec(),
                            },
                        )
                        .await;
                }
                for p in participants {
                    let mut response = state(0, hands, false);
                    if !opened {
                        response.code = Code::BadState.into();
                    }
                    p.send(response);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(ratings: &[i32], now: Instant) -> Vec<Entry> {
        ratings
            .iter()
            .enumerate()
            .map(|(i, &rating)| Entry {
                uid: i as i64 + 1,
                rating,
                hands: 4,
                joined: now,
            })
            .collect()
    }

    #[test]
    fn waiting_thresholds_include_the_last_arrival_and_never_mix_lengths() {
        let t = Instant::now();
        let mut v = entries(&[1500, 1510, 1500, 1700], t);
        v[3].joined += Duration::from_secs(5);
        assert_eq!(choose(&v, t + Duration::from_secs(19)), None);
        assert_eq!(choose(&v, t + Duration::from_secs(20)), Some([0, 1, 2, 3]));
        v[3].rating = 1900;
        assert_eq!(choose(&v, t + Duration::from_secs(34)), None);
        assert_eq!(choose(&v, t + Duration::from_secs(35)), Some([0, 1, 2, 3]));
        v[0].rating = i32::MIN;
        v[3].rating = i32::MAX;
        assert_eq!(choose(&v, t + Duration::from_secs(64)), None);
        assert_eq!(choose(&v, t + Duration::from_secs(65)), Some([0, 1, 2, 3]));
        v[1].hands = 8;
        assert_eq!(choose(&v, t + Duration::from_secs(600)), None);
    }

    #[tokio::test]
    async fn queue_replacement_reuses_entry_and_cancellation_frees_the_account() {
        let lobby = Lobby::new(Backend::Memory, 1);
        let (old, _rx, _) = Peer::new(11, "old".into());
        lobby.connect(old.clone(), 1, SessionGuard::Test).await;
        assert_eq!(
            lobby.join_ranked(&old, 1, 1500, 2).await,
            Err(Code::BadAction)
        );
        lobby.join_ranked(&old, 8, 1500, 3).await.unwrap();
        lobby.join_ranked(&old, 8, 9999, 4).await.unwrap();
        assert_eq!(
            lobby.join_ranked(&old, 16, 1500, 5).await,
            Err(Code::BadState)
        );
        assert_eq!(
            lobby.matchmaking(&old, true, 6, false).await,
            Err(Code::BadState)
        );
        assert_eq!(
            lobby.create(&old, C2sRoomCreate::default(), None).await,
            Err(Code::BadState)
        );
        let (new, mut rx, _) = Peer::new(11, "new".into());
        lobby.connect(new.clone(), 1, SessionGuard::Test).await;
        assert!(!lobby.disconnect(&old).await);
        assert_eq!(rx.try_recv().unwrap().cmd, Cmd::S2cAuth as i32);
        let q = rx
            .try_recv()
            .unwrap()
            .decode_body::<S2cMatchState>()
            .unwrap();
        assert!(q.queued && q.ranked && q.total_hands == 8);
        assert_eq!(lobby.dir.lock().await.ranked[0].rating, 1500);
        lobby.matchmaking(&new, false, 7, false).await.unwrap();
        assert!(lobby.dir.lock().await.ranked.is_empty());
        lobby.matchmaking(&new, true, 8, false).await.unwrap();
        assert_eq!(
            lobby.join_ranked(&new, 4, 1500, 9).await,
            Err(Code::BadState)
        );
        assert!(lobby.disconnect(&new).await);
        assert!(lobby.dir.lock().await.queue.is_empty());
    }

    #[tokio::test]
    async fn a_full_lobby_preserves_waiters_and_their_order() {
        let lobby = Lobby::new(Backend::Memory, 1);
        let mut inboxes = Vec::new();
        for id in 1..=8 {
            let (p, rx, _) = Peer::new(id, id.to_string());
            lobby.connect(p.clone(), 1, SessionGuard::Test).await;
            lobby
                .join_ranked(&p, if id % 2 == 1 { 8 } else { 4 }, 1500, 2)
                .await
                .unwrap();
            inboxes.push(rx);
        }
        lobby.match_ranked(Instant::now()).await;
        let dir = lobby.dir.lock().await;
        assert_eq!(dir.rooms.len(), 1);
        assert_eq!(
            dir.ranked.iter().map(|e| e.uid).collect::<Vec<_>>(),
            [2, 4, 6, 8]
        );
        drop(dir);
        lobby.close().await;
    }

    #[test]
    fn equal_distance_keeps_the_earliest_players_on_both_sides() {
        let now = Instant::now();
        for ratings in [
            [1600, 1500, 1500, 1500, 1500],
            [1500, 1600, 1600, 1600, 1600],
        ] {
            assert_eq!(choose(&entries(&ratings, now), now), Some([0, 1, 2, 3]));
        }
    }

    fn exhaustive(v: &[Entry], now: Instant) -> Option<[usize; 4]> {
        let mut best = None;
        for a in 0..v.len() {
            for b in a + 1..v.len() {
                for c in b + 1..v.len() {
                    for d in c + 1..v.len() {
                        let ids = [a, b, c, d];
                        if ids.iter().any(|&i| v[i].hands != v[a].hands) {
                            continue;
                        }
                        let wait = ids
                            .iter()
                            .map(|&i| now.saturating_duration_since(v[i].joined).as_secs())
                            .min()
                            .unwrap();
                        let width = match wait {
                            0..=14 => 100,
                            15..=29 => 200,
                            30..=59 => 400,
                            _ => u32::MAX,
                        };
                        let ratings = ids.map(|i| v[i].rating);
                        let spread = ratings
                            .iter()
                            .max()
                            .unwrap()
                            .abs_diff(*ratings.iter().min().unwrap());
                        let key = (a, spread, ids);
                        if spread <= width && best.is_none_or(|b| key < b) {
                            best = Some(key);
                        }
                    }
                }
            }
        }
        best.map(|(_, _, ids)| ids)
    }
    #[test]
    fn sorted_matching_agrees_with_every_four_person_combination_in_small_queues() {
        let start = Instant::now();
        for sample in 0..4096 {
            let scores: [i32; 6] =
                std::array::from_fn(|i| [1500, 1600, 1800, 2001][(sample >> (2 * i)) & 3]);
            let mut v = entries(&scores, start);
            for (i, e) in v.iter_mut().enumerate() {
                e.joined += Duration::from_secs(i as u64 * 2);
            }
            for wait in [10, 23, 25, 40, 70] {
                let t = start + Duration::from_secs(wait);
                assert_eq!(choose(&v, t), exhaustive(&v, t), "{scores:?}, t={wait}");
            }
        }
    }
}
