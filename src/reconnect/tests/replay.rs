use crate::codec::{FramedIo, Message, ZmqCommand, ZmqCommandName};
use crate::util::greet_exchange;
use crate::{
    transport, Endpoint, Socket, SocketEvent, SocketRecv, SocketType, SubSocket, XSubSocket,
};
use bytes::Bytes;
use futures::channel::mpsc;
use futures::{SinkExt, StreamExt};
use std::time::Duration;

#[tokio::test(flavor = "current_thread")]
async fn sub_retries_after_subscription_replay_fails() {
    let mut sub = SubSocket::new();
    sub.subscribe("topic").await.unwrap();
    check_replay_retry(sub).await;
}

#[tokio::test(flavor = "current_thread")]
async fn xsub_retries_after_subscription_replay_fails() {
    let mut xsub = XSubSocket::new();
    xsub.subscribe("topic").await.unwrap();
    check_replay_retry(xsub).await;
}

async fn accept_xpub(
    connections: &mut mpsc::UnboundedReceiver<FramedIo>,
    identity: &'static str,
) -> FramedIo {
    let mut io = connections.next().await.unwrap();
    greet_exchange(&mut io).await.unwrap();
    let Some(Ok(Message::Command(command))) = io.read_half.next().await else {
        panic!("expected READY from subscriber");
    };
    assert!(matches!(command.name, ZmqCommandName::READY));
    let mut ready = ZmqCommand::ready(SocketType::XPUB);
    ready.add_prop("Identity".into(), Bytes::from_static(identity.as_bytes()));
    io.write_half.send(Message::Command(ready)).await.unwrap();
    io
}

async fn expect_subscription(io: &mut FramedIo) {
    let Some(Ok(Message::Message(subscription))) = io.read_half.next().await else {
        panic!("expected subscription");
    };
    assert_eq!(subscription.get(0).unwrap().as_ref(), b"\x01topic");
}

async fn check_replay_retry(mut subscriber: impl Socket + SocketRecv) {
    let path = std::env::temp_dir().join(format!("zmq-{}", uuid::Uuid::new_v4().simple()));
    let (accepted, mut connections) = mpsc::unbounded();
    let (endpoint, listener) = transport::begin_accept(
        Endpoint::Ipc(Some(path)),
        Default::default(),
        move |connection| {
            accepted.unbounded_send(connection.unwrap().0).unwrap();
            futures::future::ready(())
        },
    )
    .await
    .unwrap();

    let publisher = async {
        let mut initial = accept_xpub(&mut connections, "initial").await;
        expect_subscription(&mut initial).await;
        drop(initial);

        // On a current-thread runtime the Unix stream is closed before the
        // subscriber can process READY and write its subscription to this peer.
        drop(accept_xpub(&mut connections, "failed").await);

        let mut recovered = accept_xpub(&mut connections, "recovered").await;
        expect_subscription(&mut recovered).await;
        recovered
            .write_half
            .send(Message::Message("topic.data".into()))
            .await
            .unwrap();
    };
    let mut monitor = subscriber.monitor();
    let receive = async {
        subscriber.connect(&endpoint.to_string()).await.unwrap();
        let message = subscriber.recv().await.unwrap();
        assert_eq!(message.get(0).unwrap().as_ref(), b"topic.data");
    };
    let events = async {
        assert!(
            matches!(monitor.next().await, Some(SocketEvent::Connected(_, id)) if id.as_ref() == b"initial")
        );
        assert!(
            matches!(monitor.next().await, Some(SocketEvent::Disconnected(id)) if id.as_ref() == b"initial")
        );
        match monitor.next().await {
            Some(SocketEvent::Connected(_, id)) if id.as_ref() == b"recovered" => Ok(()),
            event => Err(event),
        }
    };
    let traffic = async {
        futures::join!(publisher, receive);
        Ok(())
    };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        futures::future::try_join(events, traffic),
    )
    .await;
    listener.0.shutdown().await.unwrap();
    result
        .expect("subscription delivery did not recover")
        .expect("unexpected reconnect event");
}
