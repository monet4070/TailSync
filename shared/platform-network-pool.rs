use super::*;
use tailsync_core::peer::directory::resolve_candidates;

pub(super) use tailsync_core::peer::delivery::QueuedFrame;
pub use tailsync_core::peer::delivery::SharedEvent;
use tailsync_core::peer::pool::ConnectionPoolState;
pub(super) use tailsync_core::peer::pool::PoolSender;
pub use tailsync_core::peer::types::DeliveryReceipt;

pub struct ConnectionPool {
    core: ConnectionPoolState,
    identity: Arc<DeviceIdentity>,
    settings: Arc<Mutex<crypto::Settings>>,
    #[cfg(test)]
    capture_queue_attempts: usize,
}

pub(super) use tailsync_core::peer::types::{ResolvedCandidate, ResolvedTarget};

impl ConnectionPool {
    pub fn new(identity: Arc<DeviceIdentity>, settings: Arc<Mutex<crypto::Settings>>) -> Self {
        ConnectionPool {
            core: ConnectionPoolState::new(),
            identity,
            settings,
            #[cfg(test)]
            capture_queue_attempts: 0,
        }
    }

    #[cfg(test)]
    pub(super) fn sender_for(
        &mut self,
        addr: SocketAddr,
        hostname: String,
    ) -> Result<PoolSender, String> {
        let interface = infer_interface(&addr.ip().to_string()).unwrap_or(ConnectionInterface::Lan);
        self.sender_for_command(
            hostname,
            vec![ResolvedCandidate {
                candidate: PeerCandidate::new(interface, addr.ip().to_string()),
                target: ResolvedTarget::Tcp(addr),
            }],
            Command::TextPayload,
        )
    }

    fn sender_for_peer(
        &mut self,
        peer: &tailscale::PeerInfo,
        command: Command,
    ) -> Result<PoolSender, String> {
        self.sender_for_command(
            peer.hostname.clone(),
            resolve_candidates(peer, TCP_PORT)?,
            command,
        )
    }

    fn sender_for_command(
        &mut self,
        hostname: String,
        candidates: Vec<ResolvedCandidate>,
        command: Command,
    ) -> Result<PoolSender, String> {
        let identity = self.identity.clone();
        let settings = self.settings.clone();
        self.core.sender_for_command(
            hostname,
            candidates,
            command,
            move |candidates,
                  hostname,
                  priority_rx,
                  bulk_rx,
                  shutdown_rx,
                  retry_wakeup,
                  candidate_rx| {
                tokio::spawn(connection_task(
                    candidates,
                    hostname,
                    priority_rx,
                    bulk_rx,
                    identity,
                    settings,
                    shutdown_rx,
                    retry_wakeup,
                    candidate_rx,
                    !ConnectionPoolState::uses_file_lane(command),
                ));
            },
        )
    }

    /// Push a frame to a TCP peer. Creates a persistent background connection
    /// on first use.
    pub async fn send(
        &mut self,
        addr: SocketAddr,
        hostname: String,
        cmd: Command,
        payload: Vec<u8>,
    ) -> Result<(), String> {
        let trusted_key = self
            .settings
            .lock()
            .await
            .trusted_peer_keys
            .get(&hostname)
            .cloned()
            .ok_or_else(|| format!("Peer {hostname} is not paired"))?;
        secure::decode_trusted_key(&trusted_key)
            .map_err(|error| format!("Peer {hostname} has an invalid pinned key: {error}"))?;
        if payload.len() > cmd.payload_limit() {
            return Err(format!(
                "{:?} payload exceeds the {} byte limit",
                cmd,
                cmd.payload_limit()
            ));
        }
        let interface = infer_interface(&addr.ip().to_string()).unwrap_or(ConnectionInterface::Lan);
        let tx = self.sender_for_command(
            hostname.clone(),
            vec![ResolvedCandidate {
                candidate: PeerCandidate::new(interface, addr.ip().to_string()),
                target: ResolvedTarget::Tcp(addr),
            }],
            cmd,
        )?;

        enqueue_pool_frame(tx, ResolvedTarget::Tcp(addr), &hostname, cmd, payload).await
    }

    /// Remove a peer from the pool (e.g. when user disables it).
    pub fn disconnect_hostname(&mut self, hostname: &str) {
        self.core.disconnect_hostname(hostname);
    }

    pub fn disconnect_file_transfer(&mut self, hostname: &str) {
        self.core.disconnect_file_transfer(hostname);
    }

    pub fn disconnect_all(&mut self) {
        self.core.disconnect_all();
    }

    #[cfg(test)]
    pub(super) fn sender_count(&self) -> usize {
        self.core.sender_count()
    }

    /// Records entry into the real capture enqueue, after peer resolution.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn capture_queue_attempts_for_test(&self) -> usize {
        self.capture_queue_attempts
    }

    #[cfg(test)]
    pub(crate) fn insert_file_sender(
        &mut self,
        target: ResolvedTarget,
        hostname: String,
        sender: PoolSender,
    ) {
        self.core
            .insert_sender_for_command(target, hostname, Command::FileMeta, sender);
    }
    #[cfg(test)]
    pub(super) fn insert_sender(
        &mut self,
        target: ResolvedTarget,
        hostname: String,
        sender: PoolSender,
    ) {
        self.core.insert_sender(target, hostname, sender);
    }
    /// Install a real `PoolSender` for the clipboard capture lane (the
    /// event lane `Command::CompositePayload` uses), so a broadcast test can
    /// exercise the production gate against a bounded queue instead of a
    /// real socket. Sibling modules cannot reach the `pub(super)`
    /// `insert_sender`, and `insert_file_sender` would land in the file lane.
    // Only the macOS capture-seam tests call this; the Windows crate shares
    // the file but has no caller, so keep its dead-code lint quiet.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn insert_capture_sender(
        &mut self,
        target: ResolvedTarget,
        hostname: String,
        sender: PoolSender,
    ) {
        self.core
            .insert_sender_for_command(target, hostname, Command::CompositePayload, sender);
    }
}

pub async fn acquire_peer_file_batch(
    pool: &Arc<Mutex<ConnectionPool>>,
    hostname: &str,
) -> tokio::sync::OwnedMutexGuard<()> {
    // `ConnectionPoolState` is embedded in the platform wrapper so the
    // wrapper only needs to borrow it for the short serializer lookup.
    let serializer = {
        let mut pool = pool.lock().await;
        pool.core.batch_serializer(hostname)
    };
    serializer.lock_owned().await
}

pub async fn queue_peer_frame(
    pool: &Arc<Mutex<ConnectionPool>>,
    peer: &tailscale::PeerInfo,
    cmd: Command,
    payload: Vec<u8>,
) -> Result<(), String> {
    if payload.len() > cmd.payload_limit() {
        return Err(format!(
            "{:?} payload exceeds the {} byte limit",
            cmd,
            cmd.payload_limit()
        ));
    }
    let settings = { pool.lock().await.settings.clone() };
    let trusted_key = settings
        .lock()
        .await
        .trusted_peer_keys
        .get(&peer.hostname)
        .cloned()
        .ok_or_else(|| format!("Peer {} is not paired", peer.hostname))?;
    secure::decode_trusted_key(&trusted_key)
        .map_err(|error| format!("Peer {} has an invalid pinned key: {error}", peer.hostname))?;

    let tx = { pool.lock().await.sender_for_peer(peer, cmd)? };
    let preferred = resolve_candidates(peer, TCP_PORT)?
        .first()
        .map(|candidate| candidate.target.clone())
        .ok_or_else(|| format!("Peer {} has no connection candidates", peer.hostname))?;
    enqueue_pool_frame(tx, preferred, &peer.hostname, cmd, payload).await
}

/// Broadcast-friendly sibling of [`queue_peer_frame`]: enqueue a
/// [`SharedEvent`] whose encoded payload is shared (reference-counted) across
/// every peer of one broadcast, so a large image is encoded once and never
/// copied per peer. Trust and route selection mirror [`queue_peer_frame`];
/// the payload limit was already enforced when the event was encoded.
pub async fn queue_peer_shared_event<G>(
    pool: &Arc<Mutex<ConnectionPool>>,
    peer: &tailscale::PeerInfo,
    event: &SharedEvent,
    current: impl std::future::Future<Output = Option<G>>,
) -> Result<bool, String> {
    let settings = { pool.lock().await.settings.clone() };
    let trusted_key = settings
        .lock()
        .await
        .trusted_peer_keys
        .get(&peer.hostname)
        .cloned()
        .ok_or_else(|| format!("Peer {} is not paired", peer.hostname))?;
    let pinned = secure::decode_trusted_key(&trusted_key)
        .map_err(|error| format!("Peer {} has an invalid pinned key: {error}", peer.hostname))?;
    let mut queued = event.queued();
    if queued.command() == Command::ArchiveUpdatePayload {
        let authority = settings.clone();
        let hostname = peer.hostname.clone();
        let mode = settings.lock().await.connection_mode.clone();
        queued = queued.with_archive_authorization(Arc::new(move || {
            let settings = authority.blocking_lock();
            settings.sync_enabled
                && settings.connection_mode == mode
                && settings
                    .enabled_peers
                    .get(&hostname)
                    .copied()
                    .unwrap_or(true)
                && settings
                    .trusted_peer_keys
                    .get(&hostname)
                    .and_then(|key| secure::decode_trusted_key(key).ok())
                    .as_ref()
                    == Some(&pinned)
        }))?;
    }
    let tx = { pool.lock().await.sender_for_peer(peer, queued.command())? };
    let preferred = resolve_candidates(peer, TCP_PORT)?
        .first()
        .map(|candidate| candidate.target.clone())
        .ok_or_else(|| format!("Peer {} has no connection candidates", peer.hostname))?;
    #[cfg(test)]
    if queued.command() == Command::CompositePayload {
        pool.lock().await.capture_queue_attempts += 1;
    }
    tailsync_core::peer::pool::enqueue_queued_frame_checked(tx, preferred, queued, current)
        .await
        .inspect_err(|error| {
            warn!("Delivery to {} stalled: {error}", peer.hostname);
            if event.queued().command() != Command::ArchiveUpdatePayload {
                tailsync_core::sync_warning::record_delivery_stalled(&peer.hostname);
            }
        })
}

pub async fn queue_peer_file_frame(
    pool: &Arc<Mutex<ConnectionPool>>,
    peer: &tailscale::PeerInfo,
    command: Command,
    payload: Vec<u8>,
    transfer_id: TransferId,
) -> Result<DeliveryReceipt, String> {
    let settings = { pool.lock().await.settings.clone() };
    let trusted_key = settings
        .lock()
        .await
        .trusted_peer_keys
        .get(&peer.hostname)
        .cloned()
        .ok_or_else(|| format!("Peer {} is not paired", peer.hostname))?;
    secure::decode_trusted_key(&trusted_key)
        .map_err(|error| format!("Peer {} has an invalid pinned key: {error}", peer.hostname))?;

    let tx = { pool.lock().await.sender_for_peer(peer, command)? };
    let preferred = resolve_candidates(peer, TCP_PORT)?
        .first()
        .map(|candidate| candidate.target.clone())
        .ok_or_else(|| format!("Peer {} has no connection candidates", peer.hostname))?;
    let (completion_tx, completion_rx) = oneshot::channel();
    let queued = QueuedFrame::confirmed_file(command, payload, transfer_id, completion_tx)?;
    enqueue_queued_frame(tx, preferred, queued).await?;
    tailsync_core::peer::pool::await_delivery(
        completion_rx,
        command,
        &peer.hostname,
        FILE_CONFIRM_TIMEOUT,
    )
    .await
}

pub async fn queue_peer_file_window(
    pool: &Arc<Mutex<ConnectionPool>>,
    peer: &tailscale::PeerInfo,
    payloads: Vec<Vec<u8>>,
    transfer_id: TransferId,
) -> Result<DeliveryReceipt, String> {
    let settings = { pool.lock().await.settings.clone() };
    let trusted_key = settings
        .lock()
        .await
        .trusted_peer_keys
        .get(&peer.hostname)
        .cloned()
        .ok_or_else(|| format!("Peer {} is not paired", peer.hostname))?;
    secure::decode_trusted_key(&trusted_key)
        .map_err(|error| format!("Peer {} has an invalid pinned key: {error}", peer.hostname))?;
    let tx = {
        pool.lock()
            .await
            .sender_for_peer(peer, Command::FileChunk)?
    };
    let preferred = resolve_candidates(peer, TCP_PORT)?
        .first()
        .map(|candidate| candidate.target.clone())
        .ok_or_else(|| format!("Peer {} has no connection candidates", peer.hostname))?;
    let (completion_tx, completion_rx) = oneshot::channel();
    let queued = QueuedFrame::confirmed_file_window(payloads, transfer_id, completion_tx)?;
    enqueue_queued_frame(tx, preferred, queued).await?;
    tailsync_core::peer::pool::await_delivery(
        completion_rx,
        Command::FileChunk,
        &peer.hostname,
        FILE_CONFIRM_TIMEOUT,
    )
    .await
}

pub async fn queue_peer_batch_frame(
    pool: &Arc<Mutex<ConnectionPool>>,
    peer: &tailscale::PeerInfo,
    command: Command,
    payload: Vec<u8>,
    batch_id: TransferId,
) -> Result<DeliveryReceipt, String> {
    let settings = { pool.lock().await.settings.clone() };
    let trusted_key = settings
        .lock()
        .await
        .trusted_peer_keys
        .get(&peer.hostname)
        .cloned()
        .ok_or_else(|| format!("Peer {} is not paired", peer.hostname))?;
    secure::decode_trusted_key(&trusted_key)
        .map_err(|error| format!("Peer {} has an invalid pinned key: {error}", peer.hostname))?;
    let tx = { pool.lock().await.sender_for_peer(peer, command)? };
    let preferred = resolve_candidates(peer, TCP_PORT)?
        .first()
        .map(|candidate| candidate.target.clone())
        .ok_or_else(|| format!("Peer {} has no connection candidates", peer.hostname))?;
    let (completion_tx, completion_rx) = oneshot::channel();
    let queued = QueuedFrame::confirmed_batch(command, payload, batch_id, completion_tx)?;
    enqueue_queued_frame(tx, preferred, queued).await?;
    tailsync_core::peer::pool::await_delivery(
        completion_rx,
        command,
        &peer.hostname,
        FILE_CONFIRM_TIMEOUT,
    )
    .await
}

fn remaining_lazy_budget(deadline: tokio::time::Instant) -> Result<Duration, String> {
    let now = tokio::time::Instant::now();
    if now >= deadline {
        Err("Lazy clipboard paste timed out".into())
    } else {
        Ok(deadline - now)
    }
}

fn decode_lazy_payload(
    kind: tailsync_core::protocol::lazy::LazyOfferKind,
    dimensions: Option<(u32, u32)>,
    buffer: Vec<u8>,
) -> Result<sync::lazy::MaterializedPayload, String> {
    use sync::lazy::MaterializedPayload;
    use tailsync_core::protocol::lazy::LazyOfferKind;

    match kind {
        LazyOfferKind::Text => String::from_utf8(buffer)
            .map(MaterializedPayload::Text)
            .map_err(|_| "Lazy fetched text was not valid UTF-8".to_string()),
        LazyOfferKind::Image => MaterializedPayload::image(&buffer, dimensions),
        LazyOfferKind::Composite => {
            use tailsync_core::protocol::composite::{Completeness, PortableBundle};

            let bundle = PortableBundle::decode(&buffer).map_err(|error| error.to_string())?;
            if bundle.completeness != Completeness::Complete {
                return Err("Lazy clipboard composite is incomplete".into());
            }
            Ok(MaterializedPayload::composite(bundle))
        }
        LazyOfferKind::FileBatch => unreachable!(),
    }
}

#[cfg(test)]
#[test]
fn lazy_decode_validates_image_dimensions_and_caches_verified_packed_bytes() {
    use sync::lazy::MaterializedPayload;
    use tailsync_core::protocol::lazy::LazyOfferKind;

    let packed = crate::protocol::pack_rgba_image(1, 1, &[7, 8, 9, 255]).unwrap();
    assert!(decode_lazy_payload(LazyOfferKind::Image, Some((2, 1)), packed.clone()).is_err());
    assert!(
        decode_lazy_payload(LazyOfferKind::Image, Some((1, 1)), packed[..11].to_vec()).is_err()
    );
    assert!(decode_lazy_payload(LazyOfferKind::Text, None, vec![255]).is_err());
    let MaterializedPayload::Image(image) =
        decode_lazy_payload(LazyOfferKind::Image, Some((1, 1)), packed.clone()).unwrap()
    else {
        panic!("expected image payload");
    };
    image
        .with_packed_bytes(|bytes| {
            assert_eq!(bytes, packed);
            Ok(())
        })
        .unwrap();
}

async fn connect_lazy_source(
    identity: &Arc<DeviceIdentity>,
    settings: &Arc<Mutex<crypto::Settings>>,
    source_peer: &str,
    expected_device_id: &str,
) -> Result<secure::SecureConnection, String> {
    let snapshot = settings.lock().await.clone();
    let mode = &snapshot.connection_mode;
    let discovered = timeout(
        Duration::from_millis(150),
        super::cached_discover_peers(mode),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .map(|(_, peers)| peers)
    .unwrap_or_default();
    let peers = super::merge_paired_peers(&snapshot, mode, discovered);
    let peer = peers
        .into_iter()
        .find(|p| p.hostname == source_peer && p.trusted && p.enabled)
        .ok_or_else(|| format!("Source peer {source_peer} is unavailable or disabled"))?;
    let candidates = resolve_candidates(&peer, TCP_PORT)?;
    let (conn, _) =
        race_connect_and_handshake_classified(&candidates, source_peer, identity, settings)
            .await
            .map_err(|e| e.message().to_string())?;
    let actual_device_id = secure::fingerprint(conn.remote_public_key());
    if actual_device_id != expected_device_id {
        return Err("Source peer identity does not match the lazy offer".into());
    }
    if !conn.negotiated_capabilities().lazy_clipboard {
        return Err("Source peer does not support lazy clipboard fetch".into());
    }
    Ok(conn)
}

pub(crate) async fn probe_lazy_fetch_route(
    identity: &Arc<DeviceIdentity>,
    settings: &Arc<Mutex<crypto::Settings>>,
    source_peer: &str,
    expected_device_id: &str,
) -> Result<(), String> {
    timeout(Duration::from_millis(1500), async {
        let mut conn =
            connect_lazy_source(identity, settings, source_peer, expected_device_id).await?;
        confirm_lazy_fetch_route(&mut conn).await
    })
    .await
    .map_err(|_| "Lazy clipboard route check timed out".to_string())?
}

pub(super) async fn confirm_lazy_fetch_route(
    conn: &mut secure::SecureConnection,
) -> Result<(), String> {
    let heartbeat =
        Frame::try_new(Command::Heartbeat, 0, 1, vec![]).map_err(|error| error.to_string())?;
    conn.write_frame(&heartbeat)
        .await
        .map_err(|error| error.to_string())?;
    let reply = conn.read_frame().await.map_err(|error| error.to_string())?;
    if reply.command != Command::HeartbeatAck || reply.sequence != 1 || !reply.payload.is_empty() {
        return Err("Source peer did not acknowledge lazy clipboard route check".into());
    }
    Ok(())
}

/// Pull a previously accepted offer, allowing only a short part of the paste
/// deadline for discovery and reconnect if the verified path has gone away.
pub async fn fetch_lazy_offer_with_deadline(
    identity: &Arc<DeviceIdentity>,
    settings: &Arc<Mutex<crypto::Settings>>,
    source_peer: &str,
    expected_device_id: &str,
    offer: &tailsync_core::protocol::lazy::ClipboardOffer,
    deadline: tokio::time::Instant,
) -> Result<Arc<sync::lazy::MaterializedPayload>, String> {
    use tailsync_core::protocol::lazy::{
        ClipboardFetchChunk, ClipboardFetchComplete, ClipboardFetchReject, ClipboardFetchReq,
        LazyOfferKind,
    };

    let mut conn = timeout(
        remaining_lazy_budget(deadline)?.min(Duration::from_secs(3)),
        connect_lazy_source(identity, settings, source_peer, expected_device_id),
    )
    .await
    .map_err(|_| "Unable to reconnect to lazy clipboard source in time".to_string())??;

    let req = ClipboardFetchReq {
        offer_id: offer.offer_id,
    };
    let req_frame = Frame::try_new(Command::ClipboardFetchReq, 0, 1, req.encode())
        .map_err(|e| e.to_string())?;
    timeout(
        remaining_lazy_budget(deadline)?,
        conn.write_frame(&req_frame),
    )
    .await
    .map_err(|_| "Lazy clipboard paste timed out".to_string())?
    .map_err(|e| format!("Failed to send lazy fetch request: {e}"))?;

    match offer.kind {
        LazyOfferKind::Text | LazyOfferKind::Image | LazyOfferKind::Composite => {
            let expected_len = usize::try_from(offer.total_bytes)
                .map_err(|_| "Lazy offer size exceeds platform limits".to_string())?;
            let payload_copies = if offer.kind == LazyOfferKind::Composite {
                2
            } else {
                1
            };
            let lease = tailsync_core::composite::budgets::lazy_paste()
                .reserve_pipeline(
                    offer
                        .total_bytes
                        .saturating_mul(payload_copies)
                        .saturating_add(2 * 1024 * 1024),
                )
                .map_err(|e| e.to_string())?;
            let mut buffer = Vec::new();
            buffer
                .try_reserve_exact(expected_len)
                .map_err(|e| e.to_string())?;
            let mut hasher = blake3::Hasher::new();
            loop {
                let frame = timeout(remaining_lazy_budget(deadline)?, conn.read_frame())
                    .await
                    .map_err(|_| "Lazy clipboard paste timed out".to_string())?
                    .map_err(|e| format!("Lazy fetch transport error: {e}"))?;
                match frame.command {
                    Command::ClipboardFetchChunk => {
                        let chunk = ClipboardFetchChunk::decode(&frame.payload)
                            .map_err(|e| e.to_string())?;
                        if chunk.offer_id != offer.offer_id
                            || chunk.file_index != 0
                            || chunk.offset != buffer.len() as u64
                        {
                            return Err("Lazy fetch chunk sequence or offer mismatch".into());
                        }
                        if buffer.len().saturating_add(chunk.data.len()) > expected_len {
                            return Err("Lazy fetch payload exceeded advertised size".into());
                        }
                        hasher.update(&chunk.data);
                        buffer.extend_from_slice(&chunk.data);
                    }
                    Command::ClipboardFetchComplete => {
                        let done = ClipboardFetchComplete::decode(&frame.payload)
                            .map_err(|e| e.to_string())?;
                        if done.offer_id != offer.offer_id
                            || done.total_bytes != offer.total_bytes
                            || done.content_digest != offer.content_digest
                            || buffer.len() as u64 != offer.total_bytes
                            || hasher.finalize().as_bytes() != &offer.content_digest
                        {
                            return Err("Lazy fetch content digest verification failed".into());
                        }
                        break;
                    }
                    Command::ClipboardFetchReject => {
                        let reject = ClipboardFetchReject::decode(&frame.payload)
                            .map_err(|e| e.to_string())?;
                        return Err(if reject.detail.is_empty() {
                            format!("Lazy fetch rejected: {:?}", reject.reason)
                        } else {
                            reject.detail
                        });
                    }
                    Command::PeerError => {
                        return Err(String::from_utf8_lossy(&frame.payload).into_owned());
                    }
                    other => {
                        return Err(format!("Unexpected frame during lazy fetch: {other:?}"));
                    }
                }
            }
            drop(conn);
            remaining_lazy_budget(deadline)?;
            let kind = offer.kind;
            let dimensions = offer.image_dimensions;
            let mut decode = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                remaining_lazy_budget(deadline)?;
                decode_lazy_payload(kind, dimensions, buffer).map(Arc::new)
            });
            match tokio::time::timeout_at(deadline, &mut decode).await {
                Ok(result) => {
                    remaining_lazy_budget(deadline)?;
                    result
                        .map_err(|error| format!("Lazy clipboard decode worker failed: {error}"))?
                }
                Err(_) => {
                    decode.abort();
                    Err("Lazy clipboard paste timed out".into())
                }
            }
        }
        LazyOfferKind::FileBatch => {
            let files_dir = db::get_clipboard_files_dir();
            tailsync_core::private_fs::create_private_dir_all(&files_dir)
                .map_err(|e| format!("Could not prepare clipboard files dir: {e}"))?;
            let batch_dir = files_dir.join(format!("lazy-{}", offer.offer_id.as_hex()));
            tailsync_core::private_fs::create_private_dir_all(&batch_dir)
                .map_err(|e| format!("Could not create lazy batch dir: {e}"))?;

            let mut active_index: Option<usize> = None;
            let mut active_file: Option<tokio::fs::File> = None;
            let mut active_written: u64 = 0;
            let mut active_hasher = blake3::Hasher::new();
            let mut completed_files: Vec<Option<sync::ReceivedFile>> =
                vec![None; offer.files.len()];
            let mut total_received: u64 = 0;

            let finalize_active = |idx: usize,
                                   written: u64,
                                   hasher: blake3::Hasher,
                                   offer: &tailsync_core::protocol::lazy::ClipboardOffer,
                                   batch_dir: &std::path::Path|
             -> Result<sync::ReceivedFile, String> {
                let meta = offer
                    .files
                    .get(idx)
                    .ok_or_else(|| "File index out of range".to_string())?;
                if written != meta.size {
                    return Err(format!("Lazy file {} size mismatch", meta.name));
                }
                let digest = hasher.finalize().to_hex().to_string();
                if digest != meta.hash {
                    return Err(format!("Lazy file {} checksum mismatch", meta.name));
                }
                Ok(sync::ReceivedFile {
                    name: meta.name.clone(),
                    size: meta.size,
                    hash: meta.hash.clone(),
                    path: batch_dir.join(&meta.name),
                })
            };

            let fetch_result: Result<(), String> = async {
                loop {
                    let frame = timeout(remaining_lazy_budget(deadline)?, conn.read_frame())
                        .await
                        .map_err(|_| "Lazy clipboard paste timed out".to_string())?
                        .map_err(|e| format!("Lazy file fetch transport error: {e}"))?;
                    match frame.command {
                        Command::ClipboardFetchChunk => {
                            let chunk = ClipboardFetchChunk::decode(&frame.payload)
                                .map_err(|e| e.to_string())?;
                            if chunk.offer_id != offer.offer_id {
                                return Err("Lazy file chunk offer mismatch".into());
                            }
                            let idx = chunk.file_index as usize;
                            let meta = offer
                                .files
                                .get(idx)
                                .ok_or_else(|| "Lazy file chunk index out of range".to_string())?;
                            if active_index != Some(idx) {
                                if let Some(prev_idx) = active_index.take() {
                                    if let Some(mut f) = active_file.take() {
                                        let _ = f.flush().await;
                                    }
                                    let finished = finalize_active(
                                        prev_idx,
                                        active_written,
                                        std::mem::replace(
                                            &mut active_hasher,
                                            blake3::Hasher::new(),
                                        ),
                                        offer,
                                        &batch_dir,
                                    )?;
                                    completed_files[prev_idx] = Some(finished);
                                }
                                if completed_files[idx].is_some() || chunk.offset != 0 {
                                    return Err("Out-of-order lazy file stream".into());
                                }
                                let dest = batch_dir.join(&meta.name);
                                let std_file =
                                    tailsync_core::private_fs::create_private_file(&dest)
                                        .map_err(|e| format!("Could not create lazy file: {e}"))?;
                                active_file = Some(tokio::fs::File::from_std(std_file));
                                active_index = Some(idx);
                                active_written = 0;
                                active_hasher = blake3::Hasher::new();
                            }
                            if chunk.offset != active_written
                                || active_written.saturating_add(chunk.data.len() as u64)
                                    > meta.size
                            {
                                return Err("Lazy file chunk offset or size invalid".into());
                            }
                            if let Some(file) = active_file.as_mut() {
                                file.write_all(&chunk.data)
                                    .await
                                    .map_err(|e| format!("Lazy file write failed: {e}"))?;
                            }
                            active_hasher.update(&chunk.data);
                            active_written += chunk.data.len() as u64;
                            total_received = total_received.saturating_add(chunk.data.len() as u64);
                        }
                        Command::ClipboardFetchComplete => {
                            let done = ClipboardFetchComplete::decode(&frame.payload)
                                .map_err(|e| e.to_string())?;
                            if let Some(prev_idx) = active_index.take() {
                                if let Some(mut f) = active_file.take() {
                                    f.flush()
                                        .await
                                        .map_err(|e| format!("Lazy file flush failed: {e}"))?;
                                }
                                let finished = finalize_active(
                                    prev_idx,
                                    active_written,
                                    std::mem::replace(&mut active_hasher, blake3::Hasher::new()),
                                    offer,
                                    &batch_dir,
                                )?;
                                completed_files[prev_idx] = Some(finished);
                            }
                            // Handle any zero-byte files in the batch cleanly.
                            for (idx, meta) in offer.files.iter().enumerate() {
                                if completed_files[idx].is_none() && meta.size == 0 {
                                    let empty_hash = blake3::hash(&[]).to_hex().to_string();
                                    if empty_hash != meta.hash {
                                        return Err("Zero-byte file hash mismatch".into());
                                    }
                                    let dest = batch_dir.join(&meta.name);
                                    let _ = tailsync_core::private_fs::create_private_file(&dest)
                                        .map_err(|e| {
                                        format!("Could not create empty file: {e}")
                                    })?;
                                    completed_files[idx] = Some(sync::ReceivedFile {
                                        name: meta.name.clone(),
                                        size: 0,
                                        hash: meta.hash.clone(),
                                        path: dest,
                                    });
                                }
                            }
                            if done.offer_id != offer.offer_id
                                || done.total_bytes != offer.total_bytes
                                || done.content_digest != offer.content_digest
                                || total_received != offer.total_bytes
                                || completed_files.iter().any(Option::is_none)
                            {
                                return Err("Lazy file batch verification failed".into());
                            }
                            break;
                        }
                        Command::ClipboardFetchReject => {
                            let reject = ClipboardFetchReject::decode(&frame.payload)
                                .map_err(|e| e.to_string())?;
                            return Err(if reject.detail.is_empty() {
                                format!("Lazy file fetch rejected: {:?}", reject.reason)
                            } else {
                                reject.detail
                            });
                        }
                        Command::PeerError => {
                            return Err(String::from_utf8_lossy(&frame.payload).into_owned());
                        }
                        other => {
                            return Err(format!(
                                "Unexpected frame during lazy file fetch: {other:?}"
                            ));
                        }
                    }
                }
                Ok(())
            }
            .await;

            let _ = conn.shutdown().await;
            if let Err(error) = fetch_result {
                drop(active_file);
                let _ = std::fs::remove_dir_all(&batch_dir);
                return Err(error);
            }
            let received: Vec<sync::ReceivedFile> = completed_files.into_iter().flatten().collect();
            Ok(Arc::new(sync::lazy::MaterializedPayload::Files(received)))
        }
    }
}

/// Start persistent connection tasks before the first clipboard payload so
/// copying does not pay TCP and Noise handshake latency.
pub async fn prewarm_connections(
    pool: Arc<Mutex<ConnectionPool>>,
    peers: Vec<tailscale::PeerInfo>,
) {
    for peer in peers
        .into_iter()
        .filter(|peer| peer.enabled && peer.trusted)
    {
        let mut pool = pool.lock().await;
        let settings = pool.settings.clone();
        let settings = settings.lock().await;
        if !settings.trusted_peer_keys.contains_key(&peer.hostname)
            || !settings
                .enabled_peers
                .get(&peer.hostname)
                .copied()
                .unwrap_or(true)
        {
            continue;
        }
        let Some(mode) =
            tailsync_core::peer::types::ConnectionMode::parse(&settings.connection_mode)
        else {
            continue;
        };
        let mut peer = peer;
        peer.candidates
            .retain(|candidate| mode.allows(candidate.interface));
        if peer.candidates.is_empty() {
            continue;
        }
        // Keep the current authorization guard until worker creation. The
        // disable/forget path removes workers only after releasing Settings.
        if let Err(error) = pool.sender_for_peer(&peer, Command::TextPayload) {
            debug!("Could not prewarm {}: {error}", peer.hostname);
        }
    }
}

async fn enqueue_pool_frame(
    tx: PoolSender,
    target: ResolvedTarget,
    peer_label: &str,
    cmd: Command,
    payload: Vec<u8>,
) -> Result<(), String> {
    enqueue_pool_queued_frame(
        tx,
        target,
        peer_label,
        QueuedFrame::new_async(cmd, payload).await?,
    )
    .await
}

/// Hand an already-built queued frame to the worker, surfacing a stall the
/// same way [`enqueue_pool_frame`] does: pairing and route selection have
/// already succeeded, so a failure here means the frame genuinely could not
/// be handed to the worker (channel full past the pool timeout, or the worker
/// exited) and must not be swallowed by the clipboard broadcast.
async fn enqueue_pool_queued_frame(
    tx: PoolSender,
    target: ResolvedTarget,
    peer_label: &str,
    queued: QueuedFrame,
) -> Result<(), String> {
    enqueue_queued_frame(tx, target, queued)
        .await
        .inspect_err(|error| {
            warn!("Delivery to {peer_label} stalled: {error}");
            tailsync_core::sync_warning::record_delivery_stalled(peer_label);
        })
}

async fn enqueue_queued_frame(
    tx: PoolSender,
    target: ResolvedTarget,
    queued: QueuedFrame,
) -> Result<(), String> {
    tailsync_core::peer::pool::enqueue_queued_frame(tx, target, queued).await
}

/// Platform adapter for the shared connection worker.
///
/// Binds candidate resolution, the connect + handshake executor, session
/// registration, and protocol diagnostics to this crate's network module.
struct PoolAdapter {
    identity: Arc<DeviceIdentity>,
    settings: Arc<Mutex<crypto::Settings>>,
}

impl tailsync_core::peer::delivery::ConnectionAdapter for PoolAdapter {
    type Connection = secure::SecureConnection;
    type SessionLease = tailsync_core::peer::health::SessionGuard;

    async fn connect(
        &self,
        hostname: &str,
        candidates: &[ResolvedCandidate],
    ) -> Result<(secure::SecureConnection, ResolvedCandidate), String> {
        self.connect_classified(hostname, candidates)
            .await
            .map_err(|failure| failure.message().to_string())
    }

    async fn connect_classified(
        &self,
        hostname: &str,
        candidates: &[ResolvedCandidate],
    ) -> Result<(secure::SecureConnection, ResolvedCandidate), secure::ConnectionFailure> {
        let (conn, candidate) = race_connect_and_handshake_classified(
            candidates,
            hostname,
            &self.identity,
            &self.settings,
        )
        .await?;
        if candidate.candidate.interface == ConnectionInterface::Iroh {
            super::iroh::remember_rtt_capability(&candidate.candidate.address);
        }
        Ok((conn, candidate))
    }

    fn register_session(
        &self,
        hostname: &str,
        interface: ConnectionInterface,
        address: &str,
        latency_ms: u64,
    ) -> Self::SessionLease {
        if interface == ConnectionInterface::Iroh {
            super::iroh::remember_rtt_capability(address);
        }
        register_active_session(hostname, interface, address, latency_ms)
    }

    fn record_protocol_error(&self, hostname: &str, error: &str) {
        record_protocol_compatibility_error(hostname, error);
    }

    fn clear_protocol_error(&self, hostname: &str) {
        clear_protocol_compatibility_error(hostname);
    }

    async fn refresh_candidates(
        &self,
        hostname: &str,
        candidates: &mut Vec<ResolvedCandidate>,
    ) -> bool {
        refresh_learned_candidates(candidates, hostname, &self.settings).await
    }

    async fn heartbeat_payload(
        &self,
        stream: &mut Self::Connection,
        interface: ConnectionInterface,
    ) -> Vec<u8> {
        if interface == ConnectionInterface::Lan || stream.remote_lan_ips().is_none() {
            return Vec::new();
        }
        let settings = self.settings.lock().await;
        if !current_peer_is_trusted(&settings, stream, interface) {
            return Vec::new();
        }
        let mode = settings.connection_mode.clone();
        drop(settings);
        secure::encode_lan_hint_payload(&local_lan_ips_for_mode(&mode)).unwrap_or_default()
    }

    async fn record_heartbeat_payload(
        &self,
        stream: &mut Self::Connection,
        interface: ConnectionInterface,
        payload: &[u8],
    ) {
        if interface == ConnectionInterface::Lan || stream.remote_lan_ips().is_none() {
            return;
        }
        let Some(hints) = secure::decode_lan_hint_payload(payload) else {
            return;
        };
        let settings = self.settings.lock().await;
        if current_peer_is_trusted(&settings, stream, interface) {
            super::record_peer_lan_update(&settings, &stream.peer_identity().hostname, &hints);
        }
    }

    async fn lan_upgrade_candidates(&self, hostname: &str) -> Vec<ResolvedCandidate> {
        let settings = self.settings.lock().await;
        if !mode_allows_lan(&settings.connection_mode)
            || !settings.trusted_peer_keys.contains_key(hostname)
            || !settings
                .enabled_peers
                .get(hostname)
                .copied()
                .unwrap_or(true)
        {
            return Vec::new();
        }
        authenticated_lan_candidates(hostname).collect()
    }
}

/// Background task for one pooled connection: delegates the entire lifecycle
/// loop (reconnect, heartbeat, keep-frame, queue priority) to the shared
/// worker in `tailsync_core`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn connection_task(
    candidates: Vec<ResolvedCandidate>,
    hostname: String,
    priority_rx: mpsc::Receiver<QueuedFrame>,
    bulk_rx: mpsc::Receiver<QueuedFrame>,
    identity: Arc<DeviceIdentity>,
    settings: Arc<Mutex<crypto::Settings>>,
    shutdown: watch::Receiver<bool>,
    retry_wakeup: Arc<tokio::sync::Notify>,
    candidate_rx: tokio::sync::watch::Receiver<Vec<ResolvedCandidate>>,
    upgrade_lan_on_heartbeat: bool,
) {
    let adapter = PoolAdapter { identity, settings };
    let config = tailsync_core::peer::delivery::WorkerConfig {
        retry_wakeup,
        candidate_updates: Some(candidate_rx),
        upgrade_lan_on_heartbeat,
        ..Default::default()
    };
    tailsync_core::peer::delivery::run_connection_worker(
        &adapter,
        &config,
        candidates,
        hostname,
        priority_rx,
        bulk_rx,
        shutdown,
    )
    .await
}

fn current_peer_is_trusted(
    settings: &crypto::Settings,
    connection: &secure::SecureConnection,
    interface: ConnectionInterface,
) -> bool {
    let hostname = &connection.peer_identity().hostname;
    tailsync_core::peer::types::ConnectionMode::parse(&settings.connection_mode)
        .is_some_and(|mode| mode.allows(interface))
        && settings
            .enabled_peers
            .get(hostname)
            .copied()
            .unwrap_or(true)
        && settings
            .trusted_peer_keys
            .get(hostname)
            .and_then(|key| secure::decode_trusted_key(key).ok())
            .is_some_and(|key| key.as_slice() == connection.remote_public_key())
}

fn authenticated_lan_candidates(hostname: &str) -> impl Iterator<Item = ResolvedCandidate> {
    lan::authenticated_lan_hints(hostname)
        .into_iter()
        .map(|ip| ResolvedCandidate {
            candidate: PeerCandidate::remembered(ConnectionInterface::Lan, ip.to_string()),
            target: ResolvedTarget::Tcp(SocketAddr::from((ip, TCP_PORT))),
        })
}

async fn refresh_learned_candidates(
    candidates: &mut Vec<ResolvedCandidate>,
    hostname: &str,
    settings: &Arc<Mutex<crypto::Settings>>,
) -> bool {
    let mut learned = false;
    let (mode, endpoint_id) = {
        let settings = settings.lock().await;
        let parsed = tailsync_core::peer::types::ConnectionMode::parse(&settings.connection_mode);
        let allows_iroh = parsed.is_some_and(|mode| mode.allows(ConnectionInterface::Iroh));
        let endpoint_id = allows_iroh
            .then(|| {
                settings
                    .trusted_peer_addresses
                    .get(hostname)
                    .and_then(|addresses| addresses.get("iroh"))
                    .cloned()
            })
            .flatten();
        (parsed, endpoint_id)
    };

    candidates
        .retain(|candidate| mode.is_some_and(|mode| mode.allows(candidate.candidate.interface)));
    if let Some(endpoint_id) =
        endpoint_id.and_then(|id| tailsync_core::iroh_transport::canonical_endpoint_id(&id).ok())
    {
        candidates.retain(|candidate| {
            candidate.candidate.interface != ConnectionInterface::Iroh
                || candidate.candidate.address == endpoint_id
        });
        if !candidates.iter().any(|candidate| {
            candidate.candidate.interface == ConnectionInterface::Iroh
                && candidate.candidate.address == endpoint_id
        }) {
            candidates.push(ResolvedCandidate {
                candidate: PeerCandidate::new(ConnectionInterface::Iroh, endpoint_id.clone()),
                target: ResolvedTarget::Iroh(endpoint_id),
            });
            learned = true;
        }
    }

    if mode.is_some_and(|mode| mode.allows(ConnectionInterface::Lan)) {
        for hint in authenticated_lan_candidates(hostname) {
            if !candidates
                .iter()
                .any(|candidate| candidate.target == hint.target)
            {
                candidates.push(hint);
                learned = true;
            }
        }
    }

    if learned {
        candidates.sort_by_key(|candidate| candidate.candidate.priority);
    }
    learned
}

pub(super) async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}
/// Retained string-compat entry: the production worker uses
/// [`race_connect_and_handshake_classified`] so the failure kind survives;
/// this wrapper keeps the historical `String` signature for callers that only
/// need the joined text.
#[allow(dead_code)]
pub(super) async fn race_connect_and_handshake(
    candidates: &[ResolvedCandidate],
    hostname: &str,
    identity: &Arc<DeviceIdentity>,
    settings: &Arc<Mutex<crypto::Settings>>,
) -> Result<(secure::SecureConnection, ResolvedCandidate), String> {
    race_connect_and_handshake_classified(candidates, hostname, identity, settings)
        .await
        .map_err(|failure| failure.message().to_string())
}

/// Typed race used by the pooled worker: keeps the handshake failure kind
/// (protocol mismatch, identity mismatch, timeout, ...) intact from
/// `connect_and_handshake` all the way to `ConnectionAdapter`.
pub(super) async fn race_connect_and_handshake_classified(
    candidates: &[ResolvedCandidate],
    hostname: &str,
    identity: &Arc<DeviceIdentity>,
    settings: &Arc<Mutex<crypto::Settings>>,
) -> Result<(secure::SecureConnection, ResolvedCandidate), secure::ConnectionFailure> {
    let identity = identity.clone();
    let settings = settings.clone();
    let hostname = hostname.to_string();
    tailsync_core::peer::delivery::race_connections_classified(
        candidates,
        IROH_CONNECTION_TIMEOUT + HANDSHAKE_TIMEOUT,
        move |target, _candidate| {
            let identity = identity.clone();
            let settings = settings.clone();
            let hostname = hostname.clone();
            async move {
                connect_and_handshake(&target, &hostname, &identity, &settings)
                    .await
                    .map_err(secure::ConnectionFailure::from_boxed)
            }
        },
    )
    .await
}

async fn connect_and_handshake(
    target: &ResolvedTarget,
    hostname: &str,
    identity: &DeviceIdentity,
    settings: &Arc<Mutex<crypto::Settings>>,
) -> Result<secure::SecureConnection, Box<dyn std::error::Error + Send + Sync>> {
    let (expected_key, mode, capabilities) = {
        let settings = settings.lock().await;
        if !settings
            .enabled_peers
            .get(hostname)
            .copied()
            .unwrap_or(true)
        {
            return Err(std::io::Error::other("Peer is disabled").into());
        }
        (
            settings
                .trusted_peer_keys
                .get(hostname)
                .cloned()
                .ok_or_else(|| format!("Peer {hostname} is not paired"))?,
            settings.connection_mode.clone(),
            secure::CapabilitySwitches::runtime_defaults()
                .clipboard_advertisement(settings.lazy_clipboard_enabled),
        )
    };
    let expected_key = secure::decode_trusted_key(&expected_key)?;
    let interface = match target {
        ResolvedTarget::Iroh(_) => ConnectionInterface::Iroh,
        ResolvedTarget::Tcp(address) => {
            infer_interface(&address.ip().to_string()).map_err(std::io::Error::other)?
        }
    };
    if !tailsync_core::peer::types::ConnectionMode::parse(&mode)
        .is_some_and(|mode| mode.allows(interface))
    {
        return Err(
            std::io::Error::other("Route is unavailable in the selected connection mode").into(),
        );
    }
    let local_lan_ips =
        (interface != ConnectionInterface::Lan).then(|| local_lan_ips_for_mode(&mode));
    let connection = match target {
        ResolvedTarget::Tcp(address) => {
            let stream = timeout(CONNECTION_TIMEOUT, TcpStream::connect(address))
                .await
                .map_err(|_| connection_timeout("TCP connection timed out"))??;
            timeout(
                HANDSHAKE_TIMEOUT,
                secure::connect_with_advertised_capabilities_and_lan_ips(
                    stream,
                    identity,
                    local_peer_identity(&mode),
                    hostname,
                    &expected_key,
                    capabilities,
                    local_lan_ips.as_deref(),
                ),
            )
            .await
            .map_err(|_| connection_timeout("Secure handshake timed out"))??
        }
        ResolvedTarget::Iroh(endpoint_id) => {
            let stream = timeout(IROH_CONNECTION_TIMEOUT, async {
                let endpoint = iroh::endpoint().await.map_err(std::io::Error::other)?;
                endpoint
                    .connect(endpoint_id)
                    .await
                    .map_err(std::io::Error::other)
            })
            .await
            .map_err(|_| connection_timeout("Iroh connection timed out"))??;
            timeout(
                HANDSHAKE_TIMEOUT,
                secure::connect_with_advertised_capabilities_and_lan_ips(
                    stream,
                    identity,
                    local_peer_identity(&mode),
                    hostname,
                    &expected_key,
                    capabilities,
                    local_lan_ips.as_deref(),
                ),
            )
            .await
            .map_err(|_| connection_timeout("Secure handshake timed out"))??
        }
    };

    if let ResolvedTarget::Iroh(endpoint_id) = target {
        let claimed = connection
            .peer_identity()
            .iroh_endpoint_id
            .as_deref()
            .ok_or_else(|| {
                secure::ConnectionFailure::new(
                    secure::ConnectionFailureKind::IdentityMismatch,
                    "Peer did not bind its Noise identity to an Iroh endpoint",
                )
            })?;
        let claimed =
            tailsync_core::iroh_transport::canonical_endpoint_id(claimed).map_err(|error| {
                secure::ConnectionFailure::new(
                    secure::ConnectionFailureKind::InvalidAdvertisement,
                    error,
                )
            })?;
        if &claimed != endpoint_id {
            return Err(secure::ConnectionFailure::new(
                secure::ConnectionFailureKind::IdentityMismatch,
                "Peer Iroh endpoint does not match its Noise identity",
            )
            .into());
        }
    }

    let mut latest = settings.lock().await;
    if !latest.enabled_peers.get(hostname).copied().unwrap_or(true)
        || latest.connection_mode != mode
        || latest
            .trusted_peer_keys
            .get(hostname)
            .and_then(|key| secure::decode_trusted_key(key).ok())
            .as_ref()
            != Some(&expected_key)
    {
        return Err(std::io::Error::other("Peer authorization changed during handshake").into());
    }
    if let ResolvedTarget::Tcp(address) = target {
        let ip_text = address.ip().to_string();
        if let Ok(interface) = infer_interface(&ip_text) {
            if let Err(error) = latest.remember_peer_address(hostname, interface.as_str(), &ip_text)
            {
                warn!(
                    "Could not remember {} address for {hostname}: {error}",
                    interface.as_str()
                );
            }
        }
    }
    if let Some(endpoint_id) = &connection.peer_identity().iroh_endpoint_id {
        if let Err(error) = latest.remember_peer_address(hostname, "iroh", endpoint_id) {
            warn!("Could not remember Iroh endpoint for {hostname}: {error}");
        }
    }
    if interface != ConnectionInterface::Lan {
        if let Some(hints) = connection.remote_lan_ips() {
            super::record_peer_lan_update(&latest, hostname, hints);
        }
    }
    Ok(connection)
}

fn connection_timeout(message: &str) -> secure::ConnectionFailure {
    secure::ConnectionFailure::new(secure::ConnectionFailureKind::TimedOut, message)
}

// ═══════════════════════════════════════════════════════════════════
// TCP server (inbound connections from peers)
// ═══════════════════════════════════════════════════════════════════
