//! 连接注册、友谊房索引和四人匹配。牌局动作直接交给所属房间。
use crate::{
    network::peer::Peer,
    proto::*,
    room::actor::{Command, RoomHandle, RoomView, Update},
    storage::MatchRecord,
};
use rand::Rng;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{Mutex, mpsc};

#[derive(Default)]
struct Directory {
    closing: bool,
    peers: HashMap<i64, Peer>,
    rooms: HashMap<String, RoomHandle>,
    membership: HashMap<i64, String>,
    queue: VecDeque<i64>,
}
#[derive(Clone)]
pub(crate) struct Lobby {
    dir: Arc<Mutex<Directory>>,
    writer: mpsc::Sender<MatchRecord>,
    max_rooms: usize,
}
impl Lobby {
    pub fn new(writer: mpsc::Sender<MatchRecord>, max_rooms: usize) -> Self {
        Self {
            dir: Default::default(),
            writer,
            max_rooms,
        }
    }
    pub async fn connect(&self, peer: Peer, seq: u32) {
        let mut dir = self.dir.lock().await;
        if dir.closing {
            peer.close();
            return;
        }
        if let Some(old) = dir.peers.insert(peer.uid(), peer.clone()) {
            old.close();
        }
        peer.send(Envelope::with_body(
            seq,
            Cmd::S2cAuth,
            Code::Ok,
            &S2cAuth {
                uid: peer.uid(),
                name: peer.name().to_owned(),
            },
        ));
        if let Ok((id, room)) = Self::room(&dir, peer.uid())
            && room
                .request(peer.clone(), Command::Online(peer.clone()))
                .await
                .is_err()
        {
            if room.is_closed() {
                dir.membership.retain(|_, room_id| room_id != &id);
                dir.rooms.remove(&id);
            } else {
                dir.membership.remove(&peer.uid());
            }
        }
    }
    pub async fn disconnect(&self, peer: &Peer) -> bool {
        let mut dir = self.dir.lock().await;
        if !Self::current(&dir, peer) {
            return false;
        }
        peer.close();
        dir.peers.remove(&peer.uid());
        dir.queue.retain(|&id| id != peer.uid());
        if let Ok((id, room)) = Self::room(&dir, peer.uid())
            && let Ok(u) = room.request(peer.clone(), Command::Offline).await
        {
            Self::update(&mut dir, &id, u);
        }
        true
    }
    fn current(dir: &Directory, peer: &Peer) -> bool {
        dir.peers.get(&peer.uid()).is_some_and(|p| p.same(peer))
    }
    fn prune(dir: &mut Directory) {
        dir.rooms.retain(|_, r| !r.is_closed());
        dir.membership.retain(|_, id| dir.rooms.contains_key(id));
    }
    pub async fn admin_rooms(&self) -> Vec<RoomView> {
        let mut handles: Vec<_> = self
            .dir
            .lock()
            .await
            .rooms
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        handles.sort_by(|a, b| a.0.cmp(&b.0));
        let mut rooms = Vec::new();
        for (_, r) in handles {
            if let Ok(room) = r.admin(false).await {
                rooms.push(room);
            }
        }
        rooms
    }
    pub async fn add_bots(&self, id: &str) -> Result<RoomView, Code> {
        let room = self
            .dir
            .lock()
            .await
            .rooms
            .get(id)
            .cloned()
            .ok_or(Code::NotFound)?;
        room.admin(true).await
    }
    pub async fn active(&self, peer: &Peer) -> bool {
        Self::current(&*self.dir.lock().await, peer)
    }
    fn room(dir: &Directory, uid: i64) -> Result<(String, RoomHandle), Code> {
        let id = dir.membership.get(&uid).ok_or(Code::BadState)?;
        Ok((id.clone(), dir.rooms.get(id).ok_or(Code::NotFound)?.clone()))
    }
    fn update(dir: &mut Directory, id: &str, update: Update) {
        for uid in update.removed {
            if dir.membership.get(&uid).is_some_and(|room| room == id) {
                dir.membership.remove(&uid);
            }
        }
        if update.closed {
            dir.rooms.remove(id);
        }
    }
    fn new_room(
        &self,
        dir: &Directory,
        peer: &Peer,
        turn: u32,
        extra: u32,
    ) -> Result<(String, RoomHandle), Code> {
        if dir.rooms.len() >= self.max_rooms {
            return Err(Code::RoomFull);
        }
        let mut rng = rand::rng();
        let id = loop {
            let id = format!("{:06}", rng.random_range(0..1000000));
            if !dir.rooms.contains_key(&id) {
                break id;
            }
        };
        let free = Duration::from_secs(if turn == 0 { 10 } else { turn.clamp(3, 120) }.into());
        let reserve = Duration::from_secs(if extra == 0 { 20 } else { extra.clamp(1, 300) }.into());
        Ok((
            id.clone(),
            RoomHandle::spawn(id, peer.clone(), free, reserve, self.writer.clone()),
        ))
    }
    pub async fn create(&self, p: &Peer, m: C2sRoomCreate, practice: bool) -> Result<(), Code> {
        let mut dir = self.dir.lock().await;
        Self::prune(&mut dir);
        if !Self::current(&dir, p)
            || dir.membership.contains_key(&p.uid())
            || dir.queue.contains(&p.uid())
        {
            return Err(Code::BadState);
        }
        let (id, room) = self.new_room(&dir, p, m.turn_sec, m.extra_sec)?;
        let command = if practice {
            Command::Practice
        } else {
            Command::Online(p.clone())
        };
        room.request(p.clone(), command).await?;
        dir.membership.insert(p.uid(), id.clone());
        dir.rooms.insert(id, room);
        Ok(())
    }
    pub async fn join(&self, p: &Peer, id: &str) -> Result<(), Code> {
        let mut dir = self.dir.lock().await;
        if !Self::current(&dir, p)
            || dir.membership.get(&p.uid()).is_some_and(|old| old != id)
            || dir.queue.contains(&p.uid())
        {
            return Err(Code::BadState);
        }
        let room = dir.rooms.get(id).ok_or(Code::NotFound)?;
        room.request(p.clone(), Command::Join(p.clone())).await?;
        dir.membership.insert(p.uid(), id.to_owned());
        Ok(())
    }
    pub async fn route(&self, p: &Peer, cmd: Command) -> Result<(), Code> {
        let mut dir = self.dir.lock().await;
        if !Self::current(&dir, p) {
            return Err(Code::AuthFail);
        }
        let (id, room) = Self::room(&dir, p.uid())?;
        // 退房、踢人和解散与索引同步提交。高频动作不持有大厅锁。
        if matches!(cmd, Command::Leave | Command::Kick(_)) {
            let update = room.request(p.clone(), cmd).await?;
            Self::update(&mut dir, &id, update);
        } else {
            drop(dir);
            room.request(p.clone(), cmd).await?;
        }
        Ok(())
    }
    pub async fn matchmaking(&self, p: &Peer, join: bool, seq: u32) -> Result<(), Code> {
        let mut dir = self.dir.lock().await;
        Self::prune(&mut dir);
        let uid = p.uid();
        if !Self::current(&dir, p) || dir.membership.contains_key(&uid) {
            return Err(Code::BadState);
        }
        if !join {
            dir.queue.retain(|&id| id != uid);
        } else if !dir.queue.contains(&uid) {
            if dir.queue.len() == 3 {
                let peers = [
                    dir.peers.get(&dir.queue[0]).cloned(),
                    dir.peers.get(&dir.queue[1]).cloned(),
                    dir.peers.get(&dir.queue[2]).cloned(),
                    Some(p.clone()),
                ];
                let [Some(a), Some(b), Some(c), Some(d)] = peers else {
                    return Err(Code::BadState);
                };
                let (id, room) = self.new_room(&dir, &a, 0, 0)?;
                let group = [a.clone(), b, c, d];
                room.request(a, Command::Match(group.clone())).await?;
                for player in group {
                    player.send(Envelope::with_body(
                        0,
                        Cmd::S2cMatchState,
                        Code::Ok,
                        &S2cMatchState { queued: false },
                    ));
                    dir.membership.insert(player.uid(), id.clone());
                }
                dir.rooms.insert(id, room);
                dir.queue.clear();
                return Ok(());
            }
            dir.queue.push_back(uid);
        }
        p.send(Envelope::with_body(
            seq,
            Cmd::S2cMatchState,
            Code::Ok,
            &S2cMatchState { queued: join },
        ));
        Ok(())
    }
    pub async fn peer(&self, uid: i64) -> Option<Peer> {
        self.dir.lock().await.peers.get(&uid).cloned()
    }
    pub async fn broadcast(&self, env: Envelope) {
        for peer in self.dir.lock().await.peers.values() {
            peer.send(env.clone());
        }
    }
    pub async fn push_friends(&self, uid: i64, mut sync: S2cFriendSync) {
        let dir = self.dir.lock().await;
        if let Some(p) = dir.peers.get(&uid) {
            for item in sync.friends.iter_mut().chain(&mut sync.pending) {
                item.online = dir.peers.contains_key(&item.uid);
            }
            p.send(Envelope::with_body(0, Cmd::S2cFriendSync, Code::Ok, &sync));
        }
    }
    pub async fn close(&self) {
        let mut dir = self.dir.lock().await;
        dir.closing = true;
        for p in dir.peers.values() {
            p.close();
        }
        dir.peers.clear();
        dir.membership.clear();
        dir.queue.clear();
        dir.rooms.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn old_disconnect_preserves_new_connection_and_queued_users_can_cancel() {
        let (writer, _) = mpsc::channel(4);
        let lobby = Lobby::new(writer, 2);
        let (old, _rx, _) = Peer::new(1, "one".into());
        let (new, _rx2, _) = Peer::new(1, "one".into());
        lobby.connect(old.clone(), 1).await;
        lobby.matchmaking(&old, true, 2).await.unwrap();
        lobby.connect(new.clone(), 3).await;
        assert!(!lobby.disconnect(&old).await);
        assert!(lobby.active(&new).await);
        lobby.matchmaking(&new, false, 4).await.unwrap();
        assert!(lobby.dir.lock().await.queue.is_empty());
    }
    #[tokio::test]
    async fn four_players_match_once_and_receive_private_deals() {
        let (writer, _jobs) = mpsc::channel(2);
        let lobby = Lobby::new(writer, 2);
        let mut receivers = Vec::new();
        for uid in 1..=4 {
            let (p, rx, _) = Peer::new(uid, uid.to_string());
            receivers.push(rx);
            lobby.connect(p.clone(), 1).await;
            lobby.matchmaking(&p, true, 2).await.unwrap();
        }
        for (seat, rx) in receivers.iter_mut().enumerate() {
            let mut deals = Vec::new();
            while let Ok(env) = rx.try_recv() {
                if env.cmd == Cmd::S2cDeal as i32 {
                    deals.push(env.decode_body::<S2cDeal>().unwrap());
                }
            }
            assert_eq!(deals.len(), 1);
            assert_eq!(deals[0].seat, seat as u32);
        }
        assert_eq!(lobby.dir.lock().await.rooms.len(), 1);
    }
}
