use crate::codec::*;
use crate::endpoint::Endpoint;
use crate::error::ZmqResult;
use crate::fair_queue::{FairQueue, QueueInner};
use crate::message::*;
use crate::sub_backend::{SubSocketBackend, SubscriptionMessageType};
use crate::transport::AcceptStopHandle;
use crate::util::PeerIdentity;
use crate::{CaptureSocket, SocketOptions};
use crate::{
    MultiPeerBackend, Socket, SocketBackend, SocketEvent, SocketRecv, SocketSend, SocketType,
    ZmqError,
};

use async_trait::async_trait;
use futures::channel::mpsc;
use futures::lock::Mutex as AsyncMutex;
use futures::{select_biased, FutureExt, SinkExt, StreamExt};
use parking_lot::Mutex;

use std::collections::HashMap;
use std::io::ErrorKind;
use std::pin::Pin;
use std::sync::Arc;

pub(crate) struct XPubSubscriber {
    /// Sorted and without duplicates, see `Subscriber` in `pub.rs`.
    pub(crate) subscriptions: Vec<Vec<u8>>,
    pub(crate) send_queue: Arc<AsyncMutex<Pin<Box<ZmqFramedWrite>>>>,
}

pub(crate) struct XPubSocketBackend {
    subscribers: scc::HashMap<PeerIdentity, XPubSubscriber>,
    /// How many peers are subscribed to each prefix. The application is told
    /// about the first subscribe and the last unsubscribe only.
    subscription_counts: Mutex<HashMap<Vec<u8>, usize>>,
    notifications: mpsc::UnboundedSender<ZmqMessage>,
    fair_queue_inner: Arc<Mutex<QueueInner<ZmqFramedRead, PeerIdentity>>>,
    socket_monitor: Mutex<Option<mpsc::Sender<SocketEvent>>>,
    socket_options: Arc<SocketOptions>,
}

impl XPubSocketBackend {
    /// Record that one more peer is subscribed to `prefix`.
    fn count_subscribe(&self, prefix: &[u8]) {
        let mut counts = self.subscription_counts.lock();
        let count = counts.entry(prefix.to_vec()).or_insert(0);
        *count += 1;
        if *count == 1 {
            self.notify(prefix, SubscriptionMessageType::Subscribe);
        }
    }

    /// Record that one peer is no longer subscribed to `prefix`.
    fn count_unsubscribe(&self, prefix: &[u8]) {
        let mut counts = self.subscription_counts.lock();
        if let Some(count) = counts.get_mut(prefix) {
            *count -= 1;
            if *count == 0 {
                counts.remove(prefix);
                self.notify(prefix, SubscriptionMessageType::Unsubscribe);
            }
        }
    }

    /// Queue a subscription change for the application. Must be called with
    /// `subscription_counts` locked, so that changes are queued in order.
    fn notify(&self, prefix: &[u8], msg_type: SubscriptionMessageType) {
        let message = SubSocketBackend::create_subs_message(prefix, msg_type);
        // This only fails once the socket is dropped.
        let _ = self.notifications.unbounded_send(message);
    }

    /// Apply a subscription message from a peer.
    ///
    /// Returns the message if it is an application message instead.
    fn message_received(&self, peer_id: &PeerIdentity, message: ZmqMessage) -> Option<ZmqMessage> {
        let Some((msg_type, prefix)) = SubSocketBackend::parse_subscription_message(&message)
        else {
            return Some(message);
        };
        let mut entry = self.subscribers.get_sync(peer_id)?;
        let index = entry
            .subscriptions
            .binary_search_by(|s| s.as_slice().cmp(prefix));
        match (msg_type, index) {
            (SubscriptionMessageType::Subscribe, Err(index)) => {
                entry.subscriptions.insert(index, prefix.to_vec());
                self.count_subscribe(prefix);
            }
            (SubscriptionMessageType::Unsubscribe, Ok(index)) => {
                entry.subscriptions.remove(index);
                self.count_unsubscribe(prefix);
            }
            // A duplicate, or an unsubscribe without a subscription.
            _ => {}
        }
        None
    }

    fn subscriber_removed(&self, subscriber: &XPubSubscriber) {
        for prefix in &subscriber.subscriptions {
            self.count_unsubscribe(prefix);
        }
    }
}

impl SocketBackend for XPubSocketBackend {
    fn socket_type(&self) -> SocketType {
        SocketType::XPUB
    }

    fn socket_options(&self) -> &Arc<SocketOptions> {
        &self.socket_options
    }

    fn shutdown(&self) {
        self.subscribers.clear_sync();
    }

    fn monitor(&self) -> &Mutex<Option<mpsc::Sender<SocketEvent>>> {
        &self.socket_monitor
    }
}

#[async_trait]
impl MultiPeerBackend for XPubSocketBackend {
    async fn peer_connected(self: Arc<Self>, peer_id: &PeerIdentity, io: FramedIo) {
        let (recv_queue, send_queue) = io.into_parts();

        let replaced = self
            .subscribers
            .upsert_async(
                peer_id.clone(),
                XPubSubscriber {
                    subscriptions: vec![],
                    send_queue: Arc::new(AsyncMutex::new(Box::pin(send_queue))),
                },
            )
            .await;
        if let Some(subscriber) = replaced {
            self.subscriber_removed(&subscriber);
        }

        self.fair_queue_inner
            .lock()
            .insert(peer_id.clone(), recv_queue);
    }

    fn peer_disconnected(&self, peer_id: &PeerIdentity) {
        log::info!("Client disconnected {:?}", peer_id);
        if let Some((_, subscriber)) = self.subscribers.remove_sync(peer_id) {
            self.subscriber_removed(&subscriber);
        }
        self.fair_queue_inner.lock().remove(peer_id);
    }
}

pub struct XPubSocket {
    pub(crate) backend: Arc<XPubSocketBackend>,
    fair_queue: FairQueue<ZmqFramedRead, PeerIdentity>,
    notifications: mpsc::UnboundedReceiver<ZmqMessage>,
    binds: HashMap<Endpoint, AcceptStopHandle>,
}

impl Drop for XPubSocket {
    fn drop(&mut self) {
        self.backend.shutdown();
    }
}

#[async_trait]
impl SocketSend for XPubSocket {
    async fn send(&mut self, message: ZmqMessage) -> ZmqResult<()> {
        let first_frame = match message.get(0) {
            Some(frame) => frame,
            None => return Ok(()), // Empty message, nothing to publish
        };
        let mut targets = Vec::new();
        let mut iter = self.backend.subscribers.begin_async().await;
        while let Some(subscriber) = iter {
            if subscriber.subscriptions.iter().any(|sub_filter| {
                sub_filter.len() <= first_frame.len()
                    && sub_filter.as_slice() == &first_frame[0..sub_filter.len()]
            }) {
                targets.push((subscriber.key().clone(), subscriber.send_queue.clone()));
            }
            iter = subscriber.next_async().await;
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
        for peer in dead_peers {
            self.backend.peer_disconnected(&peer);
        }
        Ok(())
    }
}

#[async_trait]
impl SocketRecv for XPubSocket {
    async fn recv(&mut self) -> ZmqResult<ZmqMessage> {
        loop {
            let received = select_biased! {
                notification = self.notifications.select_next_some() => return Ok(notification),
                received = self.fair_queue.next().fuse() => received,
            };
            match received {
                Some((peer_id, Ok(Message::Message(message)))) => {
                    // A subscription message comes back as a notification if
                    // the application has to know about it.
                    if let Some(message) = self.backend.message_received(&peer_id, message) {
                        return Ok(message);
                    }
                }
                Some((_peer_id, Ok(_msg))) => {
                    // Ignore non-message frames
                }
                Some((peer_id, Err(e))) => {
                    self.backend.peer_disconnected(&peer_id);
                    return Err(e.into());
                }
                None => {
                    return Err(ZmqError::NoMessage);
                }
            }
        }
    }
}

impl CaptureSocket for XPubSocket {}

#[async_trait]
impl Socket for XPubSocket {
    fn with_options(options: SocketOptions) -> Self {
        let mut fair_queue = FairQueue::new(true);
        let (notification_sender, notifications) = mpsc::unbounded();
        let backend = Arc::new(XPubSocketBackend {
            subscribers: scc::HashMap::new(),
            subscription_counts: Mutex::new(HashMap::new()),
            notifications: notification_sender,
            fair_queue_inner: fair_queue.inner(),
            socket_monitor: Mutex::new(None),
            socket_options: Arc::new(options),
        });

        let backend_weak = Arc::downgrade(&backend);
        fair_queue.set_on_disconnect(move |peer_id: PeerIdentity| {
            if let Some(backend) = backend_weak.upgrade() {
                backend.peer_disconnected(&peer_id);
            }
        });

        Self {
            backend,
            fair_queue,
            notifications,
            binds: HashMap::new(),
        }
    }

    fn backend(&self) -> Arc<dyn MultiPeerBackend> {
        self.backend.clone()
    }

    fn binds(&mut self) -> &mut HashMap<Endpoint, AcceptStopHandle> {
        &mut self.binds
    }

    fn monitor(&mut self) -> mpsc::Receiver<SocketEvent> {
        let (sender, receiver) = mpsc::channel(1024);
        self.backend.socket_monitor.lock().replace(sender);
        receiver
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::async_rt;
    use crate::util::tests::{
        test_bind_to_any_port_helper, test_bind_to_unspecified_interface_helper,
    };
    use crate::ZmqResult;
    use std::net::IpAddr;

    #[async_rt::test]
    async fn test_bind_to_any_port() -> ZmqResult<()> {
        let s = XPubSocket::new();
        test_bind_to_any_port_helper(s).await
    }

    #[async_rt::test]
    async fn test_bind_to_any_ipv4_interface() -> ZmqResult<()> {
        let any_ipv4: IpAddr = "0.0.0.0".parse().unwrap();
        let s = XPubSocket::new();
        test_bind_to_unspecified_interface_helper(any_ipv4, s, 4020).await
    }

    #[async_rt::test]
    async fn test_bind_to_any_ipv6_interface() -> ZmqResult<()> {
        let any_ipv6: IpAddr = "::".parse().unwrap();
        let s = XPubSocket::new();
        test_bind_to_unspecified_interface_helper(any_ipv6, s, 4030).await
    }
}
