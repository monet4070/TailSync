use std::sync::Arc;

use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::{timeout, Duration};
use tracing::Instrument;

use crate::peer::types::{ActiveRoute, ConnectionInterface, ResolvedCandidate};
use crate::secure::{ConnectionFailure, ConnectionFailureKind};

use super::*;

/// Timing for the per-peer connection worker loop. Defaults match the shared
/// platform constants (30 s heartbeat, 10 s heartbeat ACK window, 5 s
/// reconnect delay).
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub heartbeat_interval: Duration,
    pub heartbeat_ack_timeout: Duration,
    pub reconnect_delay: Duration,
    /// Upper bound on a single candidate-refresh. Refresh acquires the shared
    /// settings lock; if that contends or the settings task wedges, the worker
    /// would park before ever reaching `connect` and the link could never
    /// self-heal. Bounding it guarantees the loop always makes forward progress.
    pub refresh_timeout: Duration,
    /// Maximum time a frame may wait across disconnects. This is aligned with
    /// the protocol's five-minute event timestamp window and also bounds file
    /// frames whose caller has already timed out.
    pub pending_frame_ttl: Duration,
    pub delivery: DeliveryConfig,
    /// Notified by the pool whenever a new frame enters either queue. This
    /// lets a disconnected worker interrupt reconnect backoff without
    /// consuming the frame or adding a polling loop.
    pub retry_wakeup: Arc<Notify>,
    /// Most recent discovery routes from the pool. Read only when starting a
    /// new connection so a route update cannot interrupt an active transfer.
    pub candidate_updates: Option<watch::Receiver<Vec<ResolvedCandidate>>>,
    pub upgrade_lan_on_heartbeat: bool,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(30),
            heartbeat_ack_timeout: Duration::from_secs(10),
            reconnect_delay: Duration::from_secs(5),
            refresh_timeout: Duration::from_secs(5),
            pending_frame_ttl: Duration::from_secs(5 * 60),
            delivery: DeliveryConfig::DEFAULT,
            retry_wakeup: Arc::new(Notify::new()),
            candidate_updates: None,
            upgrade_lan_on_heartbeat: false,
        }
    }
}

/// Platform capabilities the per-peer connection worker needs. The adapter
/// owns candidate resolution, the connection + handshake executor, session
/// registration, protocol-compatibility diagnostics, and remembered-Iroh
/// refresh; the worker owns the lifecycle loop itself (reconnect, heartbeat,
/// keep-frame-across-reconnect, priority queue selection) so both platforms
/// run a single implementation.
#[allow(async_fn_in_trait)] // Concrete adapters; Send bounds are checked at the worker boundary.
pub trait ConnectionAdapter: Send + Sync {
    type Connection: DeliveryConnection;
    type SessionLease: Send;

    /// Connect and authenticate one route. Failures are retried by the
    /// worker after `reconnect_delay`.
    async fn connect(
        &self,
        hostname: &str,
        candidates: &[ResolvedCandidate],
    ) -> Result<(Self::Connection, ResolvedCandidate), String>;

    /// Typed connect used by the worker so protocol diagnostics are driven by
    /// the failure *kind* instead of the flattened text. The default bridges
    /// the legacy string `connect` conservatively as
    /// [`ConnectionFailureKind::Unknown`] without scanning the message; real
    /// adapters override it to preserve the structural classification.
    async fn connect_classified(
        &self,
        hostname: &str,
        candidates: &[ResolvedCandidate],
    ) -> Result<(Self::Connection, ResolvedCandidate), ConnectionFailure> {
        self.connect(hostname, candidates)
            .await
            .map_err(ConnectionFailure::unknown)
    }

    /// Record an authenticated session for the route (forces `connected`).
    fn register_session(
        &self,
        hostname: &str,
        interface: ConnectionInterface,
        address: &str,
        latency_ms: u64,
    ) -> Self::SessionLease;

    fn record_protocol_error(&self, hostname: &str, error: &str);
    fn clear_protocol_error(&self, hostname: &str);

    /// Incorporate routes learned by an authenticated connection.
    async fn refresh_candidates(
        &self,
        hostname: &str,
        candidates: &mut Vec<ResolvedCandidate>,
    ) -> bool;

    async fn heartbeat_payload(
        &self,
        _stream: &mut Self::Connection,
        _interface: ConnectionInterface,
    ) -> Vec<u8> {
        Vec::new()
    }

    async fn record_heartbeat_payload(
        &self,
        _stream: &mut Self::Connection,
        _interface: ConnectionInterface,
        _payload: &[u8],
    ) {
    }

    async fn lan_upgrade_candidates(&self, _hostname: &str) -> Vec<ResolvedCandidate> {
        Vec::new()
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

/// Back off before reconnecting after a delivery failure that followed a
/// successful handshake. The connect path already delays; this path must too,
/// or a peer that accepts connections but rejects delivery turns the worker
/// into a hot reconnect loop that burns CPU and starves the settings lock.
/// Returns `false` when shutdown interrupted the wait.
async fn backoff_after_delivery_failure(
    config: &WorkerConfig,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown) => false,
        _ = config.retry_wakeup.notified() => true,
        _ = tokio::time::sleep(config.reconnect_delay) => true,
    }
}

pub(super) async fn receive_scheduled_frame(
    priority_rx: &mut mpsc::Receiver<QueuedFrame>,
    bulk_rx: &mut mpsc::Receiver<QueuedFrame>,
    priority_streak: &mut usize,
) -> Option<QueuedFrame> {
    loop {
        let priority_open = !priority_rx.is_closed() || !priority_rx.is_empty();
        let bulk_open = !bulk_rx.is_closed() || !bulk_rx.is_empty();
        if !priority_open && !bulk_open {
            return None;
        }

        if *priority_streak >= PRIORITY_BURST_LIMIT && bulk_open {
            match bulk_rx.try_recv() {
                Ok(frame) => {
                    *priority_streak = 0;
                    return Some(frame);
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) if !priority_open => return None,
                Err(TryRecvError::Disconnected) => {}
            }
        }

        tokio::select! {
            biased;
            frame = priority_rx.recv(), if priority_open => {
                if let Some(frame) = frame {
                    *priority_streak = priority_streak.saturating_add(1);
                    return Some(frame);
                }
            }
            frame = bulk_rx.recv(), if bulk_open => {
                if let Some(frame) = frame {
                    *priority_streak = 0;
                    return Some(frame);
                }
            }
        }
    }
}

pub(super) fn should_reselect_route_after_receipt(
    command: Command,
    receipt: &DeliveryReceipt,
    route: &ResolvedCandidate,
    candidates: &[ResolvedCandidate],
) -> bool {
    command == Command::FileChunk
        && receipt.resume_required
        && candidates
            .iter()
            .any(|candidate| candidate.candidate.priority < route.candidate.priority)
}

/// Pull one frame while the worker is offline, dropping stale frames and
/// retaining the first live frame for the next connection attempt. This is a
/// non-blocking maintenance pass: fresh frames remain ordered within each
/// queue, while a full queue can no longer be occupied forever by an old
/// frame that has no chance of being accepted by the peer.
fn maintain_offline_queue(
    priority_rx: &mut mpsc::Receiver<QueuedFrame>,
    bulk_rx: &mut mpsc::Receiver<QueuedFrame>,
    pending: &mut Option<PendingFrame>,
    next_sequence: &mut u32,
    hostname: &str,
    ttl: Duration,
) {
    if let Some(frame) = pending.take() {
        if !frame.is_expired(ttl) {
            *pending = Some(frame);
            return;
        }
        // A failed connect never reaches the connected delivery path. Expire
        // its pending frame here as well, releasing its payload and admission
        // before draining stale work from the queues.
        complete_expired_frame(frame, hostname);
    }
    loop {
        let queued = match priority_rx.try_recv() {
            Ok(frame) => Some(frame),
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => {
                match bulk_rx.try_recv() {
                    Ok(frame) => Some(frame),
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => None,
                }
            }
        };
        let Some(queued) = queued else { return };
        let span = queued.sequence_span();
        let frame = PendingFrame::new_for_peer(queued, *next_sequence, hostname);
        *next_sequence = next_sequence.wrapping_add(span).max(1);
        if frame.is_expired(ttl) {
            complete_expired_frame(frame, hostname);
        } else {
            *pending = Some(frame);
            return;
        }
    }
}

/// Background worker for one pooled connection: connects and handshakes,
/// serves queued frames with heartbeat keepalive, reconnects transparently
/// on transient failures, and keeps the in-flight frame across reconnects so
/// clipboard content is never lost silently. Exits when all senders drop or
/// shutdown is signalled.
pub async fn run_connection_worker<A: ConnectionAdapter>(
    adapter: &A,
    config: &WorkerConfig,
    initial_candidates: Vec<ResolvedCandidate>,
    hostname: String,
    mut priority_rx: mpsc::Receiver<QueuedFrame>,
    mut bulk_rx: mpsc::Receiver<QueuedFrame>,
    mut shutdown: watch::Receiver<bool>,
) {
    let Some(preferred_target) = initial_candidates
        .first()
        .map(|candidate| candidate.target.clone())
    else {
        log::warn!("Connection task for {hostname} started without a route");
        return;
    };
    let mut pending: Option<PendingFrame> = None;
    let mut next_sequence = 1u32;
    let mut priority_streak = 0usize;
    let mut connection_attempt = 0usize;
    'connection: loop {
        connection_attempt = connection_attempt.saturating_add(1);
        let mut candidates = config
            .candidate_updates
            .as_ref()
            .map(|updates| updates.borrow().clone())
            .filter(|latest| !latest.is_empty())
            .unwrap_or_else(|| initial_candidates.clone());
        maintain_offline_queue(
            &mut priority_rx,
            &mut bulk_rx,
            &mut pending,
            &mut next_sequence,
            &hostname,
            config.pending_frame_ttl,
        );
        if timeout(
            config.refresh_timeout,
            adapter.refresh_candidates(&hostname, &mut candidates),
        )
        .await
        .is_err()
        {
            log::warn!(
                "Candidate refresh for {hostname} exceeded {:?}; proceeding with known routes",
                config.refresh_timeout
            );
        }
        let (mut connection_id, connection_result) = {
            let connection_id = crate::observability::connection_id();
            let span = tracing::info_span!(
                "connection.attempt",
                connection_id = %connection_id,
                peer = %hostname,
                attempt = connection_attempt,
            );
            let connection = adapter
                .connect_classified(&hostname, &candidates)
                .instrument(span);
            tokio::pin!(connection);
            let result = tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => {
                    return;
                },
                result = &mut connection => result,
            };
            (connection_id, result)
        };
        let (mut stream, mut route) = match connection_result {
            Ok(result) => {
                adapter.clear_protocol_error(&hostname);
                result
            }
            Err(error) => {
                if error.kind() == ConnectionFailureKind::ProtocolIncompatible {
                    adapter.record_protocol_error(&hostname, error.message());
                }
                log::warn!(
                    "Pool connect to {} ({}) failed connection_id={}: {} — retrying in {:?}",
                    preferred_target,
                    hostname,
                    connection_id,
                    error,
                    config.reconnect_delay
                );
                tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown) => {
                        return;
                    },
                    _ = config.retry_wakeup.notified() => {
                        log::debug!(
                            "New queued work woke reconnect for {} before {:?} elapsed",
                            hostname,
                            config.reconnect_delay
                        );
                    },
                    _ = tokio::time::sleep(config.reconnect_delay) => {}
                }
                continue;
            }
        };
        tracing::info!(
            connection_id = %connection_id,
            peer = %hostname,
            interface = %route.candidate.interface.as_str(),
            session_id = ?stream.session_id(),
            "delivery session ready"
        );
        let attempted = candidates.clone();
        let learned_route = timeout(
            config.refresh_timeout,
            adapter.refresh_candidates(&hostname, &mut candidates),
        )
        .await
        .unwrap_or(false);
        let learned_preferred = |interface| {
            learned_route
                && candidates.iter().any(|candidate| {
                    candidate.candidate.interface == interface
                        && candidate.candidate.priority < route.candidate.priority
                        && !attempted
                            .iter()
                            .any(|previous| previous.target == candidate.target)
                })
        };
        let newly_learned_lan =
            config.upgrade_lan_on_heartbeat && learned_preferred(ConnectionInterface::Lan);
        if !newly_learned_lan && learned_preferred(ConnectionInterface::Iroh) {
            log::debug!("Learned a preferred Iroh route for {hostname}; reselecting path");
            continue;
        }
        let mut target = route.target.clone();
        let active = ActiveRoute {
            interface: route.candidate.interface,
            address: route.candidate.address.clone(),
            latency: route.candidate.latency.unwrap_or_default(),
        };
        log::debug!(
            "Pool connected to {} via {} in {} ms",
            target,
            active.interface.as_str(),
            active.latency
        );
        let mut session_lease = adapter.register_session(
            &hostname,
            active.interface,
            &route.candidate.address,
            active.latency,
        );

        let mut heartbeat_due = newly_learned_lan;
        let mut last_heartbeat = tokio::time::Instant::now();

        // A write can fail after the frame has been removed from the queue.
        // Keep that frame across reconnects so transient breaks do not lose
        // clipboard content silently.
        if let Some(frame) = pending.take() {
            if frame.is_expired(config.pending_frame_ttl) {
                complete_expired_frame(frame, &hostname);
                continue;
            }
            let session_id = stream.session_id().map(str::to_owned);
            let delivery = tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => {
                    return;
                },
                result = deliver_pending_frame(&mut stream, &frame, &config.delivery).instrument(
                    tracing::info_span!(
                        "delivery.frame",
                        connection_id = %connection_id,
                        session_id = ?session_id,
                        peer = %hostname,
                        sequence = frame.sequence,
                    ),
                ) => result,
            };
            match delivery {
                Ok(receipt) => {
                    tracing::info!(
                        connection_id = %connection_id,
                        session_id = ?stream.session_id(),
                        peer = %hostname,
                        sequence = frame.sequence,
                        command = ?frame.queued.command(),
                        "delivery completed"
                    );
                    let reselect_route = should_reselect_route_after_receipt(
                        frame.queued.command(),
                        &receipt,
                        &route,
                        &candidates,
                    );
                    let reconnect_for_window_resume =
                        frame.queued.file_window.is_some() && receipt.resume_required;
                    frame.complete(Ok(receipt));
                    if reselect_route || reconnect_for_window_resume {
                        log::debug!(
                            "Receiver requested file batch replay over fallback route {target}; reselecting preferred path"
                        );
                        continue 'connection;
                    }
                }
                Err(error) if !error.is_retryable() => {
                    record_permanent_delivery_warning(&hostname, frame.queued.command(), &error);
                    log::warn!("Dropping event rejected by remote peer: {error}");
                    log::debug!("Rejected event route: {target}");
                    let window_failed = frame.queued.file_window.is_some();
                    frame.complete(Err(error));
                    if window_failed {
                        continue 'connection;
                    }
                }
                Err(error) => {
                    log::debug!(
                        "Pool delivery to {} failed: {error} — reselecting path",
                        target
                    );
                    pending = Some(frame);
                    if !backoff_after_delivery_failure(config, &mut shutdown).await {
                        return;
                    }
                    continue;
                }
            }
        }

        // Inner loop: read from channel, write to wire
        loop {
            if heartbeat_due || last_heartbeat.elapsed() >= config.heartbeat_interval {
                heartbeat_due = false;
                let sequence = next_sequence;
                next_sequence = next_sequence.wrapping_add(1).max(1);
                let interface = route.candidate.interface;
                let heartbeat_ok = tokio::select! {
                    biased;
                    _ = wait_for_shutdown(&mut shutdown) => {
                        return;
                    },
                    result = async {
                        let payload = timeout(config.refresh_timeout, adapter.heartbeat_payload(&mut stream, interface))
                            .await.unwrap_or_default();
                        let Ok(hb) = Frame::try_new(Command::Heartbeat, 0, sequence, payload) else {
                            return false;
                        };
                        if stream.write_frame(&hb).await.is_err() {
                            return false;
                        }
                        let Ok(Ok(ack)) = timeout(config.heartbeat_ack_timeout, stream.read_frame()).await else {
                            return false;
                        };
                        if ack.command != Command::HeartbeatAck || ack.sequence != sequence {
                            return false;
                        }
                        if !ack.payload.is_empty() {
                            let _ = timeout(config.refresh_timeout, adapter.record_heartbeat_payload(&mut stream, interface, &ack.payload)).await;
                        }
                        true
                    } => result,
                };
                if !heartbeat_ok {
                    log::debug!("Pool heartbeat to {} failed — reconnecting", target);
                    break;
                }
                let upgrade_eligible =
                    config.upgrade_lan_on_heartbeat && interface != ConnectionInterface::Lan;
                let mut work_arrived = std::pin::pin!(config.retry_wakeup.notified());
                if upgrade_eligible && work_arrived.as_mut().enable() {
                    work_arrived.set(config.retry_wakeup.notified());
                    work_arrived.as_mut().enable();
                }
                if upgrade_eligible && priority_rx.is_empty() && bulk_rx.is_empty() {
                    let upgrade_id = crate::observability::connection_id();
                    let upgrade = tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown) => return,
                        _ = &mut work_arrived => None,
                        result = timeout(config.refresh_timeout, async {
                            let lan_candidates = adapter.lan_upgrade_candidates(&hostname).await;
                            if lan_candidates.is_empty() {
                                return None;
                            }
                            adapter.connect_classified(&hostname, &lan_candidates).await.ok()
                        }.instrument(tracing::info_span!(
                            "connection.lan_upgrade", connection_id = %upgrade_id, peer = %hostname,
                        ))) => result.ok().flatten(),
                    };
                    if let Some((upgraded_stream, upgraded_route)) = upgrade {
                        connection_id = upgrade_id;
                        stream = upgraded_stream;
                        route = upgraded_route;
                        target = route.target.clone();
                        session_lease = adapter.register_session(
                            &hostname,
                            route.candidate.interface,
                            &route.candidate.address,
                            route.candidate.latency.unwrap_or_default(),
                        );
                    }
                }
                last_heartbeat = tokio::time::Instant::now();
            }

            // Wait for next frame or heartbeat deadline
            let deadline = config
                .heartbeat_interval
                .saturating_sub(last_heartbeat.elapsed());
            let next_frame =
                receive_scheduled_frame(&mut priority_rx, &mut bulk_rx, &mut priority_streak);
            let next = tokio::select! {
                biased;
                    _ = wait_for_shutdown(&mut shutdown) => {
                        return;
                    },
                result = tokio::time::timeout(deadline, next_frame) => result,
            };
            match next {
                Ok(Some(queued)) => {
                    let span = queued.sequence_span();
                    let frame = PendingFrame::new_for_peer(queued, next_sequence, &hostname);
                    next_sequence = next_sequence.wrapping_add(span).max(1);
                    if frame.is_expired(config.pending_frame_ttl) {
                        complete_expired_frame(frame, &hostname);
                        continue;
                    }
                    let session_id = stream.session_id().map(str::to_owned);
                    let delivery = tokio::select! {
                        biased;
                        _ = wait_for_shutdown(&mut shutdown) => {
                            return;
                        },
                        result = deliver_pending_frame(&mut stream, &frame, &config.delivery).instrument(
                            tracing::info_span!(
                                "delivery.frame",
                                connection_id = %connection_id,
                                session_id = ?session_id,
                                peer = %hostname,
                                sequence = frame.sequence,
                            ),
                        ) => result,
                    };
                    match delivery {
                        Ok(receipt) => {
                            tracing::info!(
                                connection_id = %connection_id,
                                session_id = ?stream.session_id(),
                                peer = %hostname,
                                sequence = frame.sequence,
                                command = ?frame.queued.command(),
                                "delivery completed"
                            );
                            let reselect_route = should_reselect_route_after_receipt(
                                frame.queued.command(),
                                &receipt,
                                &route,
                                &candidates,
                            );
                            let reconnect_for_window_resume =
                                frame.queued.file_window.is_some() && receipt.resume_required;
                            frame.complete(Ok(receipt));
                            if reselect_route || reconnect_for_window_resume {
                                log::debug!(
                                    "Receiver requested file batch replay over fallback route {target}; reselecting preferred path"
                                );
                                continue 'connection;
                            }
                        }
                        Err(error) if !error.is_retryable() => {
                            record_permanent_delivery_warning(
                                &hostname,
                                frame.queued.command(),
                                &error,
                            );
                            log::warn!("Dropping event rejected by remote peer: {error}");
                            log::debug!("Rejected event route: {target}");
                            let window_failed = frame.queued.file_window.is_some();
                            frame.complete(Err(error));
                            if window_failed {
                                continue 'connection;
                            }
                        }
                        Err(error) => {
                            pending = Some(frame);
                            log::debug!(
                                "Pool delivery to {} failed: {error} — reselecting path",
                                target
                            );
                            if !backoff_after_delivery_failure(config, &mut shutdown).await {
                                return;
                            }
                            break;
                        }
                    }
                }
                Ok(None) => {
                    // All senders dropped — the pool closed this peer's worker
                    // (unpair, or a forced reconnect). Exit for good.
                    log::debug!("Pool channel for {} closed — worker exiting", target);
                    return;
                }
                Err(_) => {
                    // Timeout — loop back to send heartbeat
                }
            }
        }
        drop(session_lease);
        // Outer loop: reconnect and try again
    }
}

#[cfg(test)]
mod offline_queue_tests {
    use super::*;

    fn expired_frame(command: Command, content: &[u8], ttl: Duration) -> QueuedFrame {
        let mut frame = QueuedFrame::new(command, content.to_vec()).unwrap();
        frame.enqueued_at = Instant::now() - ttl - Duration::from_secs(1);
        frame
    }

    #[test]
    fn expired_offline_pending_reclaims_disk_and_advances_queued_work() {
        let _pipeline = crate::composite::budgets::pipeline_budget_test_lock();
        let ledger = crate::composite::budgets::global();
        let ttl = Duration::from_secs(300);
        let mut queued = expired_frame(
            Command::CompositePayload,
            &vec![b'x'; 17 * 1024 * 1024],
            ttl,
        );
        let Payload::Disk(body) = &queued.payload else {
            panic!("outbox body was not spooled")
        };
        let path = body.path().to_path_buf();
        assert!(path.exists());
        let (completion_tx, mut completion_rx) = oneshot::channel();
        queued.completion = Some(completion_tx);
        let mut pending = Some(PendingFrame::new_for_peer(queued, 1, "peer"));
        assert!(
            ledger.reserve_pipeline(240 * 1024 * 1024).is_ok(),
            "offline payload must not reserve local capture memory"
        );

        let (priority_tx, mut priority_rx) = mpsc::channel(4);
        let (bulk_tx, mut bulk_rx) = mpsc::channel(4);
        priority_tx
            .try_send(expired_frame(Command::TextPayload, b"stale priority", ttl))
            .unwrap();
        bulk_tx
            .try_send(expired_frame(Command::TextPayload, b"stale bulk", ttl))
            .unwrap();
        bulk_tx
            .try_send(QueuedFrame::new(Command::TextPayload, b"fresh".to_vec()).unwrap())
            .unwrap();
        let mut sequence = 65;

        maintain_offline_queue(
            &mut priority_rx,
            &mut bulk_rx,
            &mut pending,
            &mut sequence,
            "peer",
            ttl,
        );

        assert!(
            matches!(completion_rx.try_recv(), Ok(Err(DeliveryError::Timeout(_)))),
            "expiry must complete without a successful reconnection"
        );
        assert!(!path.exists(), "expired encrypted body must be removed");
        assert_eq!(ledger.snapshot().pipeline_reserved, 0);
        assert!(ledger.reserve_pipeline(240 * 1024 * 1024).is_ok());
        let next = pending.unwrap();
        assert_eq!(
            EventEnvelope::decode(&next.queued.payload().unwrap())
                .unwrap()
                .content,
            b"fresh"
        );
        assert!(priority_rx.try_recv().is_err());
        assert!(bulk_rx.try_recv().is_err());
    }

    #[test]
    fn live_offline_pending_keeps_its_place_and_completion() {
        let ttl = Duration::from_secs(300);
        let (completion_tx, mut completion_rx) = oneshot::channel();
        let mut queued = QueuedFrame::new(Command::TextPayload, b"first".to_vec()).unwrap();
        queued.completion = Some(completion_tx);
        let mut pending = Some(PendingFrame::new_for_peer(queued, 7, "peer"));
        let (priority_tx, mut priority_rx) = mpsc::channel(4);
        let (_bulk_tx, mut bulk_rx) = mpsc::channel(4);
        priority_tx
            .try_send(QueuedFrame::new(Command::TextPayload, b"second".to_vec()).unwrap())
            .unwrap();
        let mut sequence = 8;

        maintain_offline_queue(
            &mut priority_rx,
            &mut bulk_rx,
            &mut pending,
            &mut sequence,
            "peer",
            ttl,
        );

        let first = pending.unwrap();
        assert_eq!(first.sequence, 7);
        assert_eq!(
            EventEnvelope::decode(&first.queued.payload().unwrap())
                .unwrap()
                .content,
            b"first"
        );
        assert_eq!(sequence, 8);
        assert_eq!(priority_rx.len(), 1);
        assert!(matches!(
            completion_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
    }
}
