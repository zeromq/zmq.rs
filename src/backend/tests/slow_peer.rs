//! Sends that wait for a peer whose queue is full.

use super::*;

use futures::AsyncWrite;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

#[derive(Clone, Copy)]
enum Transport {
    Blocked,
    Open,
    Broken,
}

struct TransportState {
    transport: Transport,
    waker: Option<Waker>,
    written: Vec<u8>,
}

/// The write half of a connection whose state the test controls.
#[derive(Clone)]
struct ControlledWrite(Arc<Mutex<TransportState>>);

impl ControlledWrite {
    fn new(transport: Transport) -> Self {
        Self(Arc::new(Mutex::new(TransportState {
            transport,
            waker: None,
            written: Vec::new(),
        })))
    }

    fn set(&self, transport: Transport) {
        let mut state = self.0.lock();
        state.transport = transport;
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn count(&self, payload: &[u8]) -> usize {
        let state = self.0.lock();
        state
            .written
            .windows(payload.len())
            .filter(|window| *window == payload)
            .count()
    }
}

impl AsyncWrite for ControlledWrite {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut state = self.0.lock();
        match state.transport {
            Transport::Blocked => {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
            Transport::Open => {
                state.written.extend_from_slice(buf);
                Poll::Ready(Ok(buf.len()))
            }
            Transport::Broken => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn push_backend() -> Arc<GenericSocketBackend> {
    Arc::new(GenericSocketBackend::with_options(
        None,
        SocketType::PUSH,
        SocketOptions::default(),
    ))
}

async fn connect(
    backend: &Arc<GenericSocketBackend>,
    peer_id: &str,
    write: &ControlledWrite,
) -> PeerIdentity {
    let peer_id: PeerIdentity = peer_id.parse().expect("peer id");
    let io = FramedIo::new(
        Box::new(futures::io::empty()),
        Box::new(write.clone()),
        backend.socket_options().clone(),
    );
    backend.clone().peer_connected(&peer_id, io).await;
    peer_id
}

async fn let_other_tasks_run() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// Sends to `peer_id` until its queue stays full although its writer task has run.
async fn fill_queue(backend: &GenericSocketBackend, peer_id: &PeerIdentity) {
    for _ in 0..4 {
        loop {
            let send = backend.send_to_peer(peer_id, message_with_frame(b"fill"));
            futures::pin_mut!(send);
            if futures::poll!(&mut send).is_pending() {
                break;
            }
        }
        let_other_tasks_run().await;
    }
}

/// Runs `test` on a thread of its own, so that blocking the runtime thread fails the
/// test instead of hanging it.
fn assert_does_not_block(test: impl Future<Output = ()> + Send + 'static) {
    let (finished, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime")
            .block_on(test);
        let _ = finished.send(());
    });
    result
        .recv_timeout(Duration::from_secs(10))
        .expect("test panicked or blocked the runtime thread");
}

#[test]
fn peer_fails_while_a_send_waits_for_its_queue() {
    assert_does_not_block(async {
        let backend = push_backend();
        let slow_write = ControlledWrite::new(Transport::Blocked);
        let slow = connect(&backend, "slow", &slow_write).await;
        let other = connect(&backend, "other", &ControlledWrite::new(Transport::Open)).await;
        fill_queue(&backend, &slow).await;
        backend.peer_disconnected(&other);

        let sender = backend.clone();
        let send = tokio::spawn(async move {
            sender
                .send_to_peer(&slow, message_with_frame(b"waiting"))
                .await
        });
        let_other_tasks_run().await;
        assert!(!send.is_finished());

        slow_write.set(Transport::Broken);
        send.await
            .expect("send task")
            .expect_err("the peer has failed");
        assert!(backend.peers.lock().by_id.is_empty());
    });
}

#[test]
fn cancelled_sends_leave_queue_and_rotation_unchanged() {
    assert_does_not_block(async {
        let backend = push_backend();
        let slow_write = ControlledWrite::new(Transport::Blocked);
        let slow = connect(&backend, "slow", &slow_write).await;
        fill_queue(&backend, &slow).await;
        for _ in 0..100 {
            let send = backend.send_round_robin(message_with_frame(b"cancelled"));
            futures::pin_mut!(send);
            assert!(futures::poll!(&mut send).is_pending());
        }

        slow_write.set(Transport::Open);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(0, slow_write.count(b"cancelled"));

        let other_write = ControlledWrite::new(Transport::Open);
        connect(&backend, "other", &other_write).await;
        for _ in 0..10 {
            backend
                .send_round_robin(message_with_frame(b"shared"))
                .await
                .expect("send");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(5, slow_write.count(b"shared"));
        assert_eq!(5, other_write.count(b"shared"));
    });
}

#[test]
fn failure_of_a_replaced_connection_keeps_the_new_one() {
    assert_does_not_block(async {
        let backend = push_backend();
        let old_write = ControlledWrite::new(Transport::Blocked);
        let peer_id = connect(&backend, "same-identity", &old_write).await;
        backend
            .send_to_peer(&peer_id, message_with_frame(b"old"))
            .await
            .expect("send");
        let_other_tasks_run().await;

        let new_write = ControlledWrite::new(Transport::Open);
        connect(&backend, "same-identity", &new_write).await;
        old_write.set(Transport::Broken);
        let_other_tasks_run().await;

        backend
            .send_to_peer(&peer_id, message_with_frame(b"new"))
            .await
            .expect("the new connection is still registered");
        let_other_tasks_run().await;
        assert_eq!(1, new_write.count(b"new"));
    });
}
