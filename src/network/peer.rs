//! 每条认证连接独享的有界发送队列；慢连接关闭后可请求快照。
use crate::proto::Envelope;
use axum::body::Bytes;
use prost::Message;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{net::IpAddr, sync::Arc};
use tokio::sync::{mpsc, watch};

/// 将信封预先编码为可零拷贝复用的字节缓冲区，供广播与观战多订阅者共享。
pub(crate) fn encode_envelope(env: &Envelope) -> Bytes {
    Bytes::from(env.encode_to_vec())
}

#[cfg(test)]
pub(crate) struct TestInbox(mpsc::Receiver<Bytes>);

#[cfg(test)]
impl TestInbox {
    pub async fn recv(&mut self) -> Option<Envelope> {
        self.0
            .recv()
            .await
            .map(|b| Envelope::decode(b).expect("valid test envelope"))
    }
    pub fn try_recv(&mut self) -> Result<Envelope, mpsc::error::TryRecvError> {
        self.0
            .try_recv()
            .map(|b| Envelope::decode(b).expect("valid test envelope"))
    }
}

#[derive(Clone)]
pub(crate) struct Peer(Arc<Connection>);
struct Connection {
    uid: i64,
    name: String,
    ip: Option<IpAddr>,
    replaced: AtomicBool,
    send: mpsc::Sender<Bytes>,
    closed: watch::Sender<bool>,
}
impl Peer {
    #[cfg(test)]
    pub fn new(uid: i64, name: String) -> (Self, TestInbox, watch::Receiver<bool>) {
        let (peer, rx, end) = Self::from_address(uid, name, None);
        (peer, TestInbox(rx), end)
    }
    pub fn from_address(
        uid: i64,
        name: String,
        ip: Option<IpAddr>,
    ) -> (Self, mpsc::Receiver<Bytes>, watch::Receiver<bool>) {
        let (send, rx) = mpsc::channel(256);
        let (closed, end) = watch::channel(false);
        (
            Self(Arc::new(Connection {
                uid,
                name,
                ip: ip.map(|addr| addr.to_canonical()),
                replaced: AtomicBool::new(false),
                send,
                closed,
            })),
            rx,
            end,
        )
    }
    pub fn uid(&self) -> i64 {
        self.0.uid
    }
    pub fn ip(&self) -> Option<IpAddr> {
        self.0.ip
    }
    pub fn name(&self) -> &str {
        &self.0.name
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn is_closed(&self) -> bool {
        *self.0.closed.borrow()
    }
    pub fn close(&self) {
        self.0.closed.send_replace(true);
    }
    pub fn replace(&self) {
        self.0.replaced.store(true, Ordering::Release);
        self.close();
    }
    pub fn replaced(&self) -> bool {
        self.0.replaced.load(Ordering::Acquire)
    }
    pub fn send(&self, env: Envelope) {
        if self.is_closed() {
            return;
        }
        self.send_encoded(encode_envelope(&env));
    }
    pub fn send_encoded(&self, bytes: Bytes) {
        if self.is_closed() {
            return;
        }
        if let Err(error) = self.0.send.try_send(bytes) {
            let already_closed = self.0.closed.send_replace(true);
            if !already_closed && matches!(error, mpsc::error::TrySendError::Full(_)) {
                tracing::warn!(
                    user_id = self.uid(),
                    "disconnecting slow client with full outgoing queue"
                );
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mapped_ipv4_and_ipv4_have_one_address_for_review() {
        let (a, _, _) =
            Peer::from_address(1, "a".into(), Some("::ffff:127.0.0.1".parse().unwrap()));
        let (b, _, _) = Peer::from_address(2, "b".into(), Some("127.0.0.1".parse().unwrap()));
        assert_eq!(a.ip(), b.ip());
    }
    #[test]
    fn slow_peer_disconnects_without_blocking_other_senders() {
        let (peer, mut rx, closed) = Peer::new(1, String::new());
        let encoded = encode_envelope(&Envelope::default());
        for _ in 0..257 {
            peer.send_encoded(encoded.clone());
        }
        assert!(*closed.borrow());
        assert!(peer.is_closed());
        assert!(rx.try_recv().is_ok());
    }
    #[test]
    fn pre_encoded_broadcast_delivers_identical_payload() {
        let (a, mut arx, _) = Peer::new(1, "a".into());
        let (b, mut brx, _) = Peer::new(2, "b".into());
        let env = Envelope {
            seq: 9,
            cmd: 11,
            code: 0,
            body: b"hi".to_vec(),
        };
        let encoded = encode_envelope(&env);
        a.send_encoded(encoded.clone());
        b.send_encoded(encoded);
        assert_eq!(arx.try_recv().unwrap(), env);
        assert_eq!(brx.try_recv().unwrap(), env);
    }
}
