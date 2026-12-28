use crate::async_rt;
use crate::codec::{FramedIo, Message, ZmqFramedRead};
use crate::fair_queue::QueueInner;
use crate::util::PeerIdentity;
use crate::write_queue::write_message_queue;
use crate::{
    MultiPeerBackend, SocketBackend, SocketEvent, SocketOptions, SocketType, ZmqError, ZmqResult,
};

use async_trait::async_trait;
use futures::channel::mpsc;
use futures::lock::Mutex as AsyncMutex;
use futures::SinkExt;
use parking_lot::Mutex;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Weak};

/// Sender for notifying reconnection tasks when a peer disconnects.
pub(crate) type DisconnectNotifier = mpsc::Sender<PeerIdentity>;
const PEER_SEND_QUEUE_CAPACITY: usize = 100_000;

pub(crate) struct Peer {
    peer_id: PeerIdentity,
    /// Shared by all sends to the peer: each clone of a `Sender` would add a slot to the queue.
    send_queue: AsyncMutex<mpsc::Sender<Message>>,
}

/// Connected peers, each both in `by_id` and in `round_robin`.
#[derive(Default)]
struct Peers {
    by_id: HashMap<PeerIdentity, Arc<Peer>>,
    round_robin: VecDeque<Arc<Peer>>,
}

impl Peers {
    fn insert(&mut self, peer: Arc<Peer>) {
        self.remove(&peer.peer_id);
        self.by_id.insert(peer.peer_id.clone(), peer.clone());
        self.round_robin.push_back(peer);
    }

    fn remove(&mut self, peer_id: &PeerIdentity) -> bool {
        self.round_robin.retain(|peer| peer.peer_id != *peer_id);
        self.by_id.remove(peer_id).is_some()
    }

    /// Returns the peer whose turn it is and moves it to the end of the rotation.
    fn next_round_robin(&mut self) -> Option<Arc<Peer>> {
        let peer = self.round_robin.pop_front()?;
        self.round_robin.push_back(peer.clone());
        Some(peer)
    }
}

pub(crate) struct GenericSocketBackend {
    peers: Mutex<Peers>,
    fair_queue_inner: Option<Arc<Mutex<QueueInner<ZmqFramedRead, PeerIdentity>>>>,
    socket_type: SocketType,
    socket_options: Arc<SocketOptions>,
    pub(crate) socket_monitor: Mutex<Option<mpsc::Sender<SocketEvent>>>,
    /// Notifiers for reconnection tasks - keyed by `peer_id`
    disconnect_notifiers: Mutex<HashMap<PeerIdentity, DisconnectNotifier>>,
}

impl GenericSocketBackend {
    pub(crate) fn with_options(
        fair_queue_inner: Option<Arc<Mutex<QueueInner<ZmqFramedRead, PeerIdentity>>>>,
        socket_type: SocketType,
        options: SocketOptions,
    ) -> Self {
        Self {
            peers: Mutex::new(Peers::default()),
            fair_queue_inner,
            socket_type,
            socket_options: Arc::new(options),
            socket_monitor: Mutex::new(None),
            disconnect_notifiers: Mutex::new(HashMap::new()),
        }
    }

    /// Register a notifier to be called when a peer disconnects.
    ///
    /// Used by reconnection tasks to be notified when they should attempt reconnection.
    #[allow(dead_code)] // Will be used when reconnection is added to more socket types
    pub(crate) fn register_disconnect_notifier(
        &self,
        peer_id: PeerIdentity,
        notifier: DisconnectNotifier,
    ) {
        self.disconnect_notifiers.lock().insert(peer_id, notifier);
    }

    /// Unregister a disconnect notifier for a peer.
    #[allow(dead_code)] // Will be used when reconnection is added to more socket types
    pub(crate) fn unregister_disconnect_notifier(&self, peer_id: &PeerIdentity) {
        self.disconnect_notifiers.lock().remove(peer_id);
    }

    /// Registers a peer. The returned reference does not keep its send queue open.
    pub(crate) fn insert_peer(
        &self,
        peer_id: PeerIdentity,
        send_queue: mpsc::Sender<Message>,
    ) -> Weak<Peer> {
        let peer = Arc::new(Peer {
            peer_id,
            send_queue: AsyncMutex::new(send_queue),
        });
        let weak_peer = Arc::downgrade(&peer);
        self.peers.lock().insert(peer);
        weak_peer
    }

    pub(crate) async fn send_round_robin(&self, message: Message) -> ZmqResult<()> {
        let Some(peer) = self.peers.lock().next_round_robin() else {
            return Err(match message {
                Message::Greeting(_) => ZmqError::Socket("Sending greeting is not supported"),
                Message::Command(_) => ZmqError::Socket("Sending commands is not supported"),
                Message::Message(message) => ZmqError::ReturnToSender {
                    reason: "Not connected to peers. Unable to send messages",
                    message,
                },
            });
        };
        self.queue_message(&peer, message).await
    }

    pub(crate) async fn send_to_peer(
        &self,
        peer_id: &PeerIdentity,
        message: Message,
    ) -> ZmqResult<()> {
        let Some(peer) = self.peers.lock().by_id.get(peer_id).cloned() else {
            return Err(ZmqError::Other("Destination client not found by identity"));
        };
        self.queue_message(&peer, message).await
    }

    async fn queue_message(&self, peer: &Arc<Peer>, message: Message) -> ZmqResult<()> {
        // `send` would also wait after queueing, so a cancelled send could still be delivered.
        let result = peer.send_queue.lock().await.feed(message).await;
        result.map_err(|error| {
            self.connection_failed(peer);
            error.into()
        })
    }

    /// Removes the peer unless a newer connection has taken over its identity.
    fn connection_failed(&self, peer: &Arc<Peer>) {
        {
            let mut peers = self.peers.lock();
            match peers.by_id.get(&peer.peer_id) {
                Some(current) if Arc::ptr_eq(current, peer) => peers.remove(&peer.peer_id),
                _ => return,
            };
        }
        self.finish_disconnect(&peer.peer_id, true);
    }

    fn finish_disconnect(&self, peer_id: &PeerIdentity, peer_removed: bool) {
        match &self.fair_queue_inner {
            None => {}
            Some(inner) => {
                inner.lock().remove(peer_id);
            }
        };

        if peer_removed {
            if let Some(monitor) = self.monitor().lock().as_mut() {
                let _ = monitor.try_send(SocketEvent::Disconnected(peer_id.clone()));
            }
        }

        // Notify reconnection task if registered
        if let Some(mut notifier) = self.disconnect_notifiers.lock().remove(peer_id) {
            // Use try_send to avoid blocking - if channel is full, the reconnect task
            // will eventually notice the peer is gone
            let _ = notifier.try_send(peer_id.clone());
        }
    }
}

impl SocketBackend for GenericSocketBackend {
    fn socket_type(&self) -> SocketType {
        self.socket_type
    }

    fn socket_options(&self) -> &Arc<SocketOptions> {
        &self.socket_options
    }

    fn shutdown(&self) {
        *self.peers.lock() = Peers::default();
        // Clear fair_queue streams to ensure TCP connections are closed
        // even when reconnect tasks still hold Arc references to the backend
        if let Some(inner) = &self.fair_queue_inner {
            inner.lock().clear();
        }
    }

    fn monitor(&self) -> &Mutex<Option<mpsc::Sender<SocketEvent>>> {
        &self.socket_monitor
    }
}

#[async_trait]
impl MultiPeerBackend for GenericSocketBackend {
    async fn peer_connected(self: Arc<Self>, peer_id: &PeerIdentity, io: FramedIo) {
        let (recv_queue, send_queue) = io.into_parts();
        let (queue_sender, queue_receiver) = mpsc::channel(PEER_SEND_QUEUE_CAPACITY);
        let peer = self.insert_peer(peer_id.clone(), queue_sender);
        let writer_backend = self.clone();
        let writer_peer_id = peer_id.clone();
        async_rt::task::spawn(async move {
            if let Err(error) = write_message_queue(queue_receiver, send_queue).await {
                log::debug!(
                    "Error sending message to peer {:?}: {:?}",
                    writer_peer_id,
                    error
                );
                if let Some(peer) = peer.upgrade() {
                    writer_backend.connection_failed(&peer);
                }
            }
        });
        match &self.fair_queue_inner {
            None => {}
            Some(inner) => {
                inner.lock().insert(peer_id.clone(), recv_queue);
            }
        };
    }

    fn peer_disconnected(&self, peer_id: &PeerIdentity) {
        let peer_removed = self.peers.lock().remove(peer_id);
        self.finish_disconnect(peer_id, peer_removed);
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "tokio-runtime")]
    mod slow_peer;

    use super::*;
    use crate::ZmqMessage;

    use bytes::Bytes;
    use futures::StreamExt;

    fn message_with_frame(frame: &'static [u8]) -> Message {
        Message::Message(ZmqMessage::from(Bytes::from_static(frame)))
    }

    fn first_frame(message: Message) -> Bytes {
        let Message::Message(message) = message else {
            panic!("unexpected queued message type");
        };
        message.get(0).expect("message frame").clone()
    }

    fn insert_peer(
        backend: &GenericSocketBackend,
        peer_id: PeerIdentity,
    ) -> (PeerIdentity, mpsc::Receiver<Message>) {
        let (send_queue, recv_queue) = mpsc::channel(8);
        backend.insert_peer(peer_id.clone(), send_queue);
        (peer_id, recv_queue)
    }

    #[crate::async_rt::test]
    async fn test_send_round_robin_reaches_the_only_peer() {
        let backend =
            GenericSocketBackend::with_options(None, SocketType::PUSH, SocketOptions::default());
        let (_peer_id, mut recv_queue) = insert_peer(&backend, "peer-a".parse().expect("peer id"));

        backend
            .send_round_robin(message_with_frame(b"payload"))
            .await
            .expect("send to the only peer");

        let queued = recv_queue.next().await.expect("queued message");
        assert_eq!(Bytes::from_static(b"payload"), first_frame(queued));
    }

    #[crate::async_rt::test]
    async fn test_send_to_peer_reaches_the_matching_identity() {
        let backend =
            GenericSocketBackend::with_options(None, SocketType::ROUTER, SocketOptions::default());
        let (peer_id, mut recv_queue) =
            insert_peer(&backend, "router-peer".parse().expect("peer id"));

        backend
            .send_to_peer(&peer_id, message_with_frame(b"routed"))
            .await
            .expect("send to peer");

        let queued = recv_queue.next().await.expect("queued message");
        assert_eq!(Bytes::from_static(b"routed"), first_frame(queued));
    }

    #[crate::async_rt::test]
    async fn test_send_to_peer_routes_by_identity_with_multiple_peers() {
        let backend =
            GenericSocketBackend::with_options(None, SocketType::ROUTER, SocketOptions::default());
        let (_first_peer_id, mut first_recv_queue) =
            insert_peer(&backend, "router-peer-a".parse().expect("peer id"));
        let (second_peer_id, mut second_recv_queue) =
            insert_peer(&backend, "router-peer-b".parse().expect("peer id"));

        backend
            .send_to_peer(&second_peer_id, message_with_frame(b"routed-b"))
            .await
            .expect("send to selected peer");

        assert!(first_recv_queue.try_recv().is_err());
        let queued = second_recv_queue.next().await.expect("queued message");
        assert_eq!(Bytes::from_static(b"routed-b"), first_frame(queued));
    }

    #[crate::async_rt::test]
    async fn test_send_round_robin_waits_when_the_peer_queue_is_full() {
        let backend =
            GenericSocketBackend::with_options(None, SocketType::PUSH, SocketOptions::default());
        let peer_id: PeerIdentity = "full-peer".parse().expect("peer id");
        let (mut send_queue, mut recv_queue) = mpsc::channel(1);
        send_queue
            .try_send(message_with_frame(b"prefilled"))
            .expect("prefill peer queue");
        backend.insert_peer(peer_id.clone(), send_queue);

        let send_future = backend.send_round_robin(message_with_frame(b"after-full"));
        let recv_future = async {
            let first = recv_queue.next().await.expect("prefilled message");
            let second = recv_queue
                .next()
                .await
                .expect("message sent after capacity frees");
            (first, second)
        };

        let (send_result, (first, second)) = futures::join!(send_future, recv_future);

        send_result.expect("send waits for queue capacity");
        assert_eq!(Bytes::from_static(b"prefilled"), first_frame(first));
        assert_eq!(Bytes::from_static(b"after-full"), first_frame(second));
    }

    #[crate::async_rt::test]
    async fn test_send_to_a_closed_queue_removes_the_peer() {
        let backend =
            GenericSocketBackend::with_options(None, SocketType::PUSH, SocketOptions::default());
        let peer_id: PeerIdentity = "closed-peer".parse().expect("peer id");
        let (send_queue, recv_queue) = mpsc::channel(1);
        drop(recv_queue);
        backend.insert_peer(peer_id.clone(), send_queue);

        let error = backend
            .send_round_robin(message_with_frame(b"lost"))
            .await
            .expect_err("closed queue should fail");

        assert!(matches!(error, ZmqError::BufferFull(_)));
        assert!(backend.peers.lock().by_id.is_empty());
        assert!(backend.peers.lock().round_robin.is_empty());
    }

    #[crate::async_rt::test]
    async fn test_peer_disconnected_emits_one_monitor_event() {
        let backend =
            GenericSocketBackend::with_options(None, SocketType::ROUTER, SocketOptions::default());
        let (monitor_sender, mut monitor_receiver) = mpsc::channel(8);
        backend.socket_monitor.lock().replace(monitor_sender);
        let (peer_id, _recv_queue) =
            insert_peer(&backend, "monitor-peer".parse().expect("peer id"));

        backend.peer_disconnected(&peer_id);

        let event = monitor_receiver.next().await.expect("disconnect event");
        assert!(matches!(
            event,
            SocketEvent::Disconnected(disconnected_peer) if disconnected_peer == peer_id
        ));

        backend.peer_disconnected(&peer_id);
        assert!(monitor_receiver.try_recv().is_err());
    }
}
