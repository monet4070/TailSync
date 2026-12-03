use super::*;
use crate::identity::DeviceIdentity;
use crate::peer::pool::CHANNEL_SIZE;
use crate::peer::types::{ConnectionInterface, PeerCandidate, ResolvedCandidate, ResolvedTarget};
use crate::protocol::FileOffset;
use crate::secure::{ConnectionFailure, ConnectionFailureKind};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

fn transfer_id(byte: u8) -> TransferId {
    TransferId([byte; 16])
}

/// Signed in `docs/performance-budgets.md`: the priority queue peak must stay at
/// or below 48 of 64 (75%). Nothing enforces a water mark at runtime — it is the
/// bound the recorded `S2-F5` baseline has to satisfy — so it lives here, next to
/// the measurement and the gate that read it, rather than in production code.
const SIGNED_TEXT_WATERMARK: usize = 48;

#[test]
fn archive_failures_are_not_reported_as_lost_clipboard_copies() {
    assert!(!carries_clipboard_content(Command::ArchiveUpdatePayload));
    assert!(!carries_clipboard_content(Command::ArchiveUpdateChunk));
    assert!(carries_clipboard_content(Command::CompositePayload));
    assert!(carries_clipboard_content(Command::CompositeChunk));
}

#[test]
fn text_payload_is_wrapped_in_an_event_envelope() {
    let frame = QueuedFrame::new(Command::TextPayload, b"hello".to_vec()).unwrap();
    assert!(matches!(frame.acknowledgement, AckExpectation::Event(_)));
    let envelope = EventEnvelope::decode(&frame.payload().unwrap()).unwrap();
    assert_eq!(
        envelope.message_id,
        match frame.acknowledgement {
            AckExpectation::Event(id) => id,
            _ => unreachable!(),
        }
    );
}

#[test]
fn control_payloads_are_acknowledged_implicitly() {
    let frame = QueuedFrame::new(Command::Heartbeat, b"ping".to_vec()).unwrap();
    assert!(matches!(frame.acknowledgement, AckExpectation::None));
    assert_eq!(&*frame.payload().unwrap(), b"ping");
}

#[test]
fn oversized_payloads_are_rejected_at_enqueue_time() {
    let oversized = vec![0u8; Command::TextPayload.payload_limit() + 1];
    assert!(QueuedFrame::new(Command::TextPayload, oversized).is_err());
    let oversized_control = vec![0u8; Command::Heartbeat.payload_limit() + 1];
    assert!(QueuedFrame::new(Command::Heartbeat, oversized_control).is_err());
}

#[test]
fn shared_event_spools_once_and_shares_its_file_across_peers() {
    let content = vec![7u8; 4096];
    let event = SharedEvent::encode(Command::ImagePayload, content.clone()).unwrap();
    let a = event.queued();
    let b = event.queued();

    let (Payload::Disk(first), Payload::Disk(second)) = (&a.payload, &b.payload) else {
        panic!("reliable events must be spooled before enqueue");
    };
    assert!(first.same_file(second));
    assert_eq!(first.len(), second.len());

    // Every peer acknowledges the same identity. Receiver dedup is scoped
    // to (source, message_id) and each peer sees the broadcast at most
    // once, so a shared id is safe and means one event has one identity.
    let id_a = match a.acknowledgement() {
        AckExpectation::Event(id) => id,
        other => panic!("expected an event ack, got {other:?}"),
    };
    let id_b = match b.acknowledgement() {
        AckExpectation::Event(id) => id,
        other => panic!("expected an event ack, got {other:?}"),
    };
    assert_eq!(id_a, id_b);

    // The shared bytes still decode back to the original content.
    let envelope = EventEnvelope::decode(&a.payload().unwrap()).unwrap();
    assert_eq!(envelope.content, content);
    assert_eq!(envelope.message_id, id_a);
}

#[test]
fn shared_event_can_encode_without_consuming_history_bytes() {
    let content: Arc<[u8]> = Arc::from(vec![0x5a; 4096].into_boxed_slice());
    let history_bytes = content.clone();
    let event = SharedEvent::encode_shared(Command::ImagePayload, content).unwrap();
    let queued = event.queued();
    let envelope = EventEnvelope::decode(&queued.payload().unwrap()).unwrap();

    assert_eq!(history_bytes.as_ref(), envelope.content);
    assert_eq!(Arc::strong_count(&history_bytes), 1);
}

#[test]
fn shared_event_rejects_non_envelope_commands_and_oversized_payloads() {
    assert!(SharedEvent::encode(Command::Heartbeat, b"nope".to_vec()).is_err());
    let oversized = vec![0u8; Command::TextPayload.payload_limit() + 1];
    assert!(SharedEvent::encode(Command::TextPayload, oversized).is_err());
}

#[test]
fn confirmed_file_rejects_non_file_commands() {
    let (tx, _rx) = oneshot::channel();
    assert!(
        QueuedFrame::confirmed_file(Command::TextPayload, vec![1, 2, 3], transfer_id(1), tx,)
            .is_err()
    );
}

#[test]
fn confirmed_batch_rejects_oversized_payloads() {
    let (tx, _rx) = oneshot::channel();
    let oversized = vec![0u8; Command::FileBatchStart.payload_limit() + 1];
    assert!(
        QueuedFrame::confirmed_batch(Command::FileBatchStart, oversized, transfer_id(2), tx,)
            .is_err()
    );
}

#[test]
fn completion_reports_the_result_to_the_enqueuer() {
    let (tx, mut rx) = oneshot::channel();
    let frame =
        QueuedFrame::confirmed_file(Command::FileChunk, vec![1, 2, 3], transfer_id(3), tx).unwrap();
    let pending = PendingFrame::new(frame, 7);
    pending.complete(Ok(DeliveryReceipt {
        next_offset: Some(3),
        resume_required: false,
    }));
    let receipt = rx.try_recv().unwrap().unwrap();
    assert_eq!(receipt.next_offset, Some(3));
}

#[test]
fn dropping_an_in_flight_frame_reports_shutdown_only_while_shutting_down() {
    let _warning_guard = crate::sync_warning::test_lock();
    while crate::sync_warning::take().is_some() {}
    crate::sync_warning::reset_shutdown_for_test();

    // A forced reconnect also drops the in-flight frame; the durable retry
    // resends it, so this must not surface as a shutdown warning.
    drop(PendingFrame::new_for_peer(
        QueuedFrame::new(Command::TextPayload, b"in flight".to_vec()).unwrap(),
        9,
        "Laptop",
    ));
    assert_eq!(
        crate::sync_warning::take(),
        None,
        "a reconnect must not raise a shutdown warning"
    );

    // The abandoned frame still reports the transport failure to its enqueuer.
    let (tx, mut rx) = oneshot::channel();
    drop(PendingFrame::new_for_peer(
        QueuedFrame::confirmed_file(Command::FileChunk, vec![1], transfer_id(4), tx).unwrap(),
        10,
        "Laptop",
    ));
    assert!(matches!(
        rx.try_recv(),
        Ok(Err(DeliveryError::Transport(message))) if message == "Connection task closed"
    ));

    // During a real shutdown a clipboard frame reports the warning.
    crate::sync_warning::begin_shutdown();
    // A file/batch frame belongs to the file-transfer failure surface, not
    // the clipboard warning, even while shutting down.
    let (tx, _rx) = oneshot::channel();
    drop(PendingFrame::new_for_peer(
        QueuedFrame::confirmed_file(Command::FileChunk, vec![1], transfer_id(5), tx).unwrap(),
        11,
        "Laptop",
    ));
    assert_eq!(
        crate::sync_warning::take(),
        None,
        "a file frame must not raise the clipboard warning"
    );

    drop(PendingFrame::new_for_peer(
        QueuedFrame::new(Command::TextPayload, b"in flight".to_vec()).unwrap(),
        12,
        "Laptop",
    ));
    let warning = crate::sync_warning::take().unwrap();
    assert_eq!(warning.kind, "delivery_shutdown");
    assert_eq!(warning.peer, "Laptop");
    crate::sync_warning::reset_shutdown_for_test();
}

#[test]
fn pending_frame_ttl_is_checked_from_enqueue_time() {
    let frame = PendingFrame::new(QueuedFrame::new(Command::Heartbeat, vec![1]).unwrap(), 1);
    assert!(frame.is_expired(Duration::ZERO));
    assert!(!frame.is_expired(Duration::from_secs(60)));
}

#[tokio::test]
async fn scheduler_serves_bulk_after_a_bounded_priority_burst() {
    let (priority_tx, mut priority_rx) = mpsc::channel(PRIORITY_BURST_LIMIT + 2);
    let (bulk_tx, mut bulk_rx) = mpsc::channel(2);
    for index in 0..=PRIORITY_BURST_LIMIT {
        priority_tx
            .send(QueuedFrame::new(Command::Heartbeat, vec![index as u8]).unwrap())
            .await
            .unwrap();
    }
    bulk_tx
        .send(QueuedFrame::new(Command::FileBatchCancel, vec![0xaa]).unwrap())
        .await
        .unwrap();

    let mut priority_streak = 0;
    for _ in 0..PRIORITY_BURST_LIMIT {
        let frame = receive_scheduled_frame(&mut priority_rx, &mut bulk_rx, &mut priority_streak)
            .await
            .unwrap();
        assert_eq!(frame.command(), Command::Heartbeat);
    }
    let frame = receive_scheduled_frame(&mut priority_rx, &mut bulk_rx, &mut priority_streak)
        .await
        .unwrap();
    assert_eq!(frame.command(), Command::FileBatchCancel);
    assert_eq!(priority_streak, 0);
}

#[tokio::test]
async fn scheduler_keeps_serving_the_open_channel() {
    let (priority_tx, mut priority_rx) = mpsc::channel(1);
    let (bulk_tx, mut bulk_rx) = mpsc::channel(1);
    drop(priority_tx);
    bulk_tx
        .send(QueuedFrame::new(Command::FileBatchCancel, vec![1]).unwrap())
        .await
        .unwrap();
    drop(bulk_tx);

    let mut priority_streak = PRIORITY_BURST_LIMIT;
    let frame = receive_scheduled_frame(&mut priority_rx, &mut bulk_rx, &mut priority_streak)
        .await
        .unwrap();
    assert_eq!(frame.command(), Command::FileBatchCancel);
    assert!(
        receive_scheduled_frame(&mut priority_rx, &mut bulk_rx, &mut priority_streak,)
            .await
            .is_none()
    );
}

#[test]
fn delivery_error_retryability_is_typed() {
    assert!(!DeliveryError::Rejected("bad".into()).is_retryable());
    assert!(!DeliveryError::Expired("stale".into()).is_retryable());
    assert!(DeliveryError::Timeout("window".into()).is_retryable());
    assert!(DeliveryError::Transport("reset".into()).is_retryable());
    assert!(DeliveryError::Protocol("mismatch".into()).is_retryable());
    assert_eq!(
        DeliveryError::Rejected("bad".into()).to_string(),
        "peer rejected: bad"
    );
    assert_eq!(
        DeliveryError::Expired("stale".into()).to_string(),
        "event expired: stale"
    );
}

#[test]
fn event_ack_must_match_sequence_and_message() {
    let message_id = MessageId([7u8; 16]);
    let frame = QueuedFrame::new(Command::TextPayload, b"hi".to_vec()).unwrap();
    let pending = PendingFrame::new(frame, 3);
    let good = Frame::try_new(Command::EventAck, 0, 3, message_id.ack_payload()).unwrap();
    validate_event_ack(&good, &pending, message_id).unwrap();

    let wrong_seq = Frame::try_new(Command::EventAck, 0, 4, message_id.ack_payload()).unwrap();
    assert!(validate_event_ack(&wrong_seq, &pending, message_id).is_err());

    let wrong_msg =
        Frame::try_new(Command::EventAck, 0, 3, MessageId([8u8; 16]).ack_payload()).unwrap();
    assert!(validate_event_ack(&wrong_msg, &pending, message_id).is_err());
}

#[test]
fn file_ack_must_match_transfer_and_returns_offset() {
    let transfer = TransferId([9u8; 16]);
    let (tx, _rx) = oneshot::channel();
    let frame =
        QueuedFrame::confirmed_file(Command::FileChunk, vec![1, 2, 3], transfer, tx).unwrap();
    let pending = PendingFrame::new(frame, 5);
    let mut payload = Vec::new();
    payload.extend_from_slice(&transfer.0);
    payload.extend_from_slice(&42u64.to_be_bytes());
    let good = Frame::try_new(Command::FileAck, 0, 5, payload).unwrap();
    let receipt = validate_file_ack(&good, &pending, transfer).unwrap();
    assert_eq!(receipt.next_offset, Some(42));
    assert!(!receipt.resume_required);

    let mut wrong_payload = Vec::new();
    wrong_payload.extend_from_slice(&TransferId([10u8; 16]).0);
    wrong_payload.extend_from_slice(&42u64.to_be_bytes());
    let wrong = Frame::try_new(Command::FileAck, 0, 5, wrong_payload).unwrap();
    assert!(validate_file_ack(&wrong, &pending, transfer).is_err());
}

fn resolved_candidate(interface: ConnectionInterface, address: &str) -> ResolvedCandidate {
    ResolvedCandidate {
        candidate: PeerCandidate::new(interface, address),
        target: ResolvedTarget::Tcp(format!("{address}:19890").parse().unwrap()),
    }
}
#[test]
fn candidate_delay_prefers_lan_without_serializing_fallbacks() {
    assert_eq!(
        candidate_delay(ConnectionInterface::Lan, true, true),
        Duration::ZERO
    );
    assert_eq!(
        candidate_delay(ConnectionInterface::Iroh, true, true),
        Duration::from_millis(150)
    );
    assert_eq!(
        candidate_delay(ConnectionInterface::Iroh, false, true),
        Duration::ZERO
    );
    assert_eq!(
        candidate_delay(ConnectionInterface::Tailscale, true, true),
        Duration::from_millis(300)
    );
    assert_eq!(
        candidate_delay(ConnectionInterface::Tailscale, false, true),
        Duration::from_millis(150)
    );
    assert_eq!(
        candidate_delay(ConnectionInterface::Tailscale, false, false),
        Duration::ZERO
    );
}

#[test]
fn measured_candidate_delay_follows_route_quality_and_keeps_fallbacks_bounded() {
    let mut fast = resolved_candidate(ConnectionInterface::Iroh, "192.168.1.3");
    fast.candidate.latency = Some(20);
    let mut slow = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    slow.candidate.latency = Some(80);
    let cold = resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2");
    let candidates = vec![fast.clone(), slow.clone(), cold.clone()];

    assert_eq!(measured_candidate_delay(&fast, &candidates), Duration::ZERO);
    assert_eq!(
        measured_candidate_delay(&slow, &candidates),
        Duration::from_millis(60)
    );
    assert_eq!(
        measured_candidate_delay(&cold, &candidates),
        Duration::from_millis(50)
    );
}

#[tokio::test]
async fn race_wins_with_first_successful_attempt() {
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2"),
    ];
    let (stream, winner) = race_connections(
        &candidates,
        Duration::from_secs(2),
        |target, _candidate| async move {
            if target.to_string().contains("192.168") {
                Ok("lan-stream")
            } else {
                Err("tailscale failed".to_string())
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(stream, "lan-stream");
    assert_eq!(winner.candidate.interface, ConnectionInterface::Lan);
}

#[tokio::test]
async fn race_joins_all_failures() {
    let candidates = vec![resolved_candidate(ConnectionInterface::Lan, "192.168.1.2")];
    let err = race_connections(
        &candidates,
        Duration::from_secs(1),
        |_target, _candidate| async move { Err::<(), String>("boom".to_string()) },
    )
    .await
    .unwrap_err();
    assert!(err.contains("lan") && err.contains("boom"));
}

#[tokio::test]
async fn race_releases_a_delayed_fallback_when_the_preferred_route_fails_fast() {
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2"),
    ];
    let started = std::time::Instant::now();
    let (stream, winner) = race_connections(
        &candidates,
        Duration::from_secs(2),
        |target, _candidate| async move {
            if target.to_string().contains("192.168") {
                Err("lan refused".to_string())
            } else {
                Ok("tailscale-stream")
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(stream, "tailscale-stream");
    assert_eq!(winner.candidate.interface, ConnectionInterface::Tailscale);
    // The cold-start Tailscale bias is 300 ms; releasing on the fast LAN
    // failure must beat it comfortably.
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "fallback waited out the full bias: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn race_preserves_lan_head_start_while_another_immediate_lan_is_connecting() {
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.3"),
        resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2"),
    ];
    let (stream, winner) = race_connections(
        &candidates,
        Duration::from_secs(2),
        |target, _candidate| async move {
            let target = target.to_string();
            if target.contains("192.168.1.2") {
                Err("first LAN refused".to_string())
            } else if target.contains("192.168.1.3") {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok("second-lan-stream")
            } else {
                Ok("tailnet-stream")
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(stream, "second-lan-stream");
    assert_eq!(winner.candidate.interface, ConnectionInterface::Lan);
}

#[tokio::test]
async fn race_without_candidates_fails() {
    let err = race_connections::<(), _, _>(
        &[],
        Duration::from_secs(1),
        |_target, _candidate| async move { Ok(()) },
    )
    .await
    .unwrap_err();
    assert_eq!(err, "no connection candidates to race");
}

#[tokio::test]
async fn race_applies_handshake_timeout() {
    let candidates = vec![resolved_candidate(ConnectionInterface::Lan, "192.168.1.2")];
    let err = race_connections(
        &candidates,
        Duration::from_millis(20),
        |_target, _candidate| async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok::<&str, String>("late")
        },
    )
    .await
    .unwrap_err();
    assert!(err.contains("timed out"));
}

#[tokio::test]
async fn race_aborts_remaining_attempts_on_first_success() {
    struct DropCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let completed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dropped_for_assert = dropped.clone();
    let completed_for_assert = completed.clone();
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.3"),
    ];
    let (stream, winner) = race_connections(
        &candidates,
        Duration::from_secs(2),
        move |target, _candidate| {
            let dropped = dropped.clone();
            let completed = completed.clone();
            async move {
                if target.to_string().starts_with("192.168.1.2:") {
                    Ok("lan-stream")
                } else {
                    // A slow losing attempt holding a drop guard: it must
                    // be aborted (and dropped) once the LAN attempt wins,
                    // before it could ever complete on its own.
                    let _guard = DropCounter(dropped);
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    completed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok::<&str, String>("tailscale-stream")
                }
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(stream, "lan-stream");
    assert_eq!(winner.candidate.interface, ConnectionInterface::Lan);

    // Give the abort a scheduling opportunity: the losing attempt must
    // have been dropped without ever completing.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        dropped_for_assert.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        completed_for_assert.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

// ------------------------------------------------------------------
// Real delivery over an in-memory Noise connection pair. These tests
// exercise the full delivery path (handshake, framing, ACK validation,
// retry, rejection) without sockets, so both platforms share them.
// ------------------------------------------------------------------

fn server_identity() -> Arc<DeviceIdentity> {
    Arc::new(DeviceIdentity::generate_for_test())
}

fn server_peer_identity() -> crate::secure::PeerIdentity {
    crate::secure::PeerIdentity {
        hostname: "server".into(),
        tailscale_ip: String::new(),
        iroh_endpoint_id: None,
    }
}

fn client_peer_identity() -> crate::secure::PeerIdentity {
    crate::secure::PeerIdentity {
        hostname: "client".into(),
        tailscale_ip: String::new(),
        iroh_endpoint_id: None,
    }
}

/// Establish a Noise-authenticated pair over an in-memory duplex and
/// return the client connection plus the server connection (the caller
/// drives both sides from the test).
async fn establish_pair(
    server_identity: &Arc<DeviceIdentity>,
    client_identity: &DeviceIdentity,
) -> (SecureConnection, SecureConnection) {
    let expected_key = server_identity.public_key().to_vec();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let server_identity = server_identity.clone();
    let server = tokio::spawn(async move {
        let accepted = crate::secure::accept(server_io, &server_identity, server_peer_identity())
            .await
            .unwrap();
        let mut connection = accepted.connection;
        crate::secure::write_ready(&mut connection).await.unwrap();
        connection
    });
    let client = crate::secure::connect(
        client_io,
        client_identity,
        client_peer_identity(),
        "server",
        &expected_key,
    )
    .await
    .unwrap();
    let server = server.await.unwrap();
    (client, server)
}

#[tokio::test]
async fn delivers_event_with_acknowledgement() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;

    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        let message_id = EventEnvelope::decode(&frame.payload).unwrap().message_id;
        server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    frame.sequence,
                    message_id.ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });

    let pending = PendingFrame::new(
        QueuedFrame::new(Command::TextPayload, b"hello".to_vec()).unwrap(),
        1,
    );
    let receipt = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    assert_eq!(receipt.next_offset, None);
    server_task.await.unwrap();
}

#[tokio::test]
async fn event_rejection_is_permanent() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;

    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        server
            .write_frame(
                &Frame::try_new(Command::PeerError, 0, frame.sequence, b"bad event".to_vec())
                    .unwrap(),
            )
            .await
            .unwrap();
    });

    let pending = PendingFrame::new(
        QueuedFrame::new(Command::TextPayload, b"hello".to_vec()).unwrap(),
        2,
    );
    let err = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap_err();
    assert!(matches!(err, DeliveryError::Rejected(_)));
    assert!(!err.is_retryable());
    server_task.await.unwrap();
}

#[tokio::test]
async fn expired_event_rejection_is_typed_and_permanent() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;

    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        server
            .write_frame(
                &Frame::try_new(
                    Command::PeerError,
                    0,
                    frame.sequence,
                    b"event timestamp is outside the accepted window".to_vec(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });

    let pending = PendingFrame::new(
        QueuedFrame::new(Command::TextPayload, b"hello".to_vec()).unwrap(),
        4,
    );
    let err = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap_err();
    assert!(matches!(err, DeliveryError::Expired(_)));
    assert!(!err.is_retryable());
    server_task.await.unwrap();
}

#[tokio::test]
async fn event_ack_for_another_message_is_a_protocol_error() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;

    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    frame.sequence,
                    MessageId([0xEE; 16]).ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });

    let pending = PendingFrame::new(
        QueuedFrame::new(Command::TextPayload, b"hello".to_vec()).unwrap(),
        3,
    );
    let err = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap_err();
    assert!(matches!(err, DeliveryError::Protocol(_)));
    assert!(err.is_retryable());
    server_task.await.unwrap();
}

#[tokio::test]
async fn silent_event_ack_ends_the_attempt_instead_of_replaying_on_the_stream() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;

    // The server stays silent. The client must not replay on the same stream,
    // where a duplicate ACK from the first attempt could be misread as this
    // attempt's ACK; it ends the attempt so the worker reconnects instead.
    let pending = PendingFrame::new(
        QueuedFrame::new(Command::TextPayload, b"reliable".to_vec()).unwrap(),
        42,
    );
    let error = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap_err();
    assert!(matches!(error, DeliveryError::Timeout(_)), "{error:?}");
    assert!(error.is_retryable());

    // Exactly one attempt reached the wire, and no replay followed it.
    let first = server.read_frame().await.unwrap();
    assert_eq!(first.sequence, 42);
    assert!(
        timeout(Duration::from_millis(200), server.read_frame())
            .await
            .is_err(),
        "the client must not replay on the same stream"
    );
}

#[tokio::test]
async fn delivers_file_chunk_with_offset_ack() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;
    let transfer = TransferId([0xAB; 16]);

    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        let ack = FileOffset {
            transfer_id: transfer,
            next_offset: 4096,
        };
        server
            .write_frame(
                &Frame::try_new(Command::FileAck, 0, frame.sequence, ack.encode()).unwrap(),
            )
            .await
            .unwrap();
    });

    let (tx, _rx) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_file(Command::FileChunk, vec![0u8; 8], transfer, tx).unwrap(),
        5,
    );
    let receipt = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    assert_eq!(receipt.next_offset, Some(4096));
    server_task.await.unwrap();
}

#[tokio::test]
async fn file_resume_ack_marks_batch_replay_required() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;
    let transfer = TransferId([0xAC; 16]);

    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        let ack = FileOffset {
            transfer_id: transfer,
            next_offset: 4096,
        };
        server
            .write_frame(
                &Frame::try_new(Command::FileResume, 0, frame.sequence, ack.encode()).unwrap(),
            )
            .await
            .unwrap();
    });

    let (tx, _rx) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_file(Command::FileChunk, vec![0u8; 8], transfer, tx).unwrap(),
        6,
    );
    let receipt = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    assert_eq!(receipt.next_offset, Some(4096));
    assert!(receipt.resume_required);
    server_task.await.unwrap();
}

#[tokio::test]
async fn delivers_batch_with_accept_ack() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;
    let batch = TransferId([0xCD; 16]);

    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        server
            .write_frame(
                &Frame::try_new(
                    Command::FileBatchAccept,
                    0,
                    frame.sequence,
                    batch.0.to_vec(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });

    let (tx, _rx) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_batch(Command::FileBatchStart, Vec::new(), batch, tx).unwrap(),
        6,
    );
    let receipt = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    assert_eq!(receipt.next_offset, None);
    server_task.await.unwrap();
}

#[tokio::test]
async fn silent_file_ack_ends_the_connection_attempt_without_replay() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;
    let transfer = TransferId([0xDE; 16]);
    let (tx, _rx) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_file(Command::FileChunk, vec![0u8; 8], transfer, tx).unwrap(),
        7,
    );
    let error = deliver_pending_frame(&mut client, &pending, &fast_file_config())
        .await
        .unwrap_err();
    assert!(matches!(error, DeliveryError::Timeout(_)));
    assert!(error.is_retryable());
    assert_eq!(server.read_frame().await.unwrap().sequence, 7);
    assert!(timeout(Duration::from_millis(100), server.read_frame())
        .await
        .is_err());
}

#[tokio::test]
async fn silent_batch_ack_ends_the_connection_attempt_without_replay() {
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, mut server) = establish_pair(&server_identity, &client_identity).await;
    let batch = TransferId([0xDF; 16]);
    let (tx, _rx) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_batch(Command::FileBatchStart, Vec::new(), batch, tx).unwrap(),
        8,
    );
    let error = deliver_pending_frame(&mut client, &pending, &fast_file_config())
        .await
        .unwrap_err();
    assert!(matches!(error, DeliveryError::Timeout(_)));
    assert!(error.is_retryable());
    assert_eq!(server.read_frame().await.unwrap().sequence, 8);
    assert!(timeout(Duration::from_millis(100), server.read_frame())
        .await
        .is_err());
}

// ------------------------------------------------------------------
// Connection worker tests: the worker runs against in-memory frame
// connections and a scripted fake adapter, so reconnect, keep-frame,
// rejection, and shutdown behavior are testable without sockets.
// ------------------------------------------------------------------

struct MemoryConnection {
    io: tokio::io::DuplexStream,
}

impl DeliveryConnection for MemoryConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        let bytes = frame.encode();
        let len = (bytes.len() as u32).to_be_bytes();
        tokio::io::AsyncWriteExt::write_all(&mut self.io, &len)
            .await
            .map_err(|e| e.to_string())?;
        tokio::io::AsyncWriteExt::write_all(&mut self.io, &bytes)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        let mut len = [0u8; 4];
        tokio::io::AsyncReadExt::read_exact(&mut self.io, &mut len)
            .await
            .map_err(|e| e.to_string())?;
        let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
        tokio::io::AsyncReadExt::read_exact(&mut self.io, &mut buf)
            .await
            .map_err(|e| e.to_string())?;
        let (frame, _) = Frame::decode(&buf).map_err(|e| e.to_string())?;
        Ok(frame)
    }
}

struct WindowConnection(MemoryConnection);

impl DeliveryConnection for WindowConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        self.0.write_frame(frame).await
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        self.0.read_frame().await
    }

    fn negotiated_capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            audio_v1: false,
            audio_quality_v1: false,
            audio_profiles_v1: false,
            audio_fast_start_v1: false,
            file_sliding_window: true,
            image_compressed_chunks: false,
            pairing_commit_proof: false,
            composite_clipboard: false,
            archive_resource_updates: false,
            lazy_clipboard: false,
            lazy_clipboard_receive_disabled: false,
        }
    }
}

struct ImageConnection(MemoryConnection);

impl DeliveryConnection for ImageConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        self.0.write_frame(frame).await
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        self.0.read_frame().await
    }

    fn negotiated_capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            audio_v1: false,
            audio_quality_v1: false,
            audio_profiles_v1: false,
            audio_fast_start_v1: false,
            file_sliding_window: false,
            image_compressed_chunks: true,
            pairing_commit_proof: false,
            composite_clipboard: false,
            archive_resource_updates: false,
            lazy_clipboard: false,
            lazy_clipboard_receive_disabled: false,
        }
    }
}

#[tokio::test]
async fn negotiated_image_chunks_reassemble_before_final_ack() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let content = crate::protocol::pack_rgba_image(512, 512, &vec![4; 512 * 512 * 4]).unwrap();
    let expected = content.clone();
    let event = SharedEvent::encode(Command::ImagePayload, content).unwrap();
    let mut server = MemoryConnection { io: server_io };
    let server_task = tokio::spawn(async move {
        let mut assembler = crate::image_chunks::ImageAssembler::default();
        loop {
            let frame = server.read_frame().await.unwrap();
            assert_eq!(frame.command, Command::ImageChunk);
            let (id, complete) = assembler.accept(&frame.payload).unwrap();
            server
                .write_frame(
                    &Frame::try_new(Command::EventAck, 0, frame.sequence, id.ack_payload())
                        .unwrap(),
                )
                .await
                .unwrap();
            if let Some(envelope) = complete {
                assert_eq!(envelope.content, expected);
                break;
            }
        }
    });
    let pending = PendingFrame::new(event.queued(), 9);
    let mut client = ImageConnection(MemoryConnection { io: client_io });
    timeout(
        Duration::from_secs(2),
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT),
    )
    .await
    .unwrap()
    .unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn file_window_sends_all_chunks_before_waiting_for_cumulative_acks() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let transfer_id = TransferId([0x46; 16]);
    let mut server = MemoryConnection { io: server_io };
    let server_task = tokio::spawn(async move {
        let mut received = Vec::new();
        for _ in 0..3 {
            received.push(server.read_frame().await.unwrap());
        }
        for (index, frame) in received.iter().enumerate() {
            server
                .write_frame(
                    &Frame::try_new(
                        Command::FileAck,
                        0,
                        frame.sequence,
                        FileOffset {
                            transfer_id,
                            next_offset: ((index + 1) * 8) as u64,
                        }
                        .encode(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
        }
    });
    let chunks = (0..3)
        .map(|index| {
            crate::protocol::FileChunkPayload {
                transfer_id,
                offset: index * 8,
                data: vec![index as u8; 8],
            }
            .encode()
            .unwrap()
        })
        .collect();
    let (completion, _) = oneshot::channel();
    let queued = QueuedFrame::confirmed_file_window(chunks, transfer_id, completion).unwrap();
    assert_eq!(queued.sequence_span(), 3);
    let pending = PendingFrame::new(queued, 9);
    let mut client = WindowConnection(MemoryConnection { io: client_io });
    let receipt = timeout(
        Duration::from_secs(1),
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(receipt.next_offset, Some(24));
    assert!(!receipt.resume_required);
    server_task.await.unwrap();
}

#[tokio::test]
async fn file_window_returns_confirmed_prefix_when_later_ack_times_out() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let transfer_id = TransferId([0x47; 16]);
    let mut server = MemoryConnection { io: server_io };
    let server_task = tokio::spawn(async move {
        let first = server.read_frame().await.unwrap();
        server.read_frame().await.unwrap();
        server
            .write_frame(
                &Frame::try_new(
                    Command::FileAck,
                    0,
                    first.sequence,
                    FileOffset {
                        transfer_id,
                        next_offset: 8,
                    }
                    .encode(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    });
    let chunks = (0..2)
        .map(|index| {
            crate::protocol::FileChunkPayload {
                transfer_id,
                offset: index * 8,
                data: vec![1; 8],
            }
            .encode()
            .unwrap()
        })
        .collect();
    let (completion, _) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_file_window(chunks, transfer_id, completion).unwrap(),
        1,
    );
    let config =
        DeliveryConfig::try_new(Duration::from_millis(10), Duration::from_millis(20)).unwrap();
    let mut client = WindowConnection(MemoryConnection { io: client_io });
    let receipt = deliver_pending_frame(&mut client, &pending, &config)
        .await
        .unwrap();
    assert_eq!(receipt.next_offset, Some(8));
    assert!(receipt.resume_required);
    server_task.await.unwrap();
}

#[tokio::test]
async fn file_window_falls_back_to_stop_and_wait_without_negotiation() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let transfer_id = TransferId([0x48; 16]);
    let mut server = MemoryConnection { io: server_io };
    let server_task = tokio::spawn(async move {
        for index in 0..2 {
            let frame = server.read_frame().await.unwrap();
            assert_eq!(frame.sequence, index + 5);
            server
                .write_frame(
                    &Frame::try_new(
                        Command::FileAck,
                        0,
                        frame.sequence,
                        FileOffset {
                            transfer_id,
                            next_offset: (index + 1) as u64 * 8,
                        }
                        .encode(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
        }
    });
    let chunks = (0..2)
        .map(|index| {
            crate::protocol::FileChunkPayload {
                transfer_id,
                offset: index * 8,
                data: vec![1; 8],
            }
            .encode()
            .unwrap()
        })
        .collect();
    let (completion, _) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_file_window(chunks, transfer_id, completion).unwrap(),
        5,
    );
    let mut client = MemoryConnection { io: client_io };
    let receipt = deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    assert_eq!(receipt.next_offset, Some(16));
    server_task.await.unwrap();
}

/// Deliver four chunks with a simulated per-acknowledgement delay. Returns the
/// elapsed time and how many chunks the receiver had read before it wrote its
/// first acknowledgement: 4 proves the windowed path pipelines, 1 proves
/// stop-and-wait serializes.
async fn delayed_four_megabyte_delivery(
    delay: Duration,
    window_enabled: bool,
) -> (Duration, usize) {
    let (client_io, server_io) = tokio::io::duplex(8 * 1024 * 1024);
    let transfer_id = TransferId([0x49; 16]);
    let chunks = (0..4)
        .map(|index| {
            crate::protocol::FileChunkPayload {
                transfer_id,
                offset: index * crate::protocol::FILE_CHUNK_SIZE as u64,
                data: vec![index as u8; crate::protocol::FILE_CHUNK_SIZE],
            }
            .encode()
            .unwrap()
        })
        .collect();
    let (completion, _) = oneshot::channel();
    let pending = PendingFrame::new(
        QueuedFrame::confirmed_file_window(chunks, transfer_id, completion).unwrap(),
        1,
    );
    let pipelined = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = pipelined.clone();
    let server_task = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_io };
        if window_enabled {
            let mut frames = Vec::new();
            for _ in 0..4 {
                frames.push(server.read_frame().await.unwrap());
            }
            observed.store(frames.len(), std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            for (index, frame) in frames.iter().enumerate() {
                server
                    .write_frame(
                        &Frame::try_new(
                            Command::FileAck,
                            0,
                            frame.sequence,
                            FileOffset {
                                transfer_id,
                                next_offset: (index + 1) as u64
                                    * crate::protocol::FILE_CHUNK_SIZE as u64,
                            }
                            .encode(),
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
        } else {
            for index in 0..4 {
                let frame = server.read_frame().await.unwrap();
                if index == 0 {
                    observed.store(1, std::sync::atomic::Ordering::SeqCst);
                }
                tokio::time::sleep(delay).await;
                server
                    .write_frame(
                        &Frame::try_new(
                            Command::FileAck,
                            0,
                            frame.sequence,
                            FileOffset {
                                transfer_id,
                                next_offset: (index + 1) as u64
                                    * crate::protocol::FILE_CHUNK_SIZE as u64,
                            }
                            .encode(),
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
            }
        }
    });
    let started = std::time::Instant::now();
    let receipt = if window_enabled {
        let mut client = WindowConnection(MemoryConnection { io: client_io });
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
            .await
            .unwrap()
    } else {
        let mut client = MemoryConnection { io: client_io };
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
            .await
            .unwrap()
    };
    let elapsed = started.elapsed();
    assert_eq!(
        receipt.next_offset,
        Some(4 * crate::protocol::FILE_CHUNK_SIZE as u64)
    );
    server_task.await.unwrap();
    (elapsed, pipelined.load(std::sync::atomic::Ordering::SeqCst))
}

#[tokio::test]
async fn four_megabyte_window_removes_per_chunk_ack_serialization() {
    for delay in [Duration::from_millis(80), Duration::from_millis(150)] {
        let (legacy, legacy_pipelined) = delayed_four_megabyte_delivery(delay, false).await;
        let (window, window_pipelined) = delayed_four_megabyte_delivery(delay, true).await;
        eprintln!(
            "simulated_ack_delay_ms={} stop_wait_ms={} window_ms={}",
            delay.as_millis(),
            legacy.as_millis(),
            window.as_millis()
        );
        // Assert the protocol structure rather than wall-clock latency: a
        // loaded CI runner can inflate either measurement by hundreds of
        // milliseconds, which made the previous `window + delay < legacy`
        // comparison fail spuriously. The windowed path must keep every chunk
        // in flight before it waits for the first acknowledgement, and
        // stop-and-wait must send one chunk per acknowledgement.
        assert_eq!(
            window_pipelined, 4,
            "the windowed path must pipeline every chunk before the first ACK"
        );
        assert_eq!(
            legacy_pipelined, 1,
            "stop-and-wait must wait for an acknowledgement after each chunk"
        );
        // A tokio timer never fires early, so four serialized waits make this
        // bound deterministic even under load.
        assert!(
            legacy >= 3 * delay,
            "stop-and-wait must serialize a wait per chunk: {legacy:?} for {delay:?}"
        );
    }
}

struct FakeAdapter {
    connects: tokio::sync::Mutex<
        std::collections::VecDeque<Result<(MemoryConnection, ResolvedCandidate), String>>,
    >,
    sessions: std::sync::Mutex<Vec<(String, ConnectionInterface, String, u64)>>,
    active_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    connect_calls: std::sync::atomic::AtomicUsize,
    /// When set, `refresh_candidates` never returns. Models the settings
    /// lock contending or its owning task wedging — the park point that
    /// froze the live link. The worker must still reach `connect`.
    hang_refresh: std::sync::atomic::AtomicBool,
    lan_upgrade: Vec<ResolvedCandidate>,
    learn_lan_after_connect: bool,
}

struct FakeSessionLease {
    active_sessions: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl Drop for FakeSessionLease {
    fn drop(&mut self) {
        self.active_sessions
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl ConnectionAdapter for FakeAdapter {
    type Connection = MemoryConnection;
    type SessionLease = FakeSessionLease;

    async fn connect(
        &self,
        _hostname: &str,
        _candidates: &[ResolvedCandidate],
    ) -> Result<(MemoryConnection, ResolvedCandidate), String> {
        self.connect_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.connects
            .lock()
            .await
            .pop_front()
            .unwrap_or_else(|| Err("no more connections scripted".to_string()))
    }

    fn register_session(
        &self,
        hostname: &str,
        interface: ConnectionInterface,
        address: &str,
        latency_ms: u64,
    ) -> FakeSessionLease {
        self.active_sessions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.sessions.lock().unwrap().push((
            hostname.to_string(),
            interface,
            address.to_string(),
            latency_ms,
        ));
        FakeSessionLease {
            active_sessions: self.active_sessions.clone(),
        }
    }

    fn record_protocol_error(&self, _hostname: &str, _error: &str) {}
    fn clear_protocol_error(&self, _hostname: &str) {}

    async fn refresh_candidates(
        &self,
        _hostname: &str,
        candidates: &mut Vec<ResolvedCandidate>,
    ) -> bool {
        if self.hang_refresh.load(std::sync::atomic::Ordering::SeqCst) {
            // Never resolves; the worker relies on its refresh_timeout to
            // proceed past this await.
            std::future::pending::<()>().await;
        }
        if self.learn_lan_after_connect
            && self.connect_calls.load(std::sync::atomic::Ordering::SeqCst) == 1
        {
            candidates.extend(self.lan_upgrade.iter().cloned());
            return true;
        }
        false
    }

    async fn lan_upgrade_candidates(&self, _hostname: &str) -> Vec<ResolvedCandidate> {
        self.lan_upgrade.clone()
    }
}

fn fast_worker_config() -> WorkerConfig {
    WorkerConfig {
        heartbeat_interval: Duration::from_secs(30),
        heartbeat_ack_timeout: Duration::from_millis(100),
        reconnect_delay: Duration::from_millis(10),
        refresh_timeout: Duration::from_secs(5),
        pending_frame_ttl: Duration::from_secs(5 * 60),
        delivery: DeliveryConfig::DEFAULT,
        retry_wakeup: std::sync::Arc::new(tokio::sync::Notify::new()),
        candidate_updates: None,
        upgrade_lan_on_heartbeat: false,
    }
}

fn fast_file_config() -> DeliveryConfig {
    DeliveryConfig::try_new(Duration::from_millis(50), Duration::from_millis(50)).unwrap()
}

fn scripted_adapter(
    connects: Vec<Result<(MemoryConnection, ResolvedCandidate), String>>,
) -> FakeAdapter {
    FakeAdapter {
        connects: tokio::sync::Mutex::new(connects.into()),
        sessions: std::sync::Mutex::new(Vec::new()),
        active_sessions: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        connect_calls: std::sync::atomic::AtomicUsize::new(0),
        hang_refresh: std::sync::atomic::AtomicBool::new(false),
        lan_upgrade: Vec::new(),
        learn_lan_after_connect: false,
    }
}

#[tokio::test(start_paused = true)]
async fn worker_keeps_overlay_after_failed_lan_upgrade_then_switches_after_authentication() {
    let overlay = resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2");
    let lan = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let (overlay_client, overlay_server) = tokio::io::duplex(4096);
    let (lan_client, lan_server) = tokio::io::duplex(4096);
    let mut adapter = scripted_adapter(vec![
        Ok((MemoryConnection { io: overlay_client }, overlay.clone())),
        Err("LAN still unavailable".to_string()),
        Ok((MemoryConnection { io: lan_client }, lan.clone())),
    ]);
    adapter.lan_upgrade = vec![lan];
    let (priority_tx, priority_rx) = mpsc::channel(1);
    let (bulk_tx, bulk_rx) = mpsc::channel(1);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut config = fast_worker_config();
    config.upgrade_lan_on_heartbeat = true;
    priority_tx
        .send(QueuedFrame::new(Command::PairingCancel, vec![]).unwrap())
        .await
        .unwrap();
    config.retry_wakeup.notify_one();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            &adapter,
            &config,
            vec![overlay],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await;
        adapter.sessions.into_inner().unwrap()
    });

    let mut server = MemoryConnection { io: overlay_server };
    assert_eq!(
        server.read_frame().await.unwrap().command,
        Command::PairingCancel
    );
    for _ in 0..2 {
        let heartbeat = timeout(Duration::from_secs(40), server.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(heartbeat.command, Command::Heartbeat);
        let ack = Frame::try_new(Command::HeartbeatAck, 0, heartbeat.sequence, vec![]).unwrap();
        server.write_frame(&ack).await.unwrap();
    }
    let mut server = MemoryConnection { io: lan_server };
    let heartbeat = timeout(Duration::from_secs(40), server.read_frame())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(heartbeat.command, Command::Heartbeat);
    shutdown_tx.send(true).unwrap();
    let sessions = worker.await.unwrap();
    assert_eq!(
        sessions.iter().map(|session| session.1).collect::<Vec<_>>(),
        [ConnectionInterface::Tailscale, ConnectionInterface::Lan]
    );
    drop((priority_tx, bulk_tx));
}

#[tokio::test(start_paused = true)]
async fn learned_lan_gets_immediate_heartbeat_without_subtracting_the_interval() {
    let overlay = resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2");
    let lan = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let (client, server) = tokio::io::duplex(4096);
    let mut adapter =
        scripted_adapter(vec![Ok((MemoryConnection { io: client }, overlay.clone()))]);
    adapter.learn_lan_after_connect = true;
    adapter.lan_upgrade = vec![lan];
    let (_priority_tx, priority_rx) = mpsc::channel(1);
    let (_bulk_tx, bulk_rx) = mpsc::channel(1);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut config = fast_worker_config();
    config.upgrade_lan_on_heartbeat = true;
    config.heartbeat_interval = Duration::MAX;
    let worker = tokio::spawn(async move {
        run_connection_worker(
            &adapter,
            &config,
            vec![overlay],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await;
    });
    let mut server = MemoryConnection { io: server };
    let heartbeat = timeout(Duration::from_secs(1), server.read_frame())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(heartbeat.command, Command::Heartbeat);
    shutdown_tx.send(true).unwrap();
    worker.await.unwrap();
}

#[tokio::test]
async fn worker_delivers_frames_and_registers_session() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let adapter = std::sync::Arc::new(scripted_adapter(vec![Ok((
        MemoryConnection { io: client_io },
        candidate.clone(),
    ))]));

    let server = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_io };
        let frame = server.read_frame().await.unwrap();
        let transfer = TransferId([0x11; 16]);
        let ack = FileOffset {
            transfer_id: transfer,
            next_offset: 1024,
        };
        server
            .write_frame(
                &Frame::try_new(Command::FileAck, 0, frame.sequence, ack.encode()).unwrap(),
            )
            .await
            .unwrap();
    });

    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (bulk_tx, bulk_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &fast_worker_config(),
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    let (completion_tx, mut completion_rx) = oneshot::channel();
    let queued = QueuedFrame::confirmed_file(
        Command::FileChunk,
        vec![0u8; 8],
        TransferId([0x11; 16]),
        completion_tx,
    )
    .unwrap();
    priority_tx.send(queued).await.unwrap();

    let receipt = timeout(Duration::from_secs(2), &mut completion_rx)
        .await
        .expect("delivery completion")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.next_offset, Some(1024));
    server.await.unwrap();
    assert_eq!(
        adapter
            .active_sessions
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the session lease must remain active while the worker owns the connection"
    );

    // Worker keeps running after the delivery: drop senders to let it
    // exit, then verify the session was registered.
    drop(priority_tx);
    drop(bulk_tx);
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
    let sessions = adapter.sessions.lock().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].0, "peer");
    assert_eq!(sessions[0].1, ConnectionInterface::Lan);
    assert_eq!(
        adapter
            .active_sessions
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the session lease must be released when the worker exits"
    );
}

#[tokio::test]
async fn worker_wakes_reconnect_backoff_when_new_work_arrives() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let transfer_id = TransferId([0x29; 16]);
    let adapter = std::sync::Arc::new(scripted_adapter(vec![
        Err("network offline".to_string()),
        Ok((MemoryConnection { io: client_io }, candidate.clone())),
    ]));

    let server = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_io };
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::FileChunk);
        server
            .write_frame(
                &Frame::try_new(
                    Command::FileAck,
                    0,
                    frame.sequence,
                    FileOffset {
                        transfer_id,
                        next_offset: 8,
                    }
                    .encode(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });

    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (bulk_tx, bulk_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut config = fast_worker_config();
    config.reconnect_delay = Duration::from_secs(5);
    let wakeup = config.retry_wakeup.clone();
    let config_for_worker = config.clone();
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &config_for_worker,
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    timeout(Duration::from_secs(1), async {
        while adapter
            .connect_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            < 1
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("initial failed connection attempt");

    let (completion_tx, mut completion_rx) = oneshot::channel();
    priority_tx
        .send(
            QueuedFrame::confirmed_file(
                Command::FileChunk,
                vec![0u8; 8],
                transfer_id,
                completion_tx,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    wakeup.notify_one();

    let receipt = timeout(Duration::from_millis(250), &mut completion_rx)
        .await
        .expect("new work should interrupt reconnect backoff")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.next_offset, Some(8));
    assert_eq!(
        adapter
            .connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the worker should reconnect immediately after the wakeup"
    );

    server.await.unwrap();
    drop(priority_tx);
    drop(bulk_tx);
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
}

/// S2-F2: a delivery failure after a successful handshake must back off before
/// reconnecting. Without the backoff the worker reconnects immediately, which is
/// exactly what the virtual clock exposes here: nothing may happen before
/// `reconnect_delay` elapses.
#[tokio::test(start_paused = true)]
async fn delivery_failure_backoff_delays_the_next_reconnect() {
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let tid = transfer_id(0x2c);
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (second_client_io, _second_server_io) = tokio::io::duplex(64 * 1024);
    let adapter = Arc::new(scripted_adapter(vec![
        Ok((MemoryConnection { io: client_io }, candidate.clone())),
        Ok((
            MemoryConnection {
                io: second_client_io,
            },
            candidate.clone(),
        )),
    ]));

    // Accept the handshake, read one frame, then drop the connection without an
    // ACK so the delivery attempt fails.
    let server = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_io };
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::FileChunk);
    });

    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (bulk_tx, bulk_rx) = mpsc::channel(4);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut config = fast_worker_config();
    config.reconnect_delay = Duration::from_secs(5);
    let config_for_worker = config.clone();
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &config_for_worker,
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    let (completion_tx, _completion_rx) = oneshot::channel();
    priority_tx
        .send(
            QueuedFrame::confirmed_file(Command::FileChunk, vec![0u8; 8], tid, completion_tx)
                .unwrap(),
        )
        .await
        .unwrap();
    server.await.unwrap();

    let calls = || {
        adapter
            .connect_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    };
    for _ in 0..500 {
        tokio::task::yield_now().await;
    }
    assert_eq!(calls(), 1, "the first attempt should connect exactly once");

    tokio::time::advance(Duration::from_secs(4)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        calls(),
        1,
        "the worker reconnected before reconnect_delay elapsed, so the delivery-failure backoff is missing"
    );

    tokio::time::advance(Duration::from_secs(2)).await;
    for _ in 0..200 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        calls(),
        2,
        "the worker did not reconnect after reconnect_delay elapsed"
    );

    let _ = shutdown_tx.send(true);
    drop(priority_tx);
    drop(bulk_tx);
    worker.abort();
    let _ = worker.await;
}

#[tokio::test]
async fn worker_reselects_the_preferred_route_after_receiver_requests_batch_replay() {
    let (fallback_client, fallback_server) = tokio::io::duplex(64 * 1024);
    let (preferred_client, preferred_server) = tokio::io::duplex(64 * 1024);
    let fallback = resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2");
    let preferred = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let adapter = std::sync::Arc::new(scripted_adapter(vec![
        Ok((
            MemoryConnection {
                io: fallback_client,
            },
            fallback.clone(),
        )),
        Ok((
            MemoryConnection {
                io: preferred_client,
            },
            preferred.clone(),
        )),
    ]));

    // The receiver has restarted and no longer has the in-memory batch
    // transaction. It asks the sender to replay the batch from its persisted
    // offset while the first route race has temporarily landed on Tailscale.
    let fallback_task = tokio::spawn(async move {
        let mut server = MemoryConnection {
            io: fallback_server,
        };
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::FileChunk);
        let resume = FileOffset {
            transfer_id: TransferId([0x44; 16]),
            next_offset: 4096,
        };
        server
            .write_frame(
                &Frame::try_new(Command::FileResume, 0, frame.sequence, resume.encode()).unwrap(),
            )
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let preferred_task = tokio::spawn(async move {
        let _server = MemoryConnection {
            io: preferred_server,
        };
        std::future::pending::<()>().await;
    });

    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (bulk_tx, bulk_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &fast_worker_config(),
            vec![preferred, fallback],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    let (completion_tx, mut completion_rx) = oneshot::channel();
    priority_tx
        .send(
            QueuedFrame::confirmed_file(
                Command::FileChunk,
                vec![0u8; 8],
                TransferId([0x44; 16]),
                completion_tx,
            )
            .unwrap(),
        )
        .await
        .unwrap();

    let receipt = timeout(Duration::from_secs(2), &mut completion_rx)
        .await
        .expect("receiver resume receipt")
        .unwrap()
        .unwrap();
    assert!(receipt.resume_required);
    timeout(Duration::from_millis(500), async {
        while adapter.sessions.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a receiver replay request must trigger a fresh preferred-route race");

    {
        let sessions = adapter.sessions.lock().unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].1, ConnectionInterface::Tailscale);
        assert_eq!(sessions[1].1, ConnectionInterface::Lan);
    }

    drop(priority_tx);
    drop(bulk_tx);
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
    fallback_task.abort();
    preferred_task.abort();
}

#[test]
fn receiver_replay_reselects_only_file_chunks_sent_over_a_fallback_route() {
    let preferred = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let fallback = resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2");
    let candidates = [preferred.clone(), fallback.clone()];
    let replay = DeliveryReceipt {
        next_offset: Some(4096),
        resume_required: true,
    };
    let accepted = DeliveryReceipt {
        next_offset: Some(4096),
        resume_required: false,
    };

    assert!(super::worker::should_reselect_route_after_receipt(
        Command::FileChunk,
        &replay,
        &fallback,
        &candidates,
    ));
    assert!(!super::worker::should_reselect_route_after_receipt(
        Command::FileMeta,
        &replay,
        &fallback,
        &candidates,
    ));
    assert!(!super::worker::should_reselect_route_after_receipt(
        Command::FileChunk,
        &replay,
        &preferred,
        &candidates,
    ));
    assert!(!super::worker::should_reselect_route_after_receipt(
        Command::FileChunk,
        &accepted,
        &fallback,
        &candidates,
    ));
}

#[tokio::test]
async fn worker_reaches_connect_when_refresh_hangs() {
    // Regression: a wedged candidate refresh (settings-lock contention or a
    // stalled settings task) must not park the worker before it connects.
    // Without the refresh_timeout bound the worker would await here forever
    // and the link could never self-heal — the exact live freeze observed.
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let adapter = std::sync::Arc::new(scripted_adapter(vec![Ok((
        MemoryConnection { io: client_io },
        candidate.clone(),
    ))]));
    adapter
        .hang_refresh
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let server = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_io };
        let frame = server.read_frame().await.unwrap();
        let ack = FileOffset {
            transfer_id: TransferId([0x33; 16]),
            next_offset: 512,
        };
        server
            .write_frame(
                &Frame::try_new(Command::FileAck, 0, frame.sequence, ack.encode()).unwrap(),
            )
            .await
            .unwrap();
    });

    let mut config = fast_worker_config();
    config.refresh_timeout = Duration::from_millis(50);
    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (bulk_tx, bulk_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &config,
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    let (completion_tx, mut completion_rx) = oneshot::channel();
    let queued = QueuedFrame::confirmed_file(
        Command::FileChunk,
        vec![0u8; 8],
        TransferId([0x33; 16]),
        completion_tx,
    )
    .unwrap();
    priority_tx.send(queued).await.unwrap();

    let receipt = timeout(Duration::from_secs(2), &mut completion_rx)
        .await
        .expect("delivery must complete despite the hanging refresh")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.next_offset, Some(512));
    assert!(
        adapter
            .connect_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1,
        "worker must reach connect even though refresh never returns"
    );

    server.await.unwrap();
    drop(priority_tx);
    drop(bulk_tx);
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn worker_keeps_pending_frame_across_reconnect() {
    let (client_a, server_a) = tokio::io::duplex(64 * 1024);
    let (client_b, server_b) = tokio::io::duplex(64 * 1024);
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let adapter = std::sync::Arc::new(scripted_adapter(vec![
        Ok((MemoryConnection { io: client_a }, candidate.clone())),
        Ok((MemoryConnection { io: client_b }, candidate.clone())),
    ]));

    // First connection: the server reads the frame but stays silent, so
    // the delivery times out (file ACK window 50 ms, one attempt) and the
    // worker reconnects with the frame kept pending.
    let server_a_task = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_a };
        let _frame = server.read_frame().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    // Second connection: the server acknowledges the retried frame.
    let server_b_task = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_b };
        let frame = server.read_frame().await.unwrap();
        let ack = FileOffset {
            transfer_id: TransferId([0x22; 16]),
            next_offset: 2048,
        };
        server
            .write_frame(
                &Frame::try_new(Command::FileAck, 0, frame.sequence, ack.encode()).unwrap(),
            )
            .await
            .unwrap();
    });

    let mut config = fast_worker_config();
    config.delivery = fast_file_config();
    let config = std::sync::Arc::new(config);
    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (bulk_tx, bulk_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let adapter_for_worker = adapter.clone();
    let config_for_worker = config.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &config_for_worker,
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    let (completion_tx, mut completion_rx) = oneshot::channel();
    let queued = QueuedFrame::confirmed_file(
        Command::FileChunk,
        vec![0u8; 8],
        TransferId([0x22; 16]),
        completion_tx,
    )
    .unwrap();
    priority_tx.send(queued).await.unwrap();

    // The frame must be delivered on the second connection with the
    // same transfer, proving it survived the reconnect.
    let receipt = timeout(Duration::from_secs(3), &mut completion_rx)
        .await
        .expect("retried delivery completion")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.next_offset, Some(2048));

    drop(priority_tx);
    drop(bulk_tx);
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
    server_a_task.await.unwrap();
    server_b_task.await.unwrap();
    assert_eq!(
        adapter
            .connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

#[tokio::test]
async fn worker_drops_permanently_rejected_frames() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let adapter = std::sync::Arc::new(scripted_adapter(vec![Ok((
        MemoryConnection { io: client_io },
        candidate.clone(),
    ))]));

    let server = tokio::spawn(async move {
        let mut server = MemoryConnection { io: server_io };
        let frame = server.read_frame().await.unwrap();
        server
            .write_frame(
                &Frame::try_new(
                    Command::PeerError,
                    0,
                    frame.sequence,
                    b"rejected batch: quota".to_vec(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });

    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (bulk_tx, bulk_rx) = mpsc::channel(4);
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &fast_worker_config(),
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    let (completion_tx, mut completion_rx) = oneshot::channel();
    let queued = QueuedFrame::confirmed_batch(
        Command::FileBatchStart,
        Vec::new(),
        TransferId([0x33; 16]),
        completion_tx,
    )
    .unwrap();
    priority_tx.send(queued).await.unwrap();

    let err = timeout(Duration::from_secs(2), &mut completion_rx)
        .await
        .expect("rejection completion")
        .unwrap()
        .expect_err("rejected delivery must fail");
    assert!(matches!(err, DeliveryError::Rejected(_)));
    server.await.unwrap();

    // The worker keeps serving (rejections are dropped, not fatal):
    // drop senders and confirm clean exit without any reconnect.
    drop(priority_tx);
    drop(bulk_tx);
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        adapter
            .connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn worker_exits_on_shutdown() {
    let (client_io, _server_io) = tokio::io::duplex(64 * 1024);
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let adapter = std::sync::Arc::new(scripted_adapter(vec![Ok((
        MemoryConnection { io: client_io },
        candidate.clone(),
    ))]));

    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (_bulk_tx, bulk_rx) = mpsc::channel(4);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &fast_worker_config(),
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    // Let the worker connect first, then signal shutdown.
    tokio::time::sleep(Duration::from_millis(50)).await;
    shutdown_tx.send(true).unwrap();
    timeout(Duration::from_secs(2), worker)
        .await
        .expect("worker must exit on shutdown")
        .unwrap();
    drop(priority_tx);
}

/// S2-F5 CI gate, deterministic by construction: a full priority queue must not make the
/// production enqueue path discard a clipboard frame silently. With the channel at
/// capacity it waits for room (backpressure), and past the send timeout it reports
/// "Timed out queueing frame", which the caller turns into the visible
/// `delivery_stalled` warning. Either way the text is surfaced, never dropped.
///
/// The authenticated worker baseline measures latency separately. This gate fills
/// the channel deterministically to check that backpressure never loses text.
#[tokio::test]
async fn a_full_priority_queue_never_drops_a_text_frame_silently() {
    use crate::peer::pool::{enqueue_queued_frame, PoolSender};
    use tokio::sync::watch;

    let (priority_tx, mut priority_rx) = mpsc::channel(CHANNEL_SIZE);
    let (bulk_tx, _bulk_rx) = mpsc::channel(CHANNEL_SIZE);
    let (shutdown, _shutdown_rx) = watch::channel(false);
    let sender = PoolSender::new(priority_tx, bulk_tx, shutdown);

    // Fill the priority queue exactly to capacity.
    for _ in 0..CHANNEL_SIZE {
        sender
            .channel_for(Command::FileMeta)
            .try_send(QueuedFrame::new(Command::FileMeta, vec![0u8; 64]).unwrap())
            .unwrap();
    }
    assert_eq!(sender.channel_for(Command::FileMeta).capacity(), 0);

    let queued = QueuedFrame::new(Command::TextPayload, b"hello".to_vec()).unwrap();
    let target = ResolvedTarget::Tcp("192.168.1.2:19890".parse().unwrap());
    let enqueue = tokio::spawn(enqueue_queued_frame(sender.clone(), target, queued));

    // While the queue is full the enqueue must not have completed: reporting success
    // here would mean the frame had been dropped.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !enqueue.is_finished(),
        "a full priority queue must apply backpressure instead of reporting success"
    );

    // Free one slot so the enqueue can complete; it is appended behind the frames that
    // were already queued, so drain until it appears.
    let drained = priority_rx.recv().await.expect("the queued control frame");
    assert_eq!(drained.command(), Command::FileMeta);
    enqueue
        .await
        .unwrap()
        .expect("queueing succeeds as soon as there is room");

    let mut saw_text = false;
    for _ in 0..CHANNEL_SIZE {
        let frame = priority_rx.recv().await.expect("a queued frame");
        if frame.command() == Command::TextPayload {
            saw_text = true;
            break;
        }
    }
    assert!(
        saw_text,
        "the text frame must survive a full queue, not vanish"
    );

    // The signed budgets (`docs/performance-budgets.md`) are stated against a
    // frozen geometry: capacity 64 with a priority water mark of 48 (75%). This
    // test builds its own channel above, so filling it proves the mechanism but
    // says nothing about the real queue: shrinking the pool's channel would keep
    // every assertion above green while making the signed water mark
    // unreachable. Measure the capacity the pool actually builds, through the
    // same constructor production uses.
    let mut state = crate::peer::pool::ConnectionPoolState::new();
    let production = state
        .sender_for_candidates(
            "frozen-geometry-peer".to_string(),
            vec![ResolvedCandidate {
                candidate: PeerCandidate::new(ConnectionInterface::Lan, "192.168.1.9"),
                target: ResolvedTarget::Tcp("192.168.1.9:19890".parse().unwrap()),
            }],
            |_, _, priority_rx, bulk_rx, _, _, _| {
                // Keep the receivers alive so the sender reports its real
                // capacity; the worker is not under test here.
                std::mem::forget(priority_rx);
                std::mem::forget(bulk_rx);
            },
        )
        .expect("a sender for the frozen-geometry peer");
    let production_capacity = production.channel_for(Command::FileMeta).capacity();
    // The signed geometry is capacity 64 with a water mark of 48 (75%). Deriving
    // the capacity from the signed water mark keeps both numbers honest in one
    // comparison: the queue that ships must be exactly the queue the budget was
    // signed against, so neither the water mark nor the capacity can move alone.
    let signed_capacity = SIGNED_TEXT_WATERMARK * 4 / 3;
    assert_eq!(
        production_capacity, signed_capacity,
        "the signed budget is 64 slots with a water mark of {SIGNED_TEXT_WATERMARK} (75%); \
         the pool must build a priority queue of {signed_capacity} slots or the recorded \
         baseline no longer describes the queue that ships"
    );
}

struct AuthenticatedAdapter(tokio::sync::Mutex<Option<(SecureConnection, ResolvedCandidate)>>);
impl ConnectionAdapter for AuthenticatedAdapter {
    type Connection = SecureConnection;
    type SessionLease = ();
    async fn connect(
        &self,
        _hostname: &str,
        _candidates: &[ResolvedCandidate],
    ) -> Result<(Self::Connection, ResolvedCandidate), String> {
        self.0
            .lock()
            .await
            .take()
            .ok_or_else(|| "loopback connection already used".into())
    }
    fn register_session(
        &self,
        _hostname: &str,
        _interface: ConnectionInterface,
        _address: &str,
        _latency_ms: u64,
    ) {
    }
    fn record_protocol_error(&self, _hostname: &str, _error: &str) {}
    fn clear_protocol_error(&self, _hostname: &str) {}
    async fn refresh_candidates(
        &self,
        _hostname: &str,
        _candidates: &mut Vec<ResolvedCandidate>,
    ) -> bool {
        false
    }
}

async fn authenticated_pool_sender(
    pool: &mut crate::peer::pool::ConnectionPoolState,
    command: Command,
    server_identity: &Arc<DeviceIdentity>,
    client_identity: &DeviceIdentity,
) -> (
    crate::peer::pool::PoolSender,
    SecureConnection,
    tokio::task::JoinHandle<()>,
) {
    let (client, server) = establish_pair(server_identity, client_identity).await;
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    let adapter = AuthenticatedAdapter(tokio::sync::Mutex::new(Some((client, candidate.clone()))));
    let (task_tx, task_rx) = oneshot::channel();
    let sender = pool
        .sender_for_command(
            "server".into(),
            vec![candidate],
            command,
            move |candidates,
                  hostname,
                  priority,
                  bulk,
                  shutdown,
                  retry_wakeup,
                  candidate_updates| {
                let task = tokio::spawn(async move {
                    let config = WorkerConfig {
                        retry_wakeup,
                        candidate_updates: Some(candidate_updates),
                        ..WorkerConfig::default()
                    };
                    run_connection_worker(
                        &adapter, &config, candidates, hostname, priority, bulk, shutdown,
                    )
                    .await;
                });
                let _ = task_tx.send(task);
            },
        )
        .unwrap();
    // A reused sender does not spawn a second worker.
    let task = task_rx.await.unwrap_or_else(|_| tokio::spawn(async {}));
    (sender, server, task)
}

#[tokio::test]
async fn s2_f5_file_ack_does_not_block_text() {
    let mut pool = crate::peer::pool::ConnectionPoolState::new();
    let server_identity = server_identity();
    let client_identity = DeviceIdentity::generate_for_test();
    let (file_sender, mut file_server, file_worker) = authenticated_pool_sender(
        &mut pool,
        Command::FileMeta,
        &server_identity,
        &client_identity,
    )
    .await;
    let (text_sender, text_server, text_worker) = authenticated_pool_sender(
        &mut pool,
        Command::TextPayload,
        &server_identity,
        &client_identity,
    )
    .await;
    let shared = file_sender.same_channel(&text_sender);
    let entered = Arc::new(tokio::sync::Notify::new());
    let ready = entered.clone();
    let release_ack = Arc::new(tokio::sync::Notify::new());
    let allow_ack = release_ack.clone();
    let file_server_task = tokio::spawn(async move {
        let meta = file_server.read_frame().await.unwrap();
        assert_eq!(meta.command, Command::FileMeta);
        let meta_value: crate::sync::FileMeta = serde_json::from_slice(&meta.payload).unwrap();
        ready.notify_one();
        allow_ack.notified().await;
        file_server
            .write_frame(
                &Frame::try_new(
                    Command::FileAck,
                    0,
                    meta.sequence,
                    FileOffset {
                        transfer_id: meta_value.transfer_id.unwrap(),
                        next_offset: 0,
                    }
                    .encode(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        if shared {
            acknowledge_one_text(&mut file_server).await;
        }
    });
    let text_server_task = tokio::spawn(async move {
        let mut server = text_server;
        if !shared {
            acknowledge_one_text(&mut server).await;
        }
    });
    let meta = crate::sync::FileMeta {
        transfer_id: Some(transfer_id(0x12)),
        name: "empty.txt".into(),
        size: 0,
        hash: blake3::hash(&[]).to_hex().to_string(),
        chunk_size: crate::protocol::FILE_CHUNK_SIZE as u32,
        batch: None,
    };
    let (file_tx, file_rx) = oneshot::channel();
    file_sender
        .channel_for(Command::FileMeta)
        .send(
            QueuedFrame::confirmed_file(
                Command::FileMeta,
                serde_json::to_vec(&meta).unwrap(),
                transfer_id(0x12),
                file_tx,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    entered.notified().await;
    let start = std::time::Instant::now();
    let (tx, rx) = oneshot::channel();
    let mut text = QueuedFrame::new(Command::TextPayload, b"during file ACK".to_vec()).unwrap();
    text.completion = Some(tx);
    text_sender
        .channel_for(Command::TextPayload)
        .send(text)
        .await
        .unwrap();
    let text_before_ack = timeout(Duration::from_secs(2), rx).await;
    let elapsed = start.elapsed();
    release_ack.notify_one();
    file_rx.await.unwrap().unwrap();
    file_server_task.await.unwrap();
    text_server_task.await.unwrap();
    assert_eq!(pool.sender_count(), 2);
    pool.disconnect_file_transfer("server");
    file_worker.await.unwrap();
    assert_eq!(pool.sender_count(), 1);
    assert!(!text_worker.is_finished());
    pool.disconnect_hostname("server");
    text_worker.await.unwrap();
    assert_eq!(pool.sender_count(), 0);
    println!("text delivery while file ACK is held: {elapsed:?}");
    assert!(text_before_ack.is_ok(), "text waited for the held file ACK");
    text_before_ack.unwrap().unwrap().unwrap();
}
async fn acknowledge_one_text(server: &mut SecureConnection) {
    let frame = server.read_frame().await.unwrap();
    assert_eq!(frame.command, Command::TextPayload);
    let envelope = EventEnvelope::decode(&frame.payload).unwrap();
    server
        .write_frame(
            &Frame::try_new(
                Command::EventAck,
                0,
                frame.sequence,
                envelope.message_id.ack_payload(),
            )
            .unwrap(),
        )
        .await
        .unwrap();
}

include!("tests_performance.rs");

struct CompositeConnection(MemoryConnection, bool);
impl DeliveryConnection for CompositeConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        self.0.write_frame(frame).await
    }
    async fn read_frame(&mut self) -> Result<Frame, String> {
        self.0.read_frame().await
    }
    fn negotiated_capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            composite_clipboard: self.1,
            ..CapabilitySet::disabled()
        }
    }
}
fn composite_event() -> SharedEvent {
    use crate::composite::*;
    use rand::{RngCore, SeedableRng};
    let mut rgba = vec![0; 512 * 512 * 4];
    rand::rngs::StdRng::seed_from_u64(37).fill_bytes(&mut rgba);
    let bundle = PortableBundle {
        representations: vec![
            Representation {
                mime: Mime::Text,
                bytes: b"text and image".to_vec(),
            },
            Representation {
                mime: Mime::Png,
                bytes: packed_to_png(512, 512, &rgba).unwrap(),
            },
        ],
        resources: vec![],
        bindings: vec![],
        completeness: Completeness::Complete,
    };
    SharedEvent::encode(Command::CompositePayload, bundle.encode().unwrap()).unwrap()
}

/// Exercise the actual delivery cache, including retry and final-owner release.
/// Incompressible chunks retain their headers as well as the source body.
#[tokio::test]
async fn composite_cache_reuses_encrypted_chunks_and_releases_after_last_owner() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    use crate::composite::{Completeness, Mime, PortableBundle, Representation};
    use crate::protocol::composite::{AckResult, CompositeAck};
    let compressible = PortableBundle {
        representations: vec![Representation {
            mime: Mime::Text,
            bytes: vec![b'x'; 32 * 1024],
        }],
        resources: vec![],
        bindings: vec![],
        completeness: Completeness::Complete,
    };
    for event in [
        composite_event(),
        SharedEvent::encode(Command::CompositePayload, compressible.encode().unwrap()).unwrap(),
    ] {
        let queued = event.queued();
        let expected = EventEnvelope::decode(&queued.payload().unwrap()).unwrap();
        let pending = PendingFrame::new_for_peer(queued, 91, "fixture");
        let mut first_cache = None;
        for _ in 0..2 {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let mut client = CompositeConnection(MemoryConnection { io: a }, true);
            let expected_server = expected.clone();
            let task = tokio::spawn(async move {
                let mut server = MemoryConnection { io: b };
                let mut assembler = crate::composite::chunks::CompositeAssembler::for_test();
                loop {
                    let frame = server.read_frame().await.unwrap();
                    let accepted = assembler.accept(&frame.payload, 3).unwrap();
                    let terminal = accepted.complete.is_some();
                    if let Some((envelope, _, _)) = accepted.complete {
                        assert_eq!(envelope, expected_server);
                    }
                    let ack = CompositeAck {
                        message_id: accepted.metadata.message_id,
                        digest: accepted.metadata.digest,
                        chunk_index: accepted.metadata.index,
                        result: if terminal {
                            AckResult::Applied
                        } else {
                            AckResult::Chunk
                        },
                    };
                    server
                        .write_frame(
                            &Frame::try_new(Command::CompositeAck, 0, frame.sequence, ack.encode())
                                .unwrap(),
                        )
                        .await
                        .unwrap();
                    if terminal {
                        break;
                    }
                }
            });
            deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default())
                .await
                .unwrap();
            task.await.unwrap();
            let cache = pending.queued.composite_chunks.lock().unwrap();
            let cached = cache.as_ref().unwrap().as_ref().unwrap();
            assert!(!cached.chunks.is_empty());
            for chunk in &cached.chunks {
                assert!(
                    chunk.path().is_file(),
                    "retry cache must be durable while queued"
                );
                assert!(
                    chunk.len()
                        <= crate::composite::CHUNK_HEADER_SIZE + crate::composite::CHUNK_DATA_LIMIT
                );
            }
            // Outgoing cached chunks cannot consume the local capture budget.
            let capture = crate::composite::budgets::global().reserve_pipeline(240 * 1024 * 1024);
            assert!(
                capture.is_ok(),
                "cached retries starved a fresh local capture"
            );
            drop(capture);
            if let Some(first) = &first_cache {
                assert!(
                    std::sync::Weak::ptr_eq(first, &Arc::downgrade(cached)),
                    "retry replaced the cache"
                );
            } else {
                first_cache = Some(Arc::downgrade(cached));
            }
        }
        drop(pending);
        assert!(
            first_cache.as_ref().unwrap().upgrade().is_some(),
            "shared event still owns cache"
        );
        drop(event);
        assert!(
            first_cache.unwrap().upgrade().is_none(),
            "cache outlived its last event owner"
        );
    }
}
#[tokio::test]
async fn composite_chunks_require_matching_final_ack_and_preserve_native_revision() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    use crate::protocol::composite::{AckResult, CompositeAck};
    let event = composite_event();
    let queued = event.queued();
    let expected = EventEnvelope::decode(&queued.payload().unwrap()).unwrap();
    let pending = PendingFrame::new_for_peer(queued, 91, "fixture");
    let (a, b) = tokio::io::duplex(8192);
    let mut client = CompositeConnection(MemoryConnection { io: a }, true);
    let mut server = MemoryConnection { io: b };
    let task = tokio::spawn(async move {
        let mut assembler = crate::composite::chunks::CompositeAssembler::for_test();
        let mut frames = 0;
        loop {
            let frame = server.read_frame().await.unwrap();
            frames += 1;
            assert_eq!(frame.command, Command::CompositeChunk);
            let admitted = assembler
                .accept_with_revision(&frame.payload, 12, Some(99))
                .unwrap();
            let terminal = admitted.complete.is_some();
            if let Some((e, g, r)) = admitted.complete {
                assert_eq!(e, expected);
                assert_eq!((g, r), (12, Some(99)));
            }
            let ack = CompositeAck {
                message_id: admitted.metadata.message_id,
                digest: admitted.metadata.digest,
                chunk_index: admitted.metadata.index,
                result: if terminal {
                    AckResult::Applied
                } else {
                    AckResult::Chunk
                },
            };
            server
                .write_frame(
                    &Frame::try_new(Command::CompositeAck, 0, frame.sequence, ack.encode())
                        .unwrap(),
                )
                .await
                .unwrap();
            if terminal {
                assert!(frames > 1);
                break;
            }
        }
    });
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default())
        .await
        .unwrap();
    task.await.unwrap();
    // A reconnect with reduced capabilities cannot change an attempted event.
    client.1 = false;
    assert!(matches!(
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default()).await,
        Err(DeliveryError::Rejected(_))
    ));
}
// The global warning fixture lock spans this single-thread test runtime.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn composite_old_peer_gets_one_image_and_a_stable_selected_identity() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    let _warning_guard = crate::sync_warning::test_lock_async().await;
    let event = composite_event();
    let queued = event.queued();
    let original = EventEnvelope::decode(&queued.payload().unwrap()).unwrap();
    let pending = PendingFrame::new_for_peer(queued, 31, "fixture");
    let (a, b) = tokio::io::duplex(8192);
    let mut client = CompositeConnection(MemoryConnection { io: a }, false);
    let mut server = MemoryConnection { io: b };
    let task = tokio::spawn(async move {
        let mut selected = None;
        for _ in 0..2 {
            let frame = server.read_frame().await.unwrap();
            assert_eq!(frame.command, Command::ImagePayload);
            let e = EventEnvelope::decode(&frame.payload).unwrap();
            assert_ne!(e.message_id, original.message_id);
            if let Some(old) = selected {
                assert_eq!(old, e.message_id);
            } else {
                selected = Some(e.message_id);
            }
            crate::protocol::PackedImage::try_from(e.content.as_slice()).unwrap();
            server
                .write_frame(
                    &Frame::try_new(
                        Command::EventAck,
                        0,
                        frame.sequence,
                        e.message_id.ack_payload(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
        }
    });
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default())
        .await
        .unwrap();
    client.1 = true;
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default())
        .await
        .unwrap();
    task.await.unwrap();
}
#[tokio::test]
async fn composite_partial_terminal_ack_never_counts_as_success() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    use crate::protocol::composite::{AckResult, CompositeAck};
    let pending = PendingFrame::new_for_peer(composite_event().queued(), 61, "fixture");
    let (a, b) = tokio::io::duplex(8192);
    let mut client = CompositeConnection(MemoryConnection { io: a }, true);
    let mut server = MemoryConnection { io: b };
    let task = tokio::spawn(async move {
        loop {
            let frame = server.read_frame().await.unwrap();
            let m = crate::composite::chunks::inspect(&frame.payload).unwrap();
            let final_chunk = m.index + 1 == m.count;
            let ack = CompositeAck {
                message_id: m.message_id,
                digest: m.digest,
                chunk_index: m.index,
                result: if final_chunk {
                    AckResult::FailedPartial
                } else {
                    AckResult::Chunk
                },
            };
            server
                .write_frame(
                    &Frame::try_new(Command::CompositeAck, 0, frame.sequence, ack.encode())
                        .unwrap(),
                )
                .await
                .unwrap();
            if final_chunk {
                break;
            }
        }
    });
    assert!(matches!(
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default()).await,
        Err(DeliveryError::CompositeResult(AckResult::FailedPartial))
    ));
    task.await.unwrap();
}

#[tokio::test]
async fn large_legacy_deliverable_rgba_image_uses_byte_budget() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    use crate::composite::{Completeness, Mime, PortableBundle, Representation};
    // The old image frame needs 8 dimension bytes and 28 event bytes too.
    let rgba = vec![0x7f; 2048 * 4095 * 4];
    let bundle = PortableBundle {
        representations: vec![Representation {
            mime: Mime::Png,
            bytes: crate::composite::packed_to_png(2048, 4095, &rgba).unwrap(),
        }],
        resources: vec![],
        bindings: vec![],
        completeness: Completeness::Complete,
    };
    let event = SharedEvent::encode(Command::CompositePayload, bundle.encode().unwrap()).unwrap();
    let pending = PendingFrame::new_for_peer(event.queued(), 63, "fixture");
    let (a, b) = tokio::io::duplex(8192);
    let mut client = CompositeConnection(MemoryConnection { io: a }, false);
    let mut server = MemoryConnection { io: b };
    let task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::ImagePayload);
        let event = EventEnvelope::decode(&frame.payload).unwrap();
        let image = crate::protocol::PackedImage::try_from(event.content.as_slice()).unwrap();
        assert_eq!((image.width, image.height), (2048, 4095));
        assert_eq!(image.rgba, rgba);
        server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    frame.sequence,
                    event.message_id.ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default())
        .await
        .unwrap();
    task.await.unwrap();
}

#[tokio::test]
async fn maximum_legal_rgba_image_legacy_refusal_is_permanent_and_has_no_write() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    use crate::composite::{Completeness, Mime, PortableBundle, Representation};
    let rgba = vec![0x7f; crate::composite::RGBA_LIMIT];
    let mut bundle = PortableBundle {
        representations: vec![Representation {
            mime: Mime::Png,
            bytes: crate::composite::packed_to_png(2048, 4096, &rgba).unwrap(),
        }],
        resources: vec![],
        bindings: vec![],
        completeness: Completeness::Complete,
    };
    let event = SharedEvent::encode(Command::CompositePayload, bundle.encode().unwrap()).unwrap();
    let pending = PendingFrame::new_for_peer(event.queued(), 64, "fixture");
    let (a, mut b) = tokio::io::duplex(8192);
    let mut client = CompositeConnection(MemoryConnection { io: a }, false);
    for _ in 0..2 {
        assert!(matches!(
            deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default()).await,
            Err(DeliveryError::Rejected(_))
        ));
    }
    use tokio::io::AsyncReadExt;
    assert!(tokio::time::timeout(Duration::from_millis(10), b.read_u8())
        .await
        .is_err());
    // A text representation still has an honest single-format downgrade.
    bundle.representations.push(Representation {
        mime: Mime::Text,
        bytes: b"large image text fallback".to_vec(),
    });
    let (command, content) = crate::composite::legacy_content(&bundle).unwrap();
    assert_eq!(command, Command::TextPayload);
    assert_eq!(content, b"large image text fallback");
    // The text ceiling likewise includes its event envelope.
    let text = PortableBundle {
        representations: vec![Representation {
            mime: Mime::Text,
            bytes: vec![b'x'; Mime::Text.limit()],
        }],
        resources: vec![],
        bindings: vec![],
        completeness: Completeness::Complete,
    };
    text.validate().unwrap();
    assert!(matches!(
        crate::composite::legacy_content(&text),
        Err(crate::protocol::ProtocolError::UnsupportedCompositeFallback)
    ));
}

/// R0 seam regressions for the composite-clipboard repair.
/// Plan §4 R0.2; ledger `artifacts/composite-repair/2026-10-04-r0/expected-failures.json`.
#[cfg(feature = "repair-regressions")]
mod repair_regressions {
    use super::*;

    /// R4-04 / G-7 / T18 — a retry must reuse the encoded chunks.
    ///
    /// Every delivery attempt used to re-run `chunks::encode`, re-compressing the
    /// whole payload. A 32 MiB event retried for five minutes meant gigabytes of
    /// wasted CPU. The event's identity — and therefore its encoding — is fixed, so
    /// the compressed bytes are computed once and shared.
    #[tokio::test]
    async fn rr18_a_retry_reuses_the_encoded_chunks() {
        use crate::protocol::composite::{AckResult, CompositeAck};
        let event = composite_event();
        let queued = event.queued();
        let expected = EventEnvelope::decode(&queued.payload().unwrap()).unwrap();
        let message_id = expected.message_id;
        let pending = PendingFrame::new_for_peer(queued, 77, "fixture");

        async fn serve(mut server: MemoryConnection, expected: EventEnvelope) {
            let mut assembler = crate::composite::chunks::CompositeAssembler::for_test();
            loop {
                let frame = server.read_frame().await.unwrap();
                let admitted = assembler
                    .accept_with_revision(&frame.payload, 3, Some(7))
                    .unwrap();
                let terminal = admitted.complete.is_some();
                if let Some((envelope, _, _)) = admitted.complete {
                    assert_eq!(envelope, expected);
                }
                let ack = CompositeAck {
                    message_id: admitted.metadata.message_id,
                    digest: admitted.metadata.digest,
                    chunk_index: admitted.metadata.index,
                    result: if terminal {
                        AckResult::Applied
                    } else {
                        AckResult::Chunk
                    },
                };
                let ack_frame =
                    Frame::try_new(Command::CompositeAck, 0, frame.sequence, ack.encode()).unwrap();
                server.write_frame(&ack_frame).await.unwrap();
                if terminal {
                    break;
                }
            }
        }

        // First delivery.
        let before = crate::composite::chunks::encode_calls_for(message_id);
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut client = CompositeConnection(MemoryConnection { io: a }, true);
        let task = tokio::spawn(serve(MemoryConnection { io: b }, expected.clone()));
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default())
            .await
            .unwrap();
        task.await.unwrap();
        // A different event can be encoded concurrently. It must not change the
        // observer for this retry, while an extra encode of this ID still fails.
        let unrelated = EventEnvelope::new(expected.content.clone());
        crate::composite::chunks::encode(&unrelated).unwrap();
        let after_first = crate::composite::chunks::encode_calls_for(message_id);
        assert_eq!(
            after_first - before,
            1,
            "the first delivery must encode exactly once"
        );

        // Retry the same frame: the identity is fixed, so the chunks are reused.
        let (a, b) = tokio::io::duplex(64 * 1024);
        let mut client = CompositeConnection(MemoryConnection { io: a }, true);
        let task = tokio::spawn(serve(MemoryConnection { io: b }, expected));
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::default())
            .await
            .unwrap();
        task.await.unwrap();
        assert_eq!(
            crate::composite::chunks::encode_calls_for(message_id) - after_first,
            0,
            "a retry must not re-encode the payload"
        );
    }

    /// R4-03 / D-4 — temporary pressure must stay retryable.
    ///
    /// The sender only sees the peer's error text. Before the marker, a full
    /// assembly budget or an exhausted raw budget was classified as a permanent
    /// `Rejected`, which dropped the clipboard content for good.
    #[test]
    fn rr17_temporary_pressure_is_retryable_while_illegal_content_is_not() {
        // The marker has to survive the protocol's Display, because that text is all
        // the sender receives.
        let pressure = crate::protocol::ProtocolError::AdmissionRejected(format!(
            "{}{}",
            crate::protocol::TEMPORARY_PRESSURE_MARKER,
            "composite assembly budget exhausted"
        ));
        assert!(
            peer_error_is_temporary(&pressure.to_string()),
            "the marker must survive the wire representation"
        );
        assert!(
            DeliveryError::transport("peer under temporary pressure".to_string()).is_retryable(),
            "temporary pressure must be retryable"
        );

        // A real budget rejection is marked end to end.
        let ledger = std::sync::Arc::new(crate::composite::budgets::BudgetLedger::default());
        let now = std::time::Instant::now();
        let _held = ledger.admit_assembly(&[1_u8; 32], 1024, now).unwrap();
        let error = ledger.admit_assembly(&[1_u8; 32], 1024, now).unwrap_err();
        assert!(
            peer_error_is_temporary(&error.to_string()),
            "a budget rejection must be classified as temporary pressure, got {error}"
        );

        // Genuinely illegal content stays a permanent rejection.
        assert!(!peer_error_is_temporary(
            "event: invalid composite clipboard payload"
        ));
        assert!(!DeliveryError::rejected("bad".to_string()).is_retryable());
    }

    /// R4-04 / D-5 / T19.
    ///
    /// The verification reproduced this against production code: a permanent
    /// `Rejected` reports `is_retryable() == false`, and
    /// `record_permanent_delivery_warning` left the warning slot empty. Every
    /// PeerError-class composite loss — assembly-budget rejection, capability
    /// downgrade, an un-degradable RTF-only fallback — was therefore log-only,
    /// while `CompositeResult` and `Expired` did raise warnings.
    ///
    /// Desired: a permanent rejection that drops clipboard content is visible to
    /// the user. R4-04 wires `Rejected` in; the "only when the event carried
    /// clipboard content" refinement may change this function's signature, so the
    /// observable requirement is asserted here rather than the shape of the call.
    #[test]
    fn rr06_permanent_rejection_is_user_visible() {
        let _guard = crate::sync_warning::test_lock();
        while crate::sync_warning::take().is_some() {}

        let rejected = DeliveryError::Rejected("composite assembly budget exhausted".into());
        assert!(
            !rejected.is_retryable(),
            "Rejected is permanent by contract, so the durable retry cannot rescue the content"
        );

        // A composite chunk is clipboard content, so losing it must be visible.
        record_permanent_delivery_warning("peer", Command::CompositeChunk, &rejected);

        let warning = crate::sync_warning::peek();
        assert!(
            warning.is_some(),
            "a permanent rejection that drops clipboard content must raise a user-visible \
             warning, not only a log line (D-5); CompositeResult and Expired already do"
        );
    }
}

#[test]
fn fanout_shares_the_original_deadline_and_cache() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock();
    let mut event = composite_event();
    event.created_at -= Duration::from_secs(10);
    let first = event.queued();
    let later = event.queued();
    assert_eq!(first.enqueued_at, later.enqueued_at);
    assert!(Arc::ptr_eq(
        &first.composite_chunks,
        &later.composite_chunks
    ));
    assert!(Arc::ptr_eq(
        &first.composite_fallback,
        &later.composite_fallback
    ));
}

// ------------------------------------------------------------------
// F10-A: typed connection-failure classification through the race and the
// worker. The kind must survive without scanning display text, while the
// legacy string API stays byte-for-byte identical.
// ------------------------------------------------------------------

fn protocol_failure(message: &str) -> ConnectionFailure {
    ConnectionFailure::new(ConnectionFailureKind::ProtocolIncompatible, message)
}

#[tokio::test]
async fn race_classified_keeps_protocol_kind_and_matches_string_text() {
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2"),
    ];
    let typed = race_connections_classified(
        &candidates,
        Duration::from_secs(1),
        |target, _candidate| async move {
            if target.to_string().contains("192.168") {
                Err::<(), _>(protocol_failure(
                    "Incompatible TailSync protocol: peer uses v2",
                ))
            } else {
                Err(ConnectionFailure::new(
                    ConnectionFailureKind::Transport,
                    "connection refused",
                ))
            }
        },
    )
    .await
    .unwrap_err();
    assert_eq!(typed.kind(), ConnectionFailureKind::ProtocolIncompatible);
    assert!(typed.message().contains("lan 192.168.1.2:"));
    assert!(typed.message().contains("connection refused"));

    // The legacy string API routes through the same core and produces the
    // exact same joined text.
    let text = race_connections(
        &candidates,
        Duration::from_secs(1),
        |target, _candidate| async move {
            if target.to_string().contains("192.168") {
                Err::<(), String>("Incompatible TailSync protocol: peer uses v2".to_string())
            } else {
                Err("connection refused".to_string())
            }
        },
    )
    .await
    .unwrap_err();
    assert_eq!(text, typed.message());
}

#[tokio::test]
async fn race_classified_without_protocol_stays_conservative() {
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2"),
    ];
    // A mixed bag of unrelated kinds is not guessed at.
    let mixed = race_connections_classified(
        &candidates,
        Duration::from_secs(1),
        |target, _candidate| async move {
            if target.to_string().contains("192.168") {
                Err::<(), _>(ConnectionFailure::new(
                    ConnectionFailureKind::Transport,
                    "connection refused",
                ))
            } else {
                Err(ConnectionFailure::new(
                    ConnectionFailureKind::TimedOut,
                    "handshake timed out",
                ))
            }
        },
    )
    .await
    .unwrap_err();
    assert_eq!(mixed.kind(), ConnectionFailureKind::Unknown);

    // A unanimous non-protocol kind is preserved.
    let unanimous = race_connections_classified(
        &candidates,
        Duration::from_secs(1),
        |_target, _candidate| async move {
            Err::<(), _>(ConnectionFailure::new(
                ConnectionFailureKind::Transport,
                "connection refused",
            ))
        },
    )
    .await
    .unwrap_err();
    assert_eq!(unanimous.kind(), ConnectionFailureKind::Transport);
}

#[tokio::test]
async fn race_classified_applies_handshake_timeout() {
    let candidates = vec![resolved_candidate(ConnectionInterface::Lan, "192.168.1.2")];
    let err = race_connections_classified(
        &candidates,
        Duration::from_millis(20),
        |_target, _candidate| async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok::<&str, ConnectionFailure>("late")
        },
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), ConnectionFailureKind::TimedOut);
    assert!(err.message().contains("handshake timed out"));
}

#[tokio::test]
async fn race_classified_without_candidates_fails() {
    let err = race_connections_classified::<(), _, _>(
        &[],
        Duration::from_secs(1),
        |_target, _candidate| async move { Ok(()) },
    )
    .await
    .unwrap_err();
    assert_eq!(err.kind(), ConnectionFailureKind::Unknown);
    assert_eq!(err.message(), "no connection candidates to race");
}

#[tokio::test]
async fn race_classified_falls_back_to_a_reachable_route_after_a_protocol_rejection() {
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Tailscale, "100.64.0.2"),
    ];
    let (stream, winner) = race_connections_classified(
        &candidates,
        Duration::from_secs(2),
        |target, _candidate| async move {
            if target.to_string().contains("192.168") {
                Err(protocol_failure(
                    "Incompatible TailSync protocol: peer uses v2",
                ))
            } else {
                Ok("tailnet-stream")
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(stream, "tailnet-stream");
    assert_eq!(winner.candidate.interface, ConnectionInterface::Tailscale);
}

#[tokio::test]
async fn race_classified_releases_unfinished_attempts_on_success() {
    struct DropCounter(
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<tokio::sync::Notify>,
    );
    impl Drop for DropCounter {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.1.notify_one();
        }
    }
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let done = std::sync::Arc::new(tokio::sync::Notify::new());
    let dropped_for_assert = dropped.clone();
    let done_for_assert = done.clone();
    let candidates = vec![
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
        resolved_candidate(ConnectionInterface::Lan, "192.168.1.3"),
    ];
    let (stream, winner) = race_connections_classified(
        &candidates,
        Duration::from_secs(2),
        move |target, _candidate| {
            let entered = entered.clone();
            let dropped = dropped.clone();
            let done = done.clone();
            async move {
                if target.to_string().starts_with("192.168.1.2:") {
                    entered.notified().await;
                    Ok("lan-stream")
                } else {
                    let _guard = DropCounter(dropped, done);
                    entered.notify_one();
                    std::future::pending::<Result<&str, ConnectionFailure>>().await
                }
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(stream, "lan-stream");
    assert_eq!(winner.candidate.interface, ConnectionInterface::Lan);
    timeout(Duration::from_secs(2), done_for_assert.notified())
        .await
        .expect("losing attempt must be cancelled");
    assert_eq!(
        dropped_for_assert.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn aborting_classified_race_releases_all_started_attempts() {
    struct Attempt(
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<tokio::sync::Notify>,
    );
    impl Drop for Attempt {
        fn drop(&mut self) {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == 2 {
                self.1.notify_one();
            }
        }
    }
    let started = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let all_started = std::sync::Arc::new(tokio::sync::Notify::new());
    let dropped = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let all_dropped = std::sync::Arc::new(tokio::sync::Notify::new());
    let starts = started.clone();
    let starts_signal = all_started.clone();
    let drops = dropped.clone();
    let drops_signal = all_dropped.clone();
    let race = tokio::spawn(async move {
        let candidates = vec![
            resolved_candidate(ConnectionInterface::Lan, "192.168.1.2"),
            resolved_candidate(ConnectionInterface::Lan, "192.168.1.3"),
        ];
        race_connections_classified(
            &candidates,
            Duration::from_secs(30),
            move |_target, _candidate| {
                let started = starts.clone();
                let all_started = starts_signal.clone();
                let dropped = drops.clone();
                let all_dropped = drops_signal.clone();
                async move {
                    let _guard = Attempt(dropped, all_dropped);
                    if started.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 == 2 {
                        all_started.notify_one();
                    }
                    std::future::pending::<Result<(), ConnectionFailure>>().await
                }
            },
        )
        .await
    });
    timeout(Duration::from_secs(2), all_started.notified())
        .await
        .expect("both attempts must start before abort");
    race.abort();
    assert!(race.await.unwrap_err().is_cancelled());
    timeout(Duration::from_secs(2), all_dropped.notified())
        .await
        .expect("outer cancellation must release both attempts");
    assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(dropped.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// Adapter that serves scripted *typed* failures and records the protocol
/// diagnostics the worker raises, so a test can prove the worker reacts to the
/// failure kind rather than to the flattened message.
struct RecordingAdapter {
    connects: tokio::sync::Mutex<
        std::collections::VecDeque<
            Result<(MemoryConnection, ResolvedCandidate), ConnectionFailure>,
        >,
    >,
    protocol_errors: std::sync::Mutex<Vec<String>>,
    connect_calls: std::sync::atomic::AtomicUsize,
}

impl ConnectionAdapter for RecordingAdapter {
    type Connection = MemoryConnection;
    type SessionLease = ();

    async fn connect(
        &self,
        hostname: &str,
        candidates: &[ResolvedCandidate],
    ) -> Result<(MemoryConnection, ResolvedCandidate), String> {
        self.connect_classified(hostname, candidates)
            .await
            .map_err(|failure| failure.message().to_string())
    }

    async fn connect_classified(
        &self,
        _hostname: &str,
        _candidates: &[ResolvedCandidate],
    ) -> Result<(MemoryConnection, ResolvedCandidate), ConnectionFailure> {
        self.connect_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.connects
            .lock()
            .await
            .pop_front()
            .unwrap_or_else(|| Err(ConnectionFailure::unknown("no more connections scripted")))
    }

    fn register_session(
        &self,
        _hostname: &str,
        _interface: ConnectionInterface,
        _address: &str,
        _latency_ms: u64,
    ) {
    }

    fn record_protocol_error(&self, _hostname: &str, error: &str) {
        self.protocol_errors.lock().unwrap().push(error.to_string());
    }

    fn clear_protocol_error(&self, _hostname: &str) {}

    async fn refresh_candidates(
        &self,
        _hostname: &str,
        _candidates: &mut Vec<ResolvedCandidate>,
    ) -> bool {
        false
    }
}

#[tokio::test]
async fn worker_records_protocol_diagnostics_by_kind_not_text() {
    let candidate = resolved_candidate(ConnectionInterface::Lan, "192.168.1.2");
    // A transport failure whose *text* contains the legacy protocol marker
    // must not be recorded as a protocol rejection; the following genuine
    // typed protocol mismatch must be.
    let adapter = std::sync::Arc::new(RecordingAdapter {
        connects: tokio::sync::Mutex::new(
            vec![
                Err(ConnectionFailure::new(
                    ConnectionFailureKind::Transport,
                    "Incompatible TailSync protocol: peer uses v9 (transport noise)",
                )),
                Err(protocol_failure(
                    "fixture protocol rejection with rewritten display",
                )),
            ]
            .into(),
        ),
        protocol_errors: std::sync::Mutex::new(Vec::new()),
        connect_calls: std::sync::atomic::AtomicUsize::new(0),
    });

    let (priority_tx, priority_rx) = mpsc::channel(4);
    let (_bulk_tx, bulk_rx) = mpsc::channel(4);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let adapter_for_worker = adapter.clone();
    let worker = tokio::spawn(async move {
        run_connection_worker(
            adapter_for_worker.as_ref(),
            &fast_worker_config(),
            vec![candidate],
            "peer".into(),
            priority_rx,
            bulk_rx,
            shutdown_rx,
        )
        .await
    });

    // Let the worker consume both scripted failures (and a few unknown
    // follow-ups) before shutting it down.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while adapter
        .connect_calls
        .load(std::sync::atomic::Ordering::SeqCst)
        < 3
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker did not reach the scripted connects in time"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    shutdown_tx.send(true).unwrap();
    timeout(Duration::from_secs(2), worker)
        .await
        .expect("worker must exit on shutdown")
        .unwrap();
    drop(priority_tx);

    let recorded = adapter.protocol_errors.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec!["fixture protocol rejection with rewritten display".to_string()],
        "only the typed protocol mismatch may be recorded"
    );
}

struct LazyConnection(MemoryConnection, bool);

impl DeliveryConnection for LazyConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        self.0.write_frame(frame).await
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        self.0.read_frame().await
    }

    fn negotiated_capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            lazy_clipboard_receive_disabled: self.1,
            lazy_clipboard: true,
            ..CapabilitySet::disabled()
        }
    }

    fn authenticated_peer_digest(&self) -> Option<[u8; 32]> {
        Some([42; 32])
    }
}

struct LazyCompositeConnection(MemoryConnection);

impl DeliveryConnection for LazyCompositeConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        self.0.write_frame(frame).await
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        self.0.read_frame().await
    }

    fn negotiated_capabilities(&self) -> CapabilitySet {
        CapabilitySet {
            lazy_clipboard: true,
            composite_clipboard: true,
            ..CapabilitySet::disabled()
        }
    }

    fn authenticated_peer_digest(&self) -> Option<[u8; 32]> {
        Some([42; 32])
    }
}

enum CompositeRetryReply {
    Disconnect,
    Accept,
    RejectOfferAndDropComposite,
}

struct CompositeRetryConnection {
    capabilities: CapabilitySet,
    reply: CompositeRetryReply,
    writes: Vec<Frame>,
}

impl CompositeRetryConnection {
    fn new(lazy_clipboard: bool, composite_clipboard: bool, reply: CompositeRetryReply) -> Self {
        Self {
            capabilities: CapabilitySet {
                lazy_clipboard,
                composite_clipboard,
                ..CapabilitySet::disabled()
            },
            reply,
            writes: Vec::new(),
        }
    }
}

impl DeliveryConnection for CompositeRetryConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        self.writes.push(
            Frame::try_new(
                frame.command,
                frame.flags.bits(),
                frame.sequence,
                frame.payload.clone(),
            )
            .unwrap(),
        );
        Ok(())
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        use crate::protocol::composite::{AckResult, CompositeAck};
        use crate::protocol::lazy::{ClipboardOffer, ClipboardOfferAck, LazyOfferAckStatus};

        if matches!(self.reply, CompositeRetryReply::Disconnect) {
            return Err("disconnected before ACK".into());
        }
        let frame = self.writes.last().unwrap();
        let (command, payload) = match frame.command {
            Command::ClipboardOffer => {
                let offer = ClipboardOffer::decode(&frame.payload).unwrap();
                let status =
                    if matches!(self.reply, CompositeRetryReply::RejectOfferAndDropComposite) {
                        self.capabilities.composite_clipboard = false;
                        LazyOfferAckStatus::Rejected
                    } else {
                        LazyOfferAckStatus::Accepted
                    };
                (
                    Command::ClipboardOfferAck,
                    ClipboardOfferAck {
                        offer_id: offer.offer_id,
                        status,
                    }
                    .encode(),
                )
            }
            Command::CompositeChunk => {
                let chunk = crate::composite::chunks::inspect(&frame.payload).unwrap();
                let ack = CompositeAck {
                    message_id: chunk.message_id,
                    digest: chunk.digest,
                    chunk_index: chunk.index,
                    result: if chunk.index + 1 == chunk.count {
                        AckResult::Applied
                    } else {
                        AckResult::Chunk
                    },
                };
                (Command::CompositeAck, ack.encode())
            }
            Command::TextPayload => {
                let event = EventEnvelope::decode(&frame.payload).unwrap();
                (Command::EventAck, event.message_id.ack_payload())
            }
            other => panic!("unexpected command: {other:?}"),
        };
        Ok(Frame::try_new(command, 0, frame.sequence, payload).unwrap())
    }

    fn negotiated_capabilities(&self) -> CapabilitySet {
        self.capabilities
    }

    fn authenticated_peer_digest(&self) -> Option<[u8; 32]> {
        Some([42; 32])
    }
}

async fn pending_lazy_composite() -> (PendingFrame, MessageId) {
    use crate::composite::{Completeness, Mime, PortableBundle, Representation};
    let bundle = PortableBundle {
        representations: vec![Representation {
            mime: Mime::Text,
            bytes: vec![b'L'; crate::protocol::lazy::LAZY_TEXT_EAGER_THRESHOLD + 1],
        }],
        resources: vec![],
        bindings: vec![],
        completeness: Completeness::Complete,
    };
    let event = SharedEvent::encode_shared_with_lazy_async(
        Command::CompositePayload,
        Arc::from(bundle.encode().unwrap()),
        true,
        Some(crate::sync::lazy::LazyOfferStore::new()),
    )
    .await
    .unwrap();
    let offer_id = event.lazy_offer().unwrap().offer_id;
    (PendingFrame::new(event.queued(), 37), offer_id)
}

fn assert_composite_retry_offer(writes: &[Frame], offer_id: MessageId) {
    let [frame] = writes else {
        panic!("expected one offer")
    };
    assert_eq!(frame.command, Command::ClipboardOffer);
    let offer = crate::protocol::lazy::ClipboardOffer::decode(&frame.payload).unwrap();
    assert_eq!(offer.offer_id, offer_id);
}

#[tokio::test]
async fn composite_lazy_lost_ack_cannot_switch_to_legacy() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    let (pending, offer_id) = pending_lazy_composite().await;
    let mut first = CompositeRetryConnection::new(true, true, CompositeRetryReply::Disconnect);
    let result = deliver_pending_frame(&mut first, &pending, &DeliveryConfig::DEFAULT).await;
    assert!(matches!(result, Err(DeliveryError::Transport(_))));
    assert_composite_retry_offer(&first.writes, offer_id);

    let mut legacy = CompositeRetryConnection::new(true, false, CompositeRetryReply::Accept);
    let result = deliver_pending_frame(&mut legacy, &pending, &DeliveryConfig::DEFAULT).await;
    assert!(legacy.writes.is_empty());
    assert!(matches!(result, Err(DeliveryError::Rejected(_))));
}

#[tokio::test]
async fn composite_lazy_explicit_rejection_allows_legacy_before_any_eager_send() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    let (pending, offer_id) = pending_lazy_composite().await;
    let mut connection =
        CompositeRetryConnection::new(true, true, CompositeRetryReply::RejectOfferAndDropComposite);
    deliver_pending_frame(&mut connection, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    let [offer, legacy] = connection.writes.as_slice() else {
        panic!("expected an offer and legacy fallback")
    };
    assert_composite_retry_offer(std::slice::from_ref(offer), offer_id);
    assert_eq!(legacy.command, Command::TextPayload);
    assert_ne!(
        EventEnvelope::decode(&legacy.payload).unwrap().message_id,
        offer_id
    );
}

#[tokio::test]
async fn composite_lazy_later_rejection_does_not_clear_prior_uncertainty() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    let (pending, offer_id) = pending_lazy_composite().await;
    let mut first = CompositeRetryConnection::new(true, true, CompositeRetryReply::Disconnect);
    let result = deliver_pending_frame(&mut first, &pending, &DeliveryConfig::DEFAULT).await;
    assert!(matches!(result, Err(DeliveryError::Transport(_))));
    assert_composite_retry_offer(&first.writes, offer_id);

    let mut retry =
        CompositeRetryConnection::new(true, true, CompositeRetryReply::RejectOfferAndDropComposite);
    let result = deliver_pending_frame(&mut retry, &pending, &DeliveryConfig::DEFAULT).await;
    assert!(matches!(result, Err(DeliveryError::Rejected(_))));
    assert_composite_retry_offer(&retry.writes, offer_id);
}

#[tokio::test]
async fn composite_lazy_first_legacy_send_pins_new_id_even_if_caps_return() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    let (pending, offer_id) = pending_lazy_composite().await;
    let mut first = CompositeRetryConnection::new(true, false, CompositeRetryReply::Disconnect);
    let result = deliver_pending_frame(&mut first, &pending, &DeliveryConfig::DEFAULT).await;
    assert!(matches!(result, Err(DeliveryError::Transport(_))));
    let [legacy] = first.writes.as_slice() else {
        panic!("expected one legacy send")
    };
    assert_eq!(legacy.command, Command::TextPayload);
    assert_ne!(
        EventEnvelope::decode(&legacy.payload).unwrap().message_id,
        offer_id
    );

    let mut restored = CompositeRetryConnection::new(true, true, CompositeRetryReply::Accept);
    deliver_pending_frame(&mut restored, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    let [retry] = restored.writes.as_slice() else {
        panic!("expected one legacy retry")
    };
    assert_eq!(retry.command, legacy.command);
    assert_eq!(retry.payload, legacy.payload);
}

#[tokio::test]
async fn composite_lazy_and_portable_retries_can_share_the_original_id() {
    let _pipeline = crate::composite::budgets::pipeline_budget_test_lock_async().await;
    let (pending, offer_id) = pending_lazy_composite().await;
    let mut lazy = CompositeRetryConnection::new(true, true, CompositeRetryReply::Disconnect);
    let result = deliver_pending_frame(&mut lazy, &pending, &DeliveryConfig::DEFAULT).await;
    assert!(matches!(result, Err(DeliveryError::Transport(_))));
    assert_composite_retry_offer(&lazy.writes, offer_id);

    let mut portable = CompositeRetryConnection::new(false, true, CompositeRetryReply::Disconnect);
    let result = deliver_pending_frame(&mut portable, &pending, &DeliveryConfig::DEFAULT).await;
    assert!(matches!(result, Err(DeliveryError::Transport(_))));
    let [chunk] = portable.writes.as_slice() else {
        panic!("expected one chunk before disconnect")
    };
    assert_eq!(chunk.command, Command::CompositeChunk);
    let metadata = crate::composite::chunks::inspect(&chunk.payload).unwrap();
    assert_eq!(metadata.message_id, offer_id);

    let mut restored = CompositeRetryConnection::new(true, true, CompositeRetryReply::Accept);
    deliver_pending_frame(&mut restored, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    assert_composite_retry_offer(&restored.writes, offer_id);
}

#[tokio::test]
async fn lazy_offer_delivers_metadata_without_sending_payload_and_falls_back_when_rejected() {
    use crate::protocol::lazy::{ClipboardOffer, ClipboardOfferAck, LazyOfferAckStatus};
    let offer_store = crate::sync::lazy::LazyOfferStore::new();
    let content: Arc<[u8]> = Arc::from(vec![b'L'; 80 * 1024].into_boxed_slice());
    let shared = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    let offer_id = shared
        .lazy_offer()
        .expect("large text creates lazy offer")
        .offer_id;
    assert_eq!(offer_store.active_count(), 1);

    // 1. Peer negotiates lazy_clipboard and accepts offer: only ClipboardOffer travels.
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let mut client = LazyConnection(MemoryConnection { io: client_io }, false);
    let mut server = MemoryConnection { io: server_io };
    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::ClipboardOffer);
        let decoded = ClipboardOffer::decode(&frame.payload).unwrap();
        assert_eq!(decoded.offer_id, offer_id);
        let ack = ClipboardOfferAck {
            offer_id,
            status: LazyOfferAckStatus::Accepted,
        };
        server
            .write_frame(
                &Frame::try_new(Command::ClipboardOfferAck, 0, frame.sequence, ack.encode())
                    .unwrap(),
            )
            .await
            .unwrap();
    });
    let pending = PendingFrame::new(shared.queued(), 7);
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    server_task.await.unwrap();

    // 2. Peer negotiates lazy_clipboard but declines (e.g. disabled in Settings):
    // executor automatically falls back to eager TextPayload on the same stream.
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let mut client = LazyConnection(MemoryConnection { io: client_io }, false);
    let mut server = MemoryConnection { io: server_io };
    let expected_content = content.clone();
    let server_task = tokio::spawn(async move {
        let offer_frame = server.read_frame().await.unwrap();
        assert_eq!(offer_frame.command, Command::ClipboardOffer);
        let reject = ClipboardOfferAck {
            offer_id,
            status: LazyOfferAckStatus::Rejected,
        };
        server
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardOfferAck,
                    0,
                    offer_frame.sequence,
                    reject.encode(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let fallback_frame = server.read_frame().await.unwrap();
        assert_eq!(fallback_frame.command, Command::TextPayload);
        let envelope = EventEnvelope::decode(&fallback_frame.payload).unwrap();
        assert_eq!(envelope.content, expected_content.as_ref());
        server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    fallback_frame.sequence,
                    envelope.message_id.ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });
    let pending = PendingFrame::new(shared.queued(), 9);
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    server_task.await.unwrap();
}

#[tokio::test]
async fn lazy_receiver_opt_out_sends_eager_without_offering_the_payload() {
    let store = crate::sync::lazy::LazyOfferStore::new();
    let content: Arc<[u8]> = Arc::from(vec![b'L'; 80 * 1024]);
    let shared = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        Some(store.clone()),
    )
    .await
    .unwrap();
    let offer_id = shared.lazy_offer().unwrap().offer_id;
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let mut client = LazyConnection(MemoryConnection { io: client_io }, true);
    let mut server = MemoryConnection { io: server_io };
    let receiver = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::TextPayload);
        let envelope = EventEnvelope::decode(&frame.payload).unwrap();
        assert_eq!(envelope.content, content.as_ref());
        server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    frame.sequence,
                    envelope.message_id.ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });
    let pending = PendingFrame::new(shared.queued(), 1);
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    receiver.await.unwrap();
    assert!(store.lookup_for_peer(offer_id, [42; 32]).is_err());
}

#[tokio::test]
async fn lazy_delivery_falls_back_to_eager_when_store_missing_or_offer_evicted() {
    let content: Arc<[u8]> = Arc::from(vec![b'E'; 80 * 1024].into_boxed_slice());

    // 1. Without a backing LazyOfferStore, SharedEvent MUST NOT attach a lazy offer.
    let no_store_event = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        None,
    )
    .await
    .unwrap();
    assert!(
        no_store_event.lazy_offer().is_none(),
        "lazy offer must not be attached without a backing LazyOfferStore"
    );

    // 2. Evicting the offer via the 64-entry store cap before delivery must fall back
    //    to eager TextPayload instead of sending an unfulfillable ClipboardOffer.
    let offer_store = crate::sync::lazy::LazyOfferStore::new();
    let evicted_event = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    assert!(evicted_event.lazy_offer().is_some());

    // Fill the store with 64 newer offers to evict `evicted_event`.
    let filler: Arc<[u8]> = Arc::from(vec![b'F'; 70 * 1024].into_boxed_slice());
    for _ in 0..crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS {
        let _ = SharedEvent::encode_shared_with_lazy_async(
            Command::TextPayload,
            filler.clone(),
            true,
            Some(offer_store.clone()),
        )
        .await
        .unwrap();
    }
    assert!(offer_store
        .lookup(evicted_event.lazy_offer().unwrap().offer_id)
        .is_err());

    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let mut client = LazyConnection(MemoryConnection { io: client_io }, false);
    let mut server = MemoryConnection { io: server_io };
    let expected = content.clone();
    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        assert_eq!(
            frame.command,
            Command::TextPayload,
            "evicted lazy offer must fall back to eager TextPayload, not send an unfulfillable ClipboardOffer"
        );
        let envelope = EventEnvelope::decode(&frame.payload).unwrap();
        assert_eq!(envelope.content, expected.as_ref());
        server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    frame.sequence,
                    envelope.message_id.ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });
    let pending = PendingFrame::new(evicted_event.queued(), 11);
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    server_task.await.unwrap();

    // 3. A nearly-expired offer (< MIN_OFFER_SEND_REMAINING_TTL) must also fall
    //    back to eager delivery instead of sending a nearly-dead promise.
    let near_expiry_event = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    let near_id = near_expiry_event.lazy_offer().unwrap().offer_id;
    offer_store.set_entry_remaining_ttl_for_test(near_id, Duration::from_secs(3));
    assert!(offer_store
        .prepare_wire_offer(near_id, crate::sync::lazy::MIN_OFFER_SEND_REMAINING_TTL)
        .is_none());

    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let mut client = LazyConnection(MemoryConnection { io: client_io }, false);
    let mut server = MemoryConnection { io: server_io };
    let expected = content.clone();
    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        assert_eq!(
            frame.command,
            Command::TextPayload,
            "near-expiry lazy offer must fall back to eager TextPayload"
        );
        let envelope = EventEnvelope::decode(&frame.payload).unwrap();
        assert_eq!(envelope.content, expected.as_ref());
        server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    frame.sequence,
                    envelope.message_id.ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });
    let pending = PendingFrame::new(near_expiry_event.queued(), 13);
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    server_task.await.unwrap();

    // 4. A still-valid offer with partially elapsed TTL transmits ONLY its
    //    remaining TTL on the wire (never re-inflating elapsed source time).
    let partial_event = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    let partial_id = partial_event.lazy_offer().unwrap().offer_id;
    offer_store.set_entry_remaining_ttl_for_test(partial_id, Duration::from_secs(90));
    let wire_offer = offer_store
        .prepare_wire_offer(partial_id, crate::sync::lazy::MIN_OFFER_SEND_REMAINING_TTL)
        .expect("90s remaining should still be offerable");
    assert!(
        wire_offer.ttl_ms <= 90_000 && wire_offer.ttl_ms > 80_000,
        "wire ttl_ms must reflect remaining source TTL, got {}",
        wire_offer.ttl_ms
    );
}

#[tokio::test]
async fn lazy_store_pins_committed_offer_against_64_evictions_and_routes_saturated_events_eager() {
    use crate::protocol::lazy::{ClipboardOffer, ClipboardOfferAck, LazyOfferAckStatus};

    let offer_store = crate::sync::lazy::LazyOfferStore::new();
    let content: Arc<[u8]> = Arc::from(vec![b'P'; 80 * 1024].into_boxed_slice());
    let first_event = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    let first_id = first_event.lazy_offer().unwrap().offer_id;

    // Barrier right after server receives ClipboardOffer and BEFORE server sends
    // ClipboardOfferAck: insert 64+ new events while the first offer is in-flight.
    let (offer_seen_tx, offer_seen_rx) = oneshot::channel();
    let (release_ack_tx, release_ack_rx) = oneshot::channel();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let mut client = LazyConnection(MemoryConnection { io: client_io }, false);
    let mut server = MemoryConnection { io: server_io };
    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::ClipboardOffer);
        let decoded = ClipboardOffer::decode(&frame.payload).unwrap();
        assert_eq!(decoded.offer_id, first_id);
        let _ = offer_seen_tx.send(());
        let _ = release_ack_rx.await;
        let ack = ClipboardOfferAck {
            offer_id: first_id,
            status: LazyOfferAckStatus::Accepted,
        };
        server
            .write_frame(
                &Frame::try_new(Command::ClipboardOfferAck, 0, frame.sequence, ack.encode())
                    .unwrap(),
            )
            .await
            .unwrap();
    });

    let pending = PendingFrame::new(first_event.queued(), 21);
    let deliver_task = tokio::spawn(async move {
        deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
            .await
            .unwrap();
    });

    offer_seen_rx.await.unwrap();

    // Insert 70 new offers while first_event is mid-flight awaiting ACK.
    let filler: Arc<[u8]> = Arc::from(vec![b'N'; 70 * 1024].into_boxed_slice());
    for _ in 0..(crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS + 6) {
        let _ = SharedEvent::encode_shared_with_lazy_async(
            Command::TextPayload,
            filler.clone(),
            true,
            Some(offer_store.clone()),
        )
        .await
        .unwrap();
    }

    let _ = release_ack_tx.send(());
    deliver_task.await.unwrap();
    server_task.await.unwrap();

    // The committed offer MUST still be lookup-able (NOT evicted by the 70 inserts!).
    assert!(
        offer_store.lookup(first_id).is_ok(),
        "committed lazy offer must stay pinned in store until TTL expiry despite 64+ new events"
    );
    assert!(offer_store.active_count() <= crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS);

    // Also verify saturation: pin all remaining 63 slots -> 65th event automatically falls back to eager!
    let mut pinned_ids = vec![first_id];
    while offer_store.active_count() < crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS
        || pinned_ids.len() < crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS
    {
        let ev = SharedEvent::encode_shared_with_lazy_async(
            Command::TextPayload,
            filler.clone(),
            true,
            Some(offer_store.clone()),
        )
        .await
        .unwrap();
        let id = ev.lazy_offer().expect("slot available").offer_id;
        assert!(offer_store
            .prepare_wire_offer(id, crate::sync::lazy::MIN_OFFER_SEND_REMAINING_TTL)
            .is_some());
        pinned_ids.push(id);
    }
    assert_eq!(pinned_ids.len(), crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS);
    assert_eq!(
        offer_store.active_count(),
        crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS
    );

    let saturated_event = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content.clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    assert!(
        saturated_event.lazy_offer().is_none(),
        "when all 64 slots are pinned by committed offers, new events must automatically go eager"
    );
    // Every pinned offer is still intact.
    for id in &pinned_ids {
        assert!(offer_store.lookup(*id).is_ok());
    }

    // Expiring a pinned offer reclaims its slot cleanly.
    offer_store.set_entry_remaining_ttl_for_test(first_id, Duration::ZERO);
    assert!(offer_store.lookup(first_id).is_err());
    assert_eq!(
        offer_store.active_count(),
        crate::sync::lazy::MAX_ACTIVE_LAZY_OFFERS - 1
    );
    let reclaimed = SharedEvent::encode_shared_with_lazy_async(
        Command::TextPayload,
        content,
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    assert!(reclaimed.lazy_offer().is_some());
}

#[tokio::test]
async fn composite_capture_short_plain_text_delivers_eager_while_over_64k_and_rich_deliver_lazy() {
    use crate::composite::budgets::BudgetLedger;
    use crate::composite::capture::prepare_broadcast;
    use crate::composite::from_native;
    use crate::protocol::lazy::{
        ClipboardOffer, ClipboardOfferAck, LazyOfferAckStatus, LAZY_TEXT_EAGER_THRESHOLD,
    };
    use crate::protocol::native_clipboard::{
        FormatState, NativeFormat, NativeSnapshot, SnapshotState,
    };

    let offer_store = crate::sync::lazy::LazyOfferStore::new();
    let ledger = Arc::new(BudgetLedger::default());

    let make_plain = |text: &str| {
        let snap = NativeSnapshot {
            before: 1,
            after: 1,
            items: 1,
            state: SnapshotState::Stable,
            formats: vec![NativeFormat {
                item: 0,
                name: "public.utf8-plain-text".into(),
                state: FormatState::Captured,
                bytes: text.as_bytes().to_vec(),
            }],
        };
        let bundle = from_native(&snap).unwrap();
        let lease = Arc::new(ledger.reserve_pipeline(256 * 1024).unwrap());
        prepare_broadcast(snap, bundle, lease).unwrap()
    };

    // 1. 5-byte plain text captured as CompositePayload -> no lazy offer -> delivers eagerly!
    let short_captured = make_plain("hello");
    let short_event = SharedEvent::encode_shared_with_lazy_async(
        Command::CompositePayload,
        short_captured.payload().clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    assert!(short_event.lazy_offer().is_none());

    // 2. Exact 64 KiB plain text captured as CompositePayload -> no lazy offer!
    let exact_captured = make_plain(&"x".repeat(LAZY_TEXT_EAGER_THRESHOLD));
    let exact_event = SharedEvent::encode_shared_with_lazy_async(
        Command::CompositePayload,
        exact_captured.payload().clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    assert!(exact_event.lazy_offer().is_none());

    // 3. 64 KiB + 1 byte plain text captured as CompositePayload -> delivers as ClipboardOffer!
    let over_captured = make_plain(&"y".repeat(LAZY_TEXT_EAGER_THRESHOLD + 1));
    let over_event = SharedEvent::encode_shared_with_lazy_async(
        Command::CompositePayload,
        over_captured.payload().clone(),
        true,
        Some(offer_store.clone()),
    )
    .await
    .unwrap();
    let over_id = over_event
        .lazy_offer()
        .expect(">64KiB text should be lazy")
        .offer_id;

    // 3a. When BOTH lazy_clipboard AND composite_clipboard are negotiated,
    //     64 KiB + 1 byte composite delivers as ClipboardOffer.
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let mut client = LazyCompositeConnection(MemoryConnection { io: client_io });
    let mut server = MemoryConnection { io: server_io };
    let server_task = tokio::spawn(async move {
        let frame = server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::ClipboardOffer);
        let decoded = ClipboardOffer::decode(&frame.payload).unwrap();
        assert_eq!(decoded.offer_id, over_id);
        let ack = ClipboardOfferAck {
            offer_id: over_id,
            status: LazyOfferAckStatus::Accepted,
        };
        server
            .write_frame(
                &Frame::try_new(Command::ClipboardOfferAck, 0, frame.sequence, ack.encode())
                    .unwrap(),
            )
            .await
            .unwrap();
    });
    let pending = PendingFrame::new(over_event.queued(), 30);
    deliver_pending_frame(&mut client, &pending, &DeliveryConfig::DEFAULT)
        .await
        .unwrap();
    server_task.await.unwrap();

    // 3b. TS-LAZY-04: when lazy_clipboard is negotiated WITHOUT composite_clipboard,
    //     sender MUST NOT send a Composite ClipboardOffer and MUST fall back to legacy TextPayload.
    let (legacy_client_io, legacy_server_io) = tokio::io::duplex(256 * 1024);
    let mut legacy_client = LazyConnection(
        MemoryConnection {
            io: legacy_client_io,
        },
        false,
    );
    let mut legacy_server = MemoryConnection {
        io: legacy_server_io,
    };
    let legacy_server_task = tokio::spawn(async move {
        let frame = legacy_server.read_frame().await.unwrap();
        assert_eq!(frame.command, Command::TextPayload);
        let envelope = crate::protocol::EventEnvelope::decode(&frame.payload).unwrap();
        assert_eq!(envelope.content.len(), LAZY_TEXT_EAGER_THRESHOLD + 1);
        legacy_server
            .write_frame(
                &Frame::try_new(
                    Command::EventAck,
                    0,
                    frame.sequence,
                    envelope.message_id.ack_payload(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
    });
    let legacy_pending = PendingFrame::new(over_event.queued(), 30);
    deliver_pending_frame(
        &mut legacy_client,
        &legacy_pending,
        &DeliveryConfig::DEFAULT,
    )
    .await
    .unwrap();
    legacy_server_task.await.unwrap();

    // 4. Malformed CompositePayload passed to encode_shared_with_lazy_async must NOT swallow
    //    the event with an error; it degrades cleanly to eager (lazy_offer = None).
    let raw_event = SharedEvent::encode_shared_with_lazy_async(
        Command::CompositePayload,
        Arc::from(b"not-a-valid-bundle".to_vec().into_boxed_slice()),
        true,
        Some(offer_store),
    )
    .await
    .expect("lazy offer build failure must degrade to eager rather than swallowing copy");
    assert!(raw_event.lazy_offer().is_none());
}
