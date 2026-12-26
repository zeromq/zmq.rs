use crate::backend::DisconnectNotifier;
use crate::codec::{CodecError, FramedIo, Message, ZmqFramedRead, ZmqFramedWrite};
use crate::endpoint::Endpoint;
use crate::error::ZmqResult;
use crate::fair_queue::QueueInner;
use crate::message::ZmqMessage;
use crate::reconnect::{ReconnectConfig, ReconnectHandle};
use crate::transport::AcceptStopHandle;
use crate::util::PeerIdentity;
use crate::{
    MultiPeerBackend, SocketBackend, SocketEvent, SocketOptions, SocketType, TryIntoEndpoint,
};

use async_trait::async_trait;
use bytes::{BufMut, BytesMut};
use futures::channel::mpsc;
use futures::lock::Mutex as AsyncMutex;
use futures::SinkExt;
use parking_lot::Mutex;

use std::collections::HashMap;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;

/// Type of subscription message sent from SUB/XSUB to PUB/XPUB.
/// The discriminant values match the ZMTP wire format.
pub(crate) enum SubscriptionMessageType {
    Unsubscribe = 0,
    Subscribe = 1,
}

/// A connected peer for SUB/XSUB sockets, holding only the send half
/// of the framed I/O since receiving is handled through the fair queue.
pub(crate) struct SubPeer {
    pub(crate) send_queue: Arc<AsyncMutex<Pin<Box<ZmqFramedWrite>>>>,
}

/// Shared backend for [`SubSocket`](crate::SubSocket) and [`XSubSocket`](crate::XSubSocket).
///
/// Manages peer connections, subscription state, and disconnect notifications.
/// When a new peer connects, all current subscriptions are automatically
/// re-sent to ensure the peer receives the full subscription set.
pub(crate) struct SubSocketBackend {
    pub(crate) peers: scc::HashMap<PeerIdentity, SubPeer>,
    fair_queue_inner: Option<Arc<Mutex<QueueInner<ZmqFramedRead, PeerIdentity>>>>,
    socket_type: SocketType,
    socket_options: Arc<SocketOptions>,
    pub(crate) socket_monitor: Mutex<Option<mpsc::Sender<SocketEvent>>>,
    /// How many times each prefix is currently subscribed.
    subs: Mutex<HashMap<Vec<u8>, usize>>,
    /// Notifiers for reconnection tasks - keyed by `peer_id`
    disconnect_notifiers: Mutex<HashMap<PeerIdentity, DisconnectNotifier>>,
}

impl SubSocketBackend {
    pub(crate) fn with_options(
        fair_queue_inner: Option<Arc<Mutex<QueueInner<ZmqFramedRead, PeerIdentity>>>>,
        socket_type: SocketType,
        options: SocketOptions,
    ) -> Self {
        Self {
            peers: scc::HashMap::new(),
            fair_queue_inner,
            socket_type,
            socket_options: Arc::new(options),
            socket_monitor: Mutex::new(None),
            subs: Mutex::new(HashMap::new()),
            disconnect_notifiers: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn create_subs_message(
        subscription: &[u8],
        msg_type: SubscriptionMessageType,
    ) -> ZmqMessage {
        let mut buf = BytesMut::with_capacity(subscription.len() + 1);
        buf.put_u8(msg_type as u8);
        buf.extend_from_slice(subscription);
        buf.freeze().into()
    }

    /// Track a subscription locally so it can be re-sent on reconnection.
    fn remember_subscription(&self, subscription: &[u8]) {
        *self.subs.lock().entry(subscription.to_vec()).or_insert(0) += 1;
    }

    /// Remove one subscription from local tracking.
    ///
    /// Returns `true` if others remain for the same prefix.
    fn forget_subscription(&self, subscription: &[u8]) -> bool {
        let mut subs = self.subs.lock();
        match subs.get_mut(subscription) {
            Some(count) if *count > 1 => {
                *count -= 1;
                true
            }
            _ => {
                subs.remove(subscription);
                false
            }
        }
    }

    /// Add one subscription and send it to all peers.
    ///
    /// Like libzmq, this also sends duplicates: publishers ignore them, but
    /// they are visible to an XPUB peer that uses `ZMQ_XPUB_VERBOSE`.
    pub(crate) async fn subscribe(&self, subscription: &[u8]) -> ZmqResult<()> {
        self.remember_subscription(subscription);
        self.broadcast_subscription(subscription, SubscriptionMessageType::Subscribe)
            .await
    }

    /// Remove one subscription, and tell all peers unless others remain for
    /// this prefix. Publishers do not count duplicates, so an unsubscribe
    /// message would end those as well.
    ///
    /// It is also sent if there was no subscription, so that a call can be
    /// repeated if it failed, was cancelled or missed a connecting peer.
    pub(crate) async fn unsubscribe(&self, subscription: &[u8]) -> ZmqResult<()> {
        if self.forget_subscription(subscription) {
            return Ok(());
        }
        self.broadcast_subscription(subscription, SubscriptionMessageType::Unsubscribe)
            .await
    }

    /// Parse a ZMTP subscription message: a single frame with first byte 0x01
    /// for subscribe or 0x00 for unsubscribe, followed by the prefix.
    ///
    /// Returns `None` for any other message, which should be treated as an
    /// application-level message.
    pub(crate) fn parse_subscription_message(
        message: &ZmqMessage,
    ) -> Option<(SubscriptionMessageType, &[u8])> {
        if message.len() != 1 {
            return None;
        }
        match message.get(0)?.split_first()? {
            (1, prefix) => Some((SubscriptionMessageType::Subscribe, prefix)),
            (0, prefix) => Some((SubscriptionMessageType::Unsubscribe, prefix)),
            _ => None,
        }
    }

    /// Register a notifier to be called when a peer disconnects.
    ///
    /// Used by reconnection tasks to be notified when they should attempt reconnection.
    pub(crate) fn register_disconnect_notifier(
        &self,
        peer_id: PeerIdentity,
        notifier: DisconnectNotifier,
    ) {
        self.disconnect_notifiers.lock().insert(peer_id, notifier);
    }

    /// Build and reliably send a subscription/unsubscription message to all peers.
    pub(crate) async fn broadcast_subscription(
        &self,
        subscription: &[u8],
        msg_type: SubscriptionMessageType,
    ) -> ZmqResult<()> {
        let message = Self::create_subs_message(subscription, msg_type);
        self.broadcast_message_reliably(message).await
    }

    /// Send a control message to all connected peers, awaiting each send.
    ///
    /// Unlike [`fanout_message`](Self::fanout_message), this uses async send
    /// which applies backpressure and returns errors on failure — suitable for
    /// subscription messages that must be delivered reliably.
    pub(crate) async fn broadcast_message_reliably(&self, message: ZmqMessage) -> ZmqResult<()> {
        self.broadcast_control_message(message).await
    }

    /// Send an application message to all connected peers.
    ///
    /// Peers with broken pipes are collected and disconnected after the
    /// iteration completes.
    pub(crate) async fn fanout_message(&self, message: ZmqMessage) -> ZmqResult<()> {
        if message.is_empty() {
            return Ok(());
        }

        let mut targets = Vec::new();
        let mut iter = self.peers.begin_async().await;
        while let Some(peer) = iter {
            targets.push((peer.key().clone(), peer.send_queue.clone()));
            iter = peer.next_async().await;
        }

        let mut dead_peers = Vec::new();
        for (peer_id, send_queue) in targets {
            let res = send_queue
                .lock()
                .await
                .as_mut()
                .send(Message::Message(message.clone()))
                .await;
            match res {
                Ok(()) => {}
                Err(CodecError::Io(e)) => {
                    if e.kind() == ErrorKind::BrokenPipe {
                        dead_peers.push(peer_id);
                    } else {
                        log::error!("Error sending message: {:?}", e);
                    }
                }
                Err(e) => {
                    log::error!("Error sending message: {:?}", e);
                    return Err(e.into());
                }
            }
        }

        for peer_id in dead_peers {
            self.peer_disconnected(&peer_id);
        }

        Ok(())
    }

    /// Collect all current subscriptions as ZMTP subscribe messages,
    /// ready to be sent to a newly connected peer.
    fn subscription_messages(&self) -> Vec<ZmqMessage> {
        self.subs
            .lock()
            .keys()
            .map(|subscription| {
                Self::create_subs_message(subscription, SubscriptionMessageType::Subscribe)
            })
            .collect()
    }

    /// Reliably send a message to every connected peer using async send.
    async fn broadcast_control_message(&self, message: ZmqMessage) -> ZmqResult<()> {
        let mut targets = Vec::new();
        let mut iter = self.peers.begin_async().await;
        while let Some(peer) = iter {
            targets.push((peer.key().clone(), peer.send_queue.clone()));
            iter = peer.next_async().await;
        }

        let mut dead_peers = Vec::new();
        let mut first_error = None;
        for (peer_id, send_queue) in targets {
            let result = send_queue
                .lock()
                .await
                .as_mut()
                .send(Message::Message(message.clone()))
                .await;
            match result {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        &e,
                        CodecError::Io(io_error) if io_error.kind() == ErrorKind::BrokenPipe
                    ) =>
                {
                    dead_peers.push(peer_id);
                    first_error.get_or_insert(e.into());
                }
                Err(e) => {
                    log::error!(
                        "Error sending control message to peer {:?}: {:?}",
                        peer_id,
                        e
                    );
                    first_error.get_or_insert(e.into());
                }
            }
        }

        for peer_id in dead_peers {
            self.peer_disconnected(&peer_id);
        }

        first_error.map_or(Ok(()), Err)
    }
}

impl SocketBackend for SubSocketBackend {
    fn socket_type(&self) -> SocketType {
        self.socket_type
    }

    fn socket_options(&self) -> &Arc<SocketOptions> {
        &self.socket_options
    }

    fn shutdown(&self) {
        self.peers.clear_sync();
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
impl MultiPeerBackend for SubSocketBackend {
    async fn peer_connected(self: Arc<Self>, peer_id: &PeerIdentity, io: FramedIo) {
        if let Err(error) = self.try_peer_connected(peer_id, io).await {
            log::error!(
                "Failed to send subscription to peer {:?}: {:?}",
                peer_id,
                error
            );
        }
    }

    async fn try_peer_connected(
        self: Arc<Self>,
        peer_id: &PeerIdentity,
        io: FramedIo,
    ) -> ZmqResult<()> {
        let (recv_queue, mut send_queue) = io.into_parts();

        for message in self.subscription_messages() {
            send_queue.send(Message::Message(message)).await?;
        }

        self.peers
            .upsert_async(
                peer_id.clone(),
                SubPeer {
                    send_queue: Arc::new(AsyncMutex::new(Box::pin(send_queue))),
                },
            )
            .await;

        if let Some(inner) = &self.fair_queue_inner {
            inner.lock().insert(peer_id.clone(), recv_queue);
        }
        Ok(())
    }

    fn peer_disconnected(&self, peer_id: &PeerIdentity) {
        if let Some(monitor) = self.monitor().lock().as_mut() {
            let _ = monitor.try_send(SocketEvent::Disconnected(peer_id.clone()));
        }

        self.peers.remove_sync(peer_id);
        if let Some(inner) = &self.fair_queue_inner {
            inner.lock().remove(peer_id);
        }

        // Notify reconnection task if registered
        if let Some(mut notifier) = self.disconnect_notifiers.lock().remove(peer_id) {
            // Use try_send to avoid blocking - if channel is full, the reconnect task
            // will eventually notice the peer is gone
            let _ = notifier.try_send(peer_id.clone());
        }
    }
}

/// Connects to the given endpoint with automatic reconnection support.
///
/// Performs the initial connection, then spawns a background task that will
/// automatically reconnect if the connection is lost. On reconnection,
/// subscriptions are automatically re-sent to the peer.
pub(crate) async fn connect_with_reconnect(
    backend: Arc<SubSocketBackend>,
    reconnect_handles: &mut Vec<ReconnectHandle>,
    endpoint: &str,
) -> ZmqResult<()> {
    let endpoint = TryIntoEndpoint::try_into(endpoint)?;
    let connect_timeout = backend.socket_options().connect_timeout;

    // Initial connection
    let (socket, resolved_endpoint, peer_id) =
        crate::util::run_with_timeout(connect_timeout, async {
            let (mut socket, resolved_endpoint) = crate::util::connect_forever(
                endpoint.clone(),
                Arc::clone(backend.socket_options()),
            )
            .await?;
            let peer_id = crate::util::peer_handshake(
                &mut socket,
                backend.clone() as Arc<dyn MultiPeerBackend>,
            )
            .await?;
            Ok((socket, resolved_endpoint, peer_id))
        })
        .await?;
    backend.clone().try_peer_connected(&peer_id, socket).await?;

    // Emit Connected event
    if let Some(monitor) = backend.monitor().lock().as_mut() {
        let _ = monitor.try_send(SocketEvent::Connected(resolved_endpoint, peer_id.clone()));
    }

    // Create a closure that registers disconnect notifiers with the backend
    let backend_for_closure = backend.clone();
    let register_fn: crate::reconnect::RegisterDisconnectFn = Box::new(move |peer_id, notifier| {
        backend_for_closure.register_disconnect_notifier(peer_id, notifier);
    });

    // Spawn reconnection task
    let reconnect_handle = crate::reconnect::spawn_reconnect_task(
        endpoint,
        backend as Arc<dyn MultiPeerBackend>,
        peer_id,
        register_fn,
        ReconnectConfig::default(),
    );
    reconnect_handles.push(reconnect_handle);

    Ok(())
}

/// Type alias for the bind map shared by SUB and XSUB sockets.
pub(crate) type SocketBinds = HashMap<Endpoint, AcceptStopHandle>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::async_rt;
    use futures::{AsyncWrite, FutureExt};
    use std::io;
    use std::task::{Context, Poll};

    /// A connection whose next write can be made to fail or to wait.
    #[derive(Clone, Default)]
    struct Connection(Arc<Mutex<ConnectionState>>);

    #[derive(Default)]
    struct ConnectionState {
        written: Vec<u8>,
        fail_once: bool,
        wait_once: bool,
    }

    impl AsyncWrite for Connection {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            let mut state = self.0.lock();
            if std::mem::take(&mut state.wait_once) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if std::mem::take(&mut state.fail_once) {
                return Poll::Ready(Err(ErrorKind::TimedOut.into()));
            }
            state.written.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl Connection {
        async fn connect(&self, backend: &Arc<SubSocketBackend>) {
            let io = FramedIo::new(
                Box::new(futures::io::empty()),
                Box::new(self.clone()),
                backend.socket_options().clone(),
            );
            let peer_id = PeerIdentity::new();
            backend
                .clone()
                .try_peer_connected(&peer_id, io)
                .await
                .unwrap();
        }

        fn is_unsubscribed(&self) -> bool {
            self.0.lock().written.ends_with(b"\x00\x02\x00A")
        }
    }

    fn test_backend() -> Arc<SubSocketBackend> {
        Arc::new(SubSocketBackend::with_options(
            None,
            SocketType::SUB,
            SocketOptions::default(),
        ))
    }

    #[async_rt::test]
    async fn test_unsubscribe_can_be_repeated_after_an_error() {
        let backend = test_backend();
        let (healthy, failing) = (Connection::default(), Connection::default());
        healthy.connect(&backend).await;
        failing.connect(&backend).await;
        backend.subscribe(b"A").await.unwrap();

        failing.0.lock().fail_once = true;
        assert!(backend.unsubscribe(b"A").await.is_err());
        assert!(healthy.is_unsubscribed());
        assert!(!failing.is_unsubscribed());

        backend.unsubscribe(b"A").await.unwrap();
        assert!(failing.is_unsubscribed());
    }

    #[async_rt::test]
    async fn test_unsubscribe_can_be_repeated_after_cancellation() {
        let backend = test_backend();
        let connection = Connection::default();
        connection.connect(&backend).await;
        backend.subscribe(b"A").await.unwrap();

        connection.0.lock().wait_once = true;
        assert!(backend.unsubscribe(b"A").now_or_never().is_none());
        assert!(!connection.is_unsubscribed());

        backend.unsubscribe(b"A").await.unwrap();
        assert!(connection.is_unsubscribed());
    }

    #[async_rt::test]
    async fn test_unsubscribe_can_be_repeated_after_a_peer_missed_it() {
        let backend = test_backend();
        backend.subscribe(b"A").await.unwrap();

        // The peer is not registered yet while its subscriptions are sent.
        let connection = Connection::default();
        connection.0.lock().wait_once = true;
        let mut connecting = Box::pin(connection.connect(&backend));
        assert!(connecting.as_mut().now_or_never().is_none());
        backend.unsubscribe(b"A").await.unwrap();
        connecting.await;
        assert!(!connection.is_unsubscribed());

        backend.unsubscribe(b"A").await.unwrap();
        assert!(connection.is_unsubscribed());
    }
}
