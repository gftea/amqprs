use super::*;
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::Notify, time::timeout};

fn test_connection(
    runtime: tokio::runtime::Handle,
    outgoing: mpsc::Sender<OutgoingMessage>,
    management: mpsc::Sender<ConnManagementCommand>,
    shutdown: broadcast::Sender<bool>,
) -> Connection {
    Connection {
        shared: Arc::new(SharedConnectionInner {
            runtime,
            server_properties: ServerProperties {
                capabilities: ServerCapabilities {
                    consumer_cancel_notify: false,
                    publisher_confirms: false,
                    consumer_priorities: false,
                    authentication_failure_close: false,
                    per_consumer_qos: false,
                    connection_blocked: false,
                    exchange_exchange_bindings: false,
                    basic_nack: false,
                    direct_reply_to: false,
                },
                product: String::new(),
                cluster_name: String::new(),
                version: String::new(),
            },
            connection_name: "writer-loss-test".into(),
            channel_max: 128,
            frame_max: 131072,
            heartbeat: 60,
            outgoing_tx: outgoing.clone(),
            conn_mgmt_tx: management,
            shutdown_subscriber: shutdown.clone(),
        }),
        is_open: Arc::new(AtomicBool::new(true)),
        _guard: None,
    }
}

#[tokio::test]
async fn writer_loss_unblocks_reader_without_peer_eof() {
    let budget = std::time::Duration::from_secs(3);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, peer) = timeout(budget, async {
        tokio::join!(SplitConnection::open(&address), listener.accept())
    })
    .await
    .unwrap();
    let (reader, writer) = client.unwrap().into_split();
    let (mut peer, _) = peer.unwrap();
    let (outgoing, receiver) = mpsc::channel(1);
    let (management, commands) = mpsc::channel(1);
    let (shutdown, mut notification) = broadcast::channel(1);
    let connection = test_connection(
        tokio::runtime::Handle::current(),
        outgoing.clone(),
        management,
        shutdown.clone(),
    );
    let handler = ReaderHandler::new(
        reader,
        connection.clone_no_drop_guard(),
        outgoing,
        commands,
        128,
        shutdown,
    );
    let entered = Arc::new(Notify::new());
    let reader_entered = entered.clone();
    let mut task = tokio::spawn(async move {
        reader_entered.notify_one();
        handler.run_until_shutdown(60).await;
    });
    timeout(budget, entered.notified()).await.unwrap();

    // Model the writer's exit while retaining both the peer and the client's
    // write half. No socket EOF or heartbeat timeout can establish success.
    connection.set_is_open(false);
    drop(receiver);
    timeout(budget, peer.write_all(&[8, 0, 0, 0, 0, 0, 0, 0xce]))
        .await
        .unwrap()
        .unwrap();
    let completed = timeout(budget, &mut task).await;
    if completed.is_err() {
        task.abort();
        let _ = task.await;
        panic!("writer loss must stop the reader without waiting for peer EOF");
    }
    completed.unwrap().unwrap();
    assert!(timeout(budget, notification.recv()).await.unwrap().unwrap());
    drop(writer);
    drop(peer);
}

#[tokio::test]
async fn cancelled_responder_registration_keeps_reader_running() {
    let budget = std::time::Duration::from_secs(3);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, peer) = timeout(budget, async {
        tokio::join!(SplitConnection::open(&address), listener.accept())
    })
    .await
    .unwrap();
    let (reader, writer) = client.unwrap().into_split();
    let (mut peer, _) = peer.unwrap();
    let (outgoing, receiver) = mpsc::channel(1);
    let (management, commands) = mpsc::channel(2);
    let (shutdown, _) = broadcast::channel(1);
    let connection = test_connection(
        tokio::runtime::Handle::current(),
        outgoing.clone(),
        management.clone(),
        shutdown.clone(),
    );
    let handler = ReaderHandler::new(reader, connection, outgoing, commands, 128, shutdown);
    let mut task = tokio::spawn(handler.run_until_shutdown(60));

    let (acker, registered) = oneshot::channel();
    management
        .send(ConnManagementCommand::RegisterChannelResource(
            RegisterChannelResource {
                channel_id: Some(DEFAULT_CONN_CHANNEL),
                resource: ChannelResource::new(None),
                acker,
            },
        ))
        .await
        .unwrap();
    assert_eq!(
        timeout(budget, registered).await.unwrap().unwrap(),
        Some(DEFAULT_CONN_CHANNEL)
    );

    let (responder, response) = oneshot::channel();
    let (acker, acknowledged) = oneshot::channel();
    drop(response);
    drop(acknowledged);
    management
        .send(ConnManagementCommand::RegisterResponder(
            RegisterResponder {
                channel_id: DEFAULT_CONN_CHANNEL,
                method_header: UpdateSecretOk::header(),
                responder,
                acker,
            },
        ))
        .await
        .unwrap();
    // FIFO management ordering makes this acknowledgement prove that the
    // reader survived the abandoned registration, without a timing sleep.
    let (responder, response) = oneshot::channel();
    let (acker, acknowledged) = oneshot::channel();
    management
        .send(ConnManagementCommand::RegisterResponder(
            RegisterResponder {
                channel_id: DEFAULT_CONN_CHANNEL,
                method_header: UpdateSecretOk::header(),
                responder,
                acker,
            },
        ))
        .await
        .unwrap();
    timeout(budget, acknowledged).await.unwrap().unwrap();
    // Deliver UpdateSecretOk to the replacement responder. The abandoned
    // entry must not intercept this response or terminate the reader.
    timeout(
        budget,
        peer.write_all(&[1, 0, 0, 0, 0, 0, 4, 0, 10, 0, 71, 0xce]),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        timeout(budget, response).await.unwrap().unwrap(),
        Frame::UpdateSecretOk(..)
    ));
    assert!(!task.is_finished());
    drop(receiver);
    timeout(budget, &mut task).await.unwrap().unwrap();
    drop(writer);
    drop(peer);
}

#[test]
fn close_reports_when_origin_runtime_has_stopped() {
    let origin = tokio::runtime::Runtime::new().unwrap();
    let (outgoing, _receiver) = mpsc::channel(1);
    let (management, _commands) = mpsc::channel(1);
    let (shutdown, _) = broadcast::channel(1);
    let connection = test_connection(origin.handle().clone(), outgoing, management, shutdown);
    drop(origin);
    let caller = tokio::runtime::Runtime::new().unwrap();
    let error = caller.block_on(connection.close()).unwrap_err();
    assert!(matches!(error, Error::ConnectionCloseError(_)));
    assert!(error.to_string().contains("close handshake task failed"));
}

#[tokio::test]
async fn writer_coalesces_burst_and_emits_heartbeat_when_idle() {
    use tokio::io::AsyncReadExt;

    let budget = std::time::Duration::from_secs(4);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, peer) = timeout(budget, async {
        tokio::join!(SplitConnection::open(&address), listener.accept())
    })
    .await
    .unwrap();
    let (_reader, writer) = client.unwrap().into_split();
    let (mut peer, _) = peer.unwrap();

    let (outgoing_tx, outgoing_rx) = mpsc::channel(256);
    let (management, _commands) = mpsc::channel(1);
    let (shutdown_tx, shutdown_rx) = broadcast::channel(1);
    let connection = test_connection(
        tokio::runtime::Handle::current(),
        outgoing_tx.clone(),
        management,
        shutdown_tx.clone(),
    );

    // Pre-enqueue 32 frames before spawning WriterHandler so try_recv() coalescing runs.
    let burst = 32usize;
    for i in 1..=burst {
        outgoing_tx
            .send((1, crate::frame::Ack::new(i as u64, false).into_frame()))
            .await
            .unwrap();
    }

    let handler = WriterHandler::new(writer, outgoing_rx, shutdown_rx, connection);
    // heartbeat = 2s => writer interval = 1s
    let mut writer_task = tokio::spawn(handler.run_until_shutdown(2));

    // Read all 32 Ack frames (21 bytes each: 7 hdr + 4 method + 8 tag + 1 multiple + 1 end)
    let frame_len = 21usize;
    let mut raw = vec![0u8; burst * frame_len];
    timeout(budget, peer.read_exact(&mut raw))
        .await
        .unwrap()
        .unwrap();
    for i in 0..burst {
        let slice = &raw[i * frame_len..(i + 1) * frame_len];
        let (consumed, ch, frame) = Frame::decode(slice).unwrap().unwrap();
        assert_eq!((consumed, ch), (frame_len, 1));
        match frame {
            Frame::Ack(_, ack) => assert_eq!(ack.delivery_tag(), (i + 1) as u64),
            other => panic!("expected Ack, got {other}"),
        }
    }

    // Idle for ~1s and verify pinned heartbeat Sleep emits a HeartBeat frame (8 bytes).
    let mut hb = [0u8; 8];
    timeout(budget, peer.read_exact(&mut hb))
        .await
        .unwrap()
        .unwrap();
    let (consumed, ch, frame) = Frame::decode(&hb).unwrap().unwrap();
    assert_eq!((consumed, ch), (8, DEFAULT_CONN_CHANNEL));
    assert!(matches!(frame, Frame::HeartBeat(_)));

    let _ = shutdown_tx.send(false);
    drop(outgoing_tx);
    timeout(budget, &mut writer_task).await.unwrap().unwrap();
    drop(peer);
}

#[tokio::test]
async fn reader_drains_buffered_burst_above_poll_cap() {
    let budget = std::time::Duration::from_secs(3);
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (client, peer) = timeout(budget, async {
        tokio::join!(SplitConnection::open(&address), listener.accept())
    })
    .await
    .unwrap();
    let (reader, writer) = client.unwrap().into_split();
    let (mut peer, _) = peer.unwrap();

    let (outgoing, receiver) = mpsc::channel(4);
    let (management, commands) = mpsc::channel(4);
    let (shutdown, _) = broadcast::channel(1);
    let connection = test_connection(
        tokio::runtime::Handle::current(),
        outgoing.clone(),
        management.clone(),
        shutdown.clone(),
    );
    let handler = ReaderHandler::new(reader, connection, outgoing, commands, 128, shutdown);
    let mut reader_task = tokio::spawn(handler.run_until_shutdown(60));

    let (disp_tx, mut disp_rx) = mpsc::unbounded_channel();
    let (acker, registered) = oneshot::channel();
    management
        .send(ConnManagementCommand::RegisterChannelResource(
            RegisterChannelResource {
                channel_id: Some(1),
                resource: ChannelResource::new(Some(disp_tx)),
                acker,
            },
        ))
        .await
        .unwrap();
    assert_eq!(timeout(budget, registered).await.unwrap().unwrap(), Some(1));

    // Write 80 Ack frames (> MAX_BUFFERED_FRAMES_PER_POLL = 64) in one burst.
    let count = 80usize;
    let mut burst = Vec::with_capacity(count * 21);
    for i in 1..=count {
        burst.push(1); // FRAME_METHOD
        burst.extend_from_slice(&1u16.to_be_bytes());
        burst.extend_from_slice(&13u32.to_be_bytes());
        burst.extend_from_slice(&60u16.to_be_bytes());
        burst.extend_from_slice(&80u16.to_be_bytes());
        burst.extend_from_slice(&(i as u64).to_be_bytes());
        burst.push(0);
        burst.push(0xce);
    }
    timeout(budget, peer.write_all(&burst))
        .await
        .unwrap()
        .unwrap();

    for i in 1..=count {
        let frame = timeout(budget, disp_rx.recv()).await.unwrap().unwrap();
        match frame {
            Frame::Ack(_, ack) => assert_eq!(ack.delivery_tag(), i as u64),
            other => panic!("expected Ack, got {other}"),
        }
    }

    drop(receiver);
    timeout(budget, &mut reader_task).await.unwrap().unwrap();
    drop(writer);
    drop(peer);
}
