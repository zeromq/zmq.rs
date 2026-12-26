//! Subscriptions are counted: after subscribing twice to the same prefix, one
//! unsubscribe leaves one subscription in place.
//!
//! libzmq runs the same scenarios as the reference.

#[cfg(test)]
mod test {
    use futures::{select, FutureExt};
    use zeromq::__async_rt as async_rt;
    use zeromq::prelude::*;
    use zeromq::{proxy, PubSocket, SubSocket, XPubSocket, XSubSocket};

    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn their_socket(ctx: &zmq2::Context, kind: zmq2::SocketType) -> zmq2::Socket {
        let socket = ctx.socket(kind).unwrap();
        socket.set_linger(0).unwrap();
        socket
    }

    /// An XPUB that reports duplicates, to see what a subscriber really sends.
    fn their_verbose_xpub(ctx: &zmq2::Context) -> zmq2::Socket {
        let xpub = their_socket(ctx, zmq2::XPUB);
        xpub.set_xpub_verbose(true).unwrap();
        xpub
    }

    fn their_bind(socket: &zmq2::Socket) -> String {
        socket.bind("tcp://127.0.0.1:0").unwrap();
        socket.get_last_endpoint().unwrap().unwrap()
    }

    /// Receives the first frame of the next message.
    trait RecvFrame {
        async fn recv_frame(&mut self) -> Vec<u8>;
    }

    async fn recv_first_frame(socket: &mut impl SocketRecv) -> Vec<u8> {
        let message = async_rt::task::timeout(TIMEOUT, socket.recv())
            .await
            .expect("timed out")
            .expect("failed to receive");
        message.get(0).unwrap().to_vec()
    }

    impl RecvFrame for SubSocket {
        async fn recv_frame(&mut self) -> Vec<u8> {
            recv_first_frame(self).await
        }
    }

    impl RecvFrame for XPubSocket {
        async fn recv_frame(&mut self) -> Vec<u8> {
            recv_first_frame(self).await
        }
    }

    impl RecvFrame for zmq2::Socket {
        async fn recv_frame(&mut self) -> Vec<u8> {
            // Not a blocking receive, which would also stop our own sockets.
            let receive = async {
                loop {
                    match self.recv_bytes(zmq2::DONTWAIT) {
                        Ok(frame) => return frame,
                        Err(zmq2::Error::EAGAIN) => {
                            async_rt::task::sleep(Duration::from_millis(1)).await;
                        }
                        Err(error) => panic!("failed to receive: {error}"),
                    }
                }
            };
            async_rt::task::timeout(TIMEOUT, receive)
                .await
                .expect("timed out")
        }
    }

    async fn recv_until(socket: &mut impl RecvFrame, last: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        while frames.last().map(Vec::as_slice) != Some(last) {
            frames.push(socket.recv_frame().await);
        }
        frames
    }

    /// Receives several messages whose order is not defined.
    async fn recv_sorted(socket: &mut impl RecvFrame, count: usize) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for _ in 0..count {
            frames.push(socket.recv_frame().await);
        }
        frames.sort();
        frames
    }

    #[async_rt::test]
    async fn test_subscribers_send_the_same_messages_as_libzmq() {
        const COMMANDS: [&str; 6] = ["\x01A", "\x01A", "\x00A", "\x01B", "\x00A", "\x01end"];
        let expected = ["\x01A", "\x01A", "\x01B", "\x00A", "\x01end"].map(Vec::from);

        let ctx = zmq2::Context::new();
        let mut xpub = their_verbose_xpub(&ctx);
        let endpoint = their_bind(&xpub);

        let their_xsub = their_socket(&ctx, zmq2::XSUB);
        their_xsub.connect(&endpoint).unwrap();
        for command in COMMANDS {
            their_xsub.send(command, 0).unwrap();
        }
        assert_eq!(recv_until(&mut xpub, b"\x01end").await, expected);

        // A new publisher for each socket, so that the peers do not add up.
        let mut xpub = their_verbose_xpub(&ctx);
        let mut sub = SubSocket::new();
        sub.connect(&their_bind(&xpub)).await.unwrap();
        for command in COMMANDS {
            match command.split_at(1) {
                ("\x01", prefix) => sub.subscribe(prefix).await.unwrap(),
                (_, prefix) => sub.unsubscribe(prefix).await.unwrap(),
            }
        }
        assert_eq!(recv_until(&mut xpub, b"\x01end").await, expected);

        let mut xpub = their_verbose_xpub(&ctx);
        let mut xsub = XSubSocket::new();
        xsub.connect(&their_bind(&xpub)).await.unwrap();
        for command in COMMANDS {
            match command.split_at(1) {
                ("\x01", prefix) => xsub.subscribe(prefix).await.unwrap(),
                (_, prefix) => xsub.unsubscribe(prefix).await.unwrap(),
            }
        }
        assert_eq!(recv_until(&mut xpub, b"\x01end").await, expected);

        let mut xpub = their_verbose_xpub(&ctx);
        let mut xsub = XSubSocket::new();
        xsub.connect(&their_bind(&xpub)).await.unwrap();
        for command in COMMANDS {
            xsub.send(command.into()).await.unwrap();
        }
        assert_eq!(recv_until(&mut xpub, b"\x01end").await, expected);
    }

    #[async_rt::test]
    async fn test_remaining_subscription_is_sent_to_new_publishers() {
        let mut sub = SubSocket::new();
        let endpoint = sub.bind("tcp://127.0.0.1:0").await.unwrap().to_string();
        sub.subscribe("A").await.unwrap();
        sub.subscribe("A").await.unwrap();
        sub.unsubscribe("A").await.unwrap();

        let ctx = zmq2::Context::new();
        for _ in 0..2 {
            let mut xpub = their_verbose_xpub(&ctx);
            xpub.connect(&endpoint).unwrap();
            assert_eq!(xpub.recv_frame().await, b"\x01A");
        }
    }

    /// XPUB reports the first subscribe and the last unsubscribe over all
    /// peers, and unsubscribes for a peer that disconnects.
    async fn check_xpub_notifications(xpub: &mut impl RecvFrame, endpoint: &str) {
        let ctx = zmq2::Context::new();
        let first = their_socket(&ctx, zmq2::SUB);
        let second = their_socket(&ctx, zmq2::SUB);
        first.connect(endpoint).unwrap();
        second.connect(endpoint).unwrap();

        first.set_subscribe(b"A").unwrap();
        first.set_subscribe(b"A").unwrap();
        first.set_subscribe(b"first").unwrap();
        second.set_subscribe(b"A").unwrap();
        second.set_subscribe(b"second").unwrap();
        assert_eq!(
            recv_sorted(xpub, 3).await,
            ["\x01A", "\x01first", "\x01second"].map(Vec::from)
        );

        first.set_unsubscribe(b"A").unwrap();
        first.set_unsubscribe(b"A").unwrap();
        first.set_subscribe(b"A").unwrap();
        first.set_subscribe(b"again").unwrap();
        assert_eq!(xpub.recv_frame().await, b"\x01again");

        drop(first);
        assert_eq!(
            recv_sorted(xpub, 2).await,
            ["\x00again", "\x00first"].map(Vec::from)
        );

        drop(second);
        assert_eq!(
            recv_sorted(xpub, 2).await,
            ["\x00A", "\x00second"].map(Vec::from)
        );
    }

    #[async_rt::test]
    async fn test_xpub_reports_the_same_messages_as_libzmq() {
        let ctx = zmq2::Context::new();
        let mut their_xpub = their_socket(&ctx, zmq2::XPUB);
        let endpoint = their_bind(&their_xpub);
        check_xpub_notifications(&mut their_xpub, &endpoint).await;

        let mut xpub = XPubSocket::new();
        let endpoint = xpub.bind("tcp://127.0.0.1:0").await.unwrap().to_string();
        check_xpub_notifications(&mut xpub, &endpoint).await;
    }

    #[async_rt::test]
    async fn test_xpub_ignores_unsubscribe_without_subscription() {
        let mut xpub = XPubSocket::new();
        let endpoint = xpub.bind("tcp://127.0.0.1:0").await.unwrap().to_string();
        let mut sub = SubSocket::new();
        sub.connect(&endpoint).await.unwrap();
        sub.unsubscribe("A").await.unwrap();
        sub.subscribe("end").await.unwrap();
        assert_eq!(xpub.recv_frame().await, b"\x01end");
    }

    #[async_rt::test]
    async fn test_pub_drops_duplicates_on_the_last_unsubscribe() {
        let mut publisher = PubSocket::new();
        let endpoint = publisher
            .bind("tcp://127.0.0.1:0")
            .await
            .unwrap()
            .to_string();
        let ctx = zmq2::Context::new();
        // Unlike SUB, XSUB does not filter what the publisher sends.
        let mut xsub = their_socket(&ctx, zmq2::XSUB);
        xsub.connect(&endpoint).unwrap();

        // libzmq sends two subscribe messages, but one unsubscribe message.
        for command in ["\x01A", "\x01A", "\x00A", "\x00A", "\x01ready"] {
            xsub.send(command, 0).unwrap();
        }

        // PUB does not tell when it has processed the subscriptions.
        async_rt::task::timeout(TIMEOUT, async {
            while !matches!(xsub.recv_bytes(zmq2::DONTWAIT), Ok(frame) if frame == b"ready") {
                publisher.send("ready".into()).await.unwrap();
                async_rt::task::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out");

        publisher.send("A".into()).await.unwrap();
        publisher.send("ready, done".into()).await.unwrap();
        let received = recv_until(&mut xsub, b"ready, done").await;
        assert!(!received.contains(&b"A".to_vec()));
    }

    #[async_rt::test]
    async fn test_proxy_keeps_subscription_of_other_client() {
        let ctx = zmq2::Context::new();
        let mut publisher = their_socket(&ctx, zmq2::XPUB);
        let mut frontend = XSubSocket::new();
        frontend.connect(&their_bind(&publisher)).await.unwrap();
        let mut backend = XPubSocket::new();
        let endpoint = backend.bind("tcp://127.0.0.1:0").await.unwrap().to_string();

        let proxy = proxy(frontend, backend, None).fuse();
        let clients = async {
            let mut first = SubSocket::new();
            let mut second = SubSocket::new();
            first.connect(&endpoint).await.unwrap();
            second.connect(&endpoint).await.unwrap();
            first.subscribe("A").await.unwrap();
            first.subscribe("first").await.unwrap();
            second.subscribe("A").await.unwrap();
            second.subscribe("second").await.unwrap();
            assert_eq!(
                recv_sorted(&mut publisher, 3).await,
                ["\x01A", "\x01first", "\x01second"].map(Vec::from)
            );

            first.unsubscribe("A").await.unwrap();
            first.subscribe("again").await.unwrap();
            assert_eq!(publisher.recv_frame().await, b"\x01again");
            publisher.send("A1", 0).unwrap();
            assert_eq!(second.recv_frame().await, b"A1");

            drop(second);
            assert_eq!(
                recv_sorted(&mut publisher, 2).await,
                ["\x00A", "\x00second"].map(Vec::from)
            );
        }
        .fuse();

        futures::pin_mut!(proxy, clients);
        select! {
            result = proxy => panic!("proxy exited early: {result:?}"),
            () = clients => {}
        }
    }
}
