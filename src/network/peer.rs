//! 每条认证连接独享的有界发送队列；慢连接关闭后可请求快照。
use crate::proto::Envelope;
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

#[derive(Clone)]
pub(crate) struct Peer(Arc<Connection>);
struct Connection {
    uid: i64,
    name: String,
    send: mpsc::Sender<Envelope>,
    closed: watch::Sender<bool>,
}
impl Peer {
    pub fn new(uid: i64, name: String) -> (Self, mpsc::Receiver<Envelope>, watch::Receiver<bool>) {
        let (send, rx) = mpsc::channel(256);
        let (closed, end) = watch::channel(false);
        (
            Self(Arc::new(Connection {
                uid,
                name,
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
    pub fn name(&self) -> &str {
        &self.0.name
    }
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    pub fn close(&self) {
        self.0.closed.send_replace(true);
    }
    pub fn send(&self, env: Envelope) {
        if *self.0.closed.borrow() {
            return;
        }
        if let Err(error) = self.0.send.try_send(env) {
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
    fn slow_peer_disconnects_without_blocking_other_senders() {
        let (peer, mut rx, closed) = Peer::new(1, String::new());
        for _ in 0..257 {
            peer.send(Envelope::default());
        }
        assert!(*closed.borrow());
        assert!(rx.try_recv().is_ok());
    }
}
