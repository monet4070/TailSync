use super::*;
use tailsync_core::peer::admission::peer_is_allowed;
use tailsync_core::peer::event_receiver::process_reliable_event;
use tailsync_core::peer::inbound_source::InboundSource;
use tailsync_core::peer::operation_lock;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::Instrument;

pub(super) use tailsync_core::peer::connection_limiter::ConnectionLimiter;

/// Start the async TCP server.  Runs until the app shuts down.
pub async fn start_server(
    sync_engine: Arc<Mutex<sync::SyncEngine>>,
    database: Arc<Mutex<db::HistoryDB>>,
    settings: Arc<Mutex<crypto::Settings>>,
    identity: Arc<DeviceIdentity>,
    pairing: Arc<PairingManager>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let addr = SocketAddr::from(([0, 0, 0, 0], TCP_PORT));
    let limiter = ConnectionLimiter::new(64, 8);
    let mut handlers = tokio::task::JoinSet::new();

    loop {
        if *shutdown.borrow() {
            break;
        }
        TCP_SERVER_HEALTHY.store(false, Ordering::Release);
        let listener = match bind_tcp_listener(addr) {
            Ok(listener) => listener,
            Err(error) => {
                error!("TCP server bind error: {}", error);
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = wait_for_shutdown(&mut shutdown) => break,
                }
                continue;
            }
        };
        TCP_SERVER_HEALTHY.store(true, Ordering::Release);
        info!("TCP server listening on port {}", TCP_PORT);

        loop {
            let accepted = tokio::select! {
                accepted = listener.accept() => Some(accepted),
                joined = handlers.join_next(), if !handlers.is_empty() => {
                    if let Some(Err(error)) = joined {
                        debug!("Inbound connection task ended unexpectedly: {error}");
                    }
                    continue;
                }
                _ = wait_for_shutdown(&mut shutdown) => None,
            };
            let Some(accepted) = accepted else {
                break;
            };
            match accepted {
                Ok((stream, peer_addr)) => {
                    let Some(permit) = limiter.try_acquire(peer_addr.ip()) else {
                        warn!("Connection limit reached for an inbound peer");
                        debug!("Rejected inbound address: {peer_addr}");
                        continue;
                    };
                    debug!("New connection from {}", peer_addr);
                    let sync = sync_engine.clone();
                    let db = database.clone();
                    let settings = settings.clone();
                    let identity = identity.clone();
                    let pairing = pairing.clone();
                    handlers.spawn(async move {
                        let _permit = permit;
                        if let Err(e) = handle_connection(
                            stream, peer_addr, sync, db, settings, identity, pairing,
                        )
                        .await
                        {
                            warn!("Inbound peer connection error: {e}");
                            debug!("Failed inbound address: {peer_addr}");
                        }
                    });
                }
                Err(error) => {
                    error!("TCP accept error: {}; rebuilding listener", error);
                    TCP_SERVER_HEALTHY.store(false, Ordering::Release);
                    break;
                }
            }
        }
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = wait_for_shutdown(&mut shutdown) => break,
        }
    }

    TCP_SERVER_HEALTHY.store(false, Ordering::Release);
    if timeout(Duration::from_secs(2), async {
        while handlers.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        warn!("Timed out while draining inbound peer connections");
        handlers.abort_all();
        while handlers.join_next().await.is_some() {}
    }
    info!("TCP server stopped for application shutdown");
    Ok(())
}
async fn handle_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    sync_engine: Arc<Mutex<sync::SyncEngine>>,
    database: Arc<Mutex<db::HistoryDB>>,
    settings: Arc<Mutex<crypto::Settings>>,
    identity: Arc<DeviceIdentity>,
    pairing: Arc<PairingManager>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (source_allowed, mode, capabilities) = {
        let settings = settings.lock().await;
        (
            source_matches_mode(peer_addr.ip(), &settings.connection_mode),
            settings.connection_mode.clone(),
            secure::CapabilitySwitches::runtime_defaults()
                .clipboard_advertisement(settings.lazy_clipboard_enabled),
        )
    };
    if !source_allowed {
        return Err("Connection source is outside the selected network".into());
    }

    let accepted = timeout(
        HANDSHAKE_TIMEOUT,
        secure::accept_with_advertised_capabilities(
            stream,
            &identity,
            local_peer_identity(&mode),
            pairing.subscribe_window(),
            capabilities,
        ),
    )
    .await
    .map_err(|_| "Handshake timed out")??;
    handle_accepted_connection(
        accepted,
        InboundSource::Tcp(peer_addr),
        sync_engine,
        database,
        settings,
        Some(pairing),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_iroh_connection<S>(
    stream: S,
    remote_endpoint_id: String,
    sync_engine: Arc<Mutex<sync::SyncEngine>>,
    database: Arc<Mutex<db::HistoryDB>>,
    settings: Arc<Mutex<crypto::Settings>>,
    identity: Arc<DeviceIdentity>,
    pairing: Arc<PairingManager>,
    remote_invite: Option<tailsync_core::pairing::InviteClaim>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: secure::SessionIo + 'static,
{
    let (mode, capabilities) = {
        let settings = settings.lock().await;
        (
            settings.connection_mode.clone(),
            secure::CapabilitySwitches::runtime_defaults()
                .clipboard_advertisement(settings.lazy_clipboard_enabled),
        )
    };
    if !tailsync_core::peer::types::ConnectionMode::parse(&mode)
        .is_some_and(|mode| mode.allows(tailsync_core::peer::types::ConnectionInterface::Iroh))
    {
        return Err("Iroh connections are unavailable in the selected connection mode".into());
    }
    let accepted = timeout(
        HANDSHAKE_TIMEOUT,
        secure::accept_with_advertised_capabilities(
            stream,
            &identity,
            local_peer_identity(&mode),
            pairing.subscribe_window(),
            capabilities,
        ),
    )
    .await
    .map_err(|_| "Handshake timed out")??;
    let claimed_endpoint_id = accepted
        .peer_identity
        .iroh_endpoint_id
        .as_deref()
        .ok_or("Peer did not bind its Noise identity to an Iroh endpoint")?;
    let claimed_endpoint_id =
        tailsync_core::iroh_transport::canonical_endpoint_id(claimed_endpoint_id)?;
    if claimed_endpoint_id != remote_endpoint_id {
        return Err("Peer Iroh endpoint does not match its Noise identity".into());
    }
    if accepted.purpose == secure::HandshakePurpose::Pairing {
        super::iroh::remember_rtt_capability(&remote_endpoint_id);
    }
    handle_accepted_connection(
        accepted,
        InboundSource::Iroh(remote_endpoint_id),
        sync_engine,
        database,
        settings,
        Some(pairing),
        remote_invite,
    )
    .await
}

/// Validate the application-level capability before entering the normal Noise
/// pairing handshake.  An invalid capability receives only a generic reject
/// byte and never consumes a pairing failure budget.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_iroh_invite_connection(
    mut stream: tailsync_core::iroh_transport::IrohBiStream,
    remote_endpoint_id: String,
    invite_manager: Arc<tailsync_core::pairing::RemotePairingInviteManager>,
    sync_engine: Arc<Mutex<sync::SyncEngine>>,
    database: Arc<Mutex<db::HistoryDB>>,
    settings: Arc<Mutex<crypto::Settings>>,
    identity: Arc<DeviceIdentity>,
    pairing: Arc<PairingManager>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    const INVITE_PREFACE_TIMEOUT: Duration = Duration::from_secs(3);
    let mut encoded = [0u8; tailsync_core::pairing::invite::INVITE_HELLO_LENGTH];
    let read_result = timeout(INVITE_PREFACE_TIMEOUT, stream.read_exact(&mut encoded)).await;
    let hello = match read_result {
        Ok(Ok(_)) => tailsync_core::pairing::InviteHello::decode(&encoded),
        _ => Err(tailsync_core::pairing::InviteError::InvalidFormat),
    };
    let claim = match hello {
        Ok(hello) => match invite_manager.claim(&hello) {
            Ok(claim) => claim,
            Err(error) => {
                let _ = timeout(
                    INVITE_PREFACE_TIMEOUT,
                    tailsync_core::pairing::invite::reject_invite(&mut stream),
                )
                .await;
                return Err(error.to_string().into());
            }
        },
        Err(error) => {
            let _ = timeout(
                INVITE_PREFACE_TIMEOUT,
                tailsync_core::pairing::invite::reject_invite(&mut stream),
            )
            .await;
            return Err(error.to_string().into());
        }
    };
    timeout(
        INVITE_PREFACE_TIMEOUT,
        stream.write_all(&[tailsync_core::pairing::invite::INVITE_ACK_ACCEPTED]),
    )
    .await??;
    timeout(INVITE_PREFACE_TIMEOUT, stream.flush()).await??;
    handle_iroh_connection(
        stream,
        remote_endpoint_id,
        sync_engine,
        database,
        settings,
        identity,
        pairing,
        Some(claim),
    )
    .await
}

async fn handle_accepted_connection(
    accepted: secure::AcceptedConnection,
    source: InboundSource,
    sync_engine: Arc<Mutex<sync::SyncEngine>>,
    database: Arc<Mutex<db::HistoryDB>>,
    settings: Arc<Mutex<crypto::Settings>>,
    pairing: Option<Arc<PairingManager>>,
    remote_invite: Option<tailsync_core::pairing::InviteClaim>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let session_id = accepted.connection.session_id().to_string();
    let peer = accepted.peer_identity.hostname.clone();
    let peer_id = tailsync_core::observability::peer_id(&accepted.remote_public_key);
    let interface = source
        .interface()
        .map(|interface| interface.as_str().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    handle_accepted_connection_inner(
        accepted,
        source,
        sync_engine,
        database,
        settings,
        pairing,
        remote_invite,
    )
    .instrument(tracing::info_span!(
        "secure.session",
        session_id = %session_id,
        peer = %peer,
        peer_id = %peer_id,
        interface = %interface,
    ))
    .await
}

/// Test-only coverage probe: incremented whenever the batch state is read while the
/// shared admission lock is NOT held. The lock has to span the state reads and the
/// reservation, not just the reservation, or two concurrent batches can both read
/// `pending_bytes == 0` and both reserve. Same pattern as `BULK_STORAGE_SIZE_SCANS`.
#[cfg(test)]
pub(crate) static ADMISSION_LOCK_COVERAGE_VIOLATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Outcome of admitting an incoming file batch.
#[derive(Debug)]
pub(crate) enum BatchAdmission {
    /// The batch may proceed; the peer is answered with `FileBatchAccept`.
    Admitted,
    /// Only this batch is refused; the session continues with `FileBatchReject`.
    Rejected(String),
}

/// Admit an incoming file batch, holding the shared admission lock across manifest
/// validation, the pending-byte accounting, the durable receipt read and the
/// reservation. That serialization is what stops two concurrent batches from both
/// claiming the same space.
///
/// `Err` is a protocol or storage failure that aborts the session (the historical
/// `?` behaviour of the block this replaced); `Ok(Rejected)` refuses one batch and
/// lets the session continue.
pub(crate) async fn admit_incoming_file_batch(
    manifest: &sync::FileBatchManifest,
    peer_info: &secure::PeerIdentity,
    source_device_id: &str,
    sync_engine: &Arc<Mutex<sync::SyncEngine>>,
    database: &Arc<Mutex<db::HistoryDB>>,
    receive_epoch: u64,
) -> Result<BatchAdmission, String> {
    let _admission_guard = sync::file_batch_admission_lock().lock().await;
    if let Err(error) = manifest.validate() {
        return Ok(BatchAdmission::Rejected(error.to_string()));
    }
    let manifest_hash =
        sync::SyncEngine::file_batch_manifest_hash(manifest).map_err(|error| error.to_string())?;
    #[cfg(test)]
    if sync::file_batch_admission_lock().try_lock().is_ok() {
        ADMISSION_LOCK_COVERAGE_VIOLATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let (already_active, pending_bytes, pending_commit_bytes) = {
        let engine = sync_engine.lock().await;
        (
            engine.has_file_batch(&peer_info.hostname, manifest.batch_id)
                || engine.is_file_batch_completed(&peer_info.hostname, manifest.batch_id),
            engine.pending_file_batch_bytes(),
            engine.pending_file_batch_commit_bytes(),
        )
    };
    #[cfg(test)]
    if sync::file_batch_admission_lock().try_lock().is_ok() {
        ADMISSION_LOCK_COVERAGE_VIOLATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let receipt_database = Arc::clone(database);
    let receipt_source = source_device_id.to_string();
    let receipt_batch = manifest.batch_id.as_hex();
    let receipt = tokio::task::spawn_blocking(move || {
        receipt_database
            .blocking_lock()
            .received_file_batch_receipt(&receipt_source, &receipt_batch)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())??;
    let durable_complete = match receipt {
        Some((stored_hash, _status)) if stored_hash != manifest_hash => {
            return Ok(BatchAdmission::Rejected(
                "Batch ID was reused with a different manifest".to_string(),
            ));
        }
        Some((_, status)) => status == "complete",
        None => false,
    };
    if !already_active && !durable_complete {
        // Reserve only the bytes still to be written: the `.part` prefixes on disk
        // are already counted in storage usage, and `pending_bytes` covers the
        // remaining bytes of other admitted batches.
        let reservation_database = Arc::clone(database);
        let reservation_manifest = manifest.clone();
        let reservation_hostname = peer_info.hostname.clone();
        let reservation_source = source_device_id.to_string();
        // The admission guard remains held across the blocking job so two batches
        // cannot both reserve against the same physical baseline.
        let preflight = tokio::task::spawn_blocking(move || {
            let remaining = sync::SyncEngine::file_batch_remaining_bytes(
                &reservation_manifest,
                &reservation_hostname,
                &reservation_source,
                &db::get_incoming_dir(),
            )
            .saturating_add(pending_bytes);
            let commit_bytes = reservation_manifest
                .total_bytes
                .saturating_add(pending_commit_bytes);
            reservation_database
                .blocking_lock()
                .reserve_for_file_batch(remaining, commit_bytes)
                .map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())?;
        if let Err(error) = preflight {
            return Ok(BatchAdmission::Rejected(error));
        }
    }
    let outcome = if durable_complete {
        sync_engine
            .lock()
            .await
            .remember_completed_file_batch(manifest.clone(), peer_info.hostname.clone())
    } else {
        sync::SyncEngine::begin_file_batch_shared(
            sync_engine,
            manifest.clone(),
            peer_info.hostname.clone(),
            source_device_id.to_string(),
            db::get_incoming_dir(),
            receive_epoch,
        )
        .await
    };
    match outcome {
        Ok(()) => Ok(BatchAdmission::Admitted),
        Err(error) => Ok(BatchAdmission::Rejected(error)),
    }
}

fn admit_peer_frame(
    hostname: &str,
    command: Command,
    payload_length: usize,
) -> Result<(), ProtocolError> {
    match command {
        Command::ImageChunk | Command::CompositeChunk | Command::ArchiveUpdateChunk => {
            tailsync_core::peer::rate_limit::check_peer_chunk_bytes(hostname, payload_length)
                .map_err(ProtocolError::AdmissionRejected)
        }
        Command::CompositePayload | Command::ArchiveUpdatePayload
            if payload_length > 512 * 1024 =>
        {
            Err(ProtocolError::AdmissionRejected(
                "Direct composite event exceeds limit".into(),
            ))
        }
        Command::CompositePayload
        | Command::ArchiveUpdatePayload
        | Command::TextPayload
        | Command::ImagePayload
        | Command::ClipboardOffer
        | Command::FileBatchStart => check_peer_event_budget(hostname, payload_length)
            .map_err(ProtocolError::AdmissionRejected),
        Command::FileChunk if payload_length < crate::protocol::MIN_FILE_CHUNK_PAYLOAD_SIZE => Err(
            ProtocolError::AdmissionRejected("empty file chunk is not valid".to_string()),
        ),
        _ => Ok(()),
    }
}

async fn admit_peer_frame_with_arrival(
    hostname: &str,
    command: Command,
    payload_length: usize,
    engine: &Arc<Mutex<sync::SyncEngine>>,
    arrival: &mut Option<(u64, Option<i64>)>,
) -> Result<(), ProtocolError> {
    admit_peer_frame(hostname, command, payload_length)?;
    if matches!(command, Command::CompositePayload | Command::CompositeChunk) && arrival.is_none() {
        // Snapshot at the authenticated header, not before an idle socket wait
        // and not after the whole body. Retain it if a partial read is resumed.
        let engine = engine.lock().await;
        *arrival = Some((engine.clipboard_generation(), engine.clipboard_revision()));
    }
    Ok(())
}

async fn handle_accepted_connection_inner(
    accepted: secure::AcceptedConnection,
    source: InboundSource,
    sync_engine: Arc<Mutex<sync::SyncEngine>>,
    database: Arc<Mutex<db::HistoryDB>>,
    settings: Arc<Mutex<crypto::Settings>>,
    pairing: Option<Arc<PairingManager>>,
    remote_invite: Option<tailsync_core::pairing::InviteClaim>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let purpose = accepted.purpose;
    let handshake_hash = accepted.handshake_hash;
    let mut stream = accepted.connection;
    let session_id = stream.session_id().to_string();
    let peer_info = accepted.peer_identity;
    let peer_public_key = accepted.remote_public_key;
    let source_device_id = secure::fingerprint(&peer_public_key);
    let peer_addr = source.description();
    let source_address = source.address();
    let source_interface = source.interface()?;

    if purpose == secure::HandshakePurpose::Pairing {
        return crate::pairing::install_pairing_session_with_invite(
            pairing.as_ref(),
            stream,
            peer_info.hostname,
            peer_public_key,
            handshake_hash,
            source_address,
            source_interface.as_str().to_string(),
            remote_invite,
        )
        .await
        .map_err(Into::into);
    }

    let mode = {
        let mut settings = settings.lock().await;
        if !peer_is_allowed(&settings, &peer_info.hostname, &peer_public_key, &source) {
            drop(settings);
            secure::write_error(&mut stream, "Peer is not paired or is disabled").await?;
            return Ok(());
        }
        if let Err(error) = settings.remember_peer_address(
            &peer_info.hostname,
            source_interface.as_str(),
            &source_address,
        ) {
            warn!(
                "Could not remember address for {}: {error}",
                peer_info.hostname
            );
        }
        if source_interface != ConnectionInterface::Iroh {
            if let Some(endpoint_id) = &peer_info.iroh_endpoint_id {
                if let Err(error) =
                    settings.remember_peer_address(&peer_info.hostname, "iroh", endpoint_id)
                {
                    warn!(
                        "Could not remember Iroh endpoint for {}: {error}",
                        peer_info.hostname
                    );
                }
            }
        }
        if source_interface != ConnectionInterface::Lan {
            if let Some(hints) = stream.remote_lan_ips() {
                super::record_peer_lan_update(&settings, &peer_info.hostname, hints);
            }
        }
        settings.connection_mode.clone()
    };
    if source_interface == ConnectionInterface::Iroh {
        super::iroh::remember_rtt_capability(&source_address);
    }
    info!(
        "Authenticated peer {} ({}) connected as {} [{}]",
        peer_addr, peer_info.tailscale_ip, peer_info.hostname, source_device_id
    );
    let exchanges_lan_hints =
        source_interface != ConnectionInterface::Lan && stream.remote_lan_ips().is_some();
    if exchanges_lan_hints {
        secure::write_ready_with_lan_ips(&mut stream, &local_lan_ips_for_mode(&mode)).await?;
    } else {
        secure::write_ready(&mut stream).await?;
    }
    // Dedicated audio control is classified before touching clipboard/file receive epochs.
    // Its lifetime must never suspend or supersede a sync session for the same device.
    let mut composite_arrival = None;
    let first_result = timeout(Duration::from_secs(30), async {
        loop {
            match stream
                .read_frame_with_async_admission(|command, length| {
                    admit_peer_frame_with_arrival(
                        &peer_info.hostname,
                        command,
                        length,
                        &sync_engine,
                        &mut composite_arrival,
                    )
                })
                .await
            {
                Err(ProtocolError::IncompleteFrame { .. }) => continue,
                result => break result,
            }
        }
    })
    .await;
    let first = match first_result {
        Ok(Ok(first)) => first,
        // A peer may close an idle authenticated connection without sending content.
        _ => return Ok(()),
    };
    if first.command == Command::AudioControl {
        if let Err(error) = crate::audio::incoming(
            &mut stream,
            first,
            source.clone(),
            peer_info.hostname.clone(),
            peer_public_key,
            settings,
        )
        .await
        {
            let _ = secure::write_error(&mut stream, &error.to_string()).await;
        }
        return Ok(());
    }
    let mut initial_frame = Some(first);
    let _active_guard =
        register_active_session(&peer_info.hostname, source_interface, &source_address, 0);
    sync_engine
        .lock()
        .await
        .set_peer_device_identity(&peer_info.hostname, source_device_id.clone());
    let mut file_session = None;

    // ── Receive loop ─────────────────────────────────────────────
    let mut last_activity = tokio::time::Instant::now();
    let mut last_reliable_sequence = None;
    // Admission is keyed on the authenticated public-key fingerprint, not on the
    // connection or the peer's display name (repair plan §4 R2-04).
    let authenticated_peer_digest = *blake3::hash(&peer_public_key).as_bytes();
    let mut composite_assembler = Some(tailsync_core::composite::chunks::CompositeAssembler::new(
        authenticated_peer_digest,
    ));
    let mut archive_assembler = Some(
        tailsync_core::composite::chunks::CompositeAssembler::archive(authenticated_peer_digest),
    );
    let mut image_assembler = tailsync_core::image_chunks::ImageAssembler::default();
    let mut image_chunks_enabled = stream.negotiated_capabilities().image_compressed_chunks;

    loop {
        if let Some(assembler) = composite_assembler.as_mut() {
            assembler.expire();
        }
        if let Some(assembler) = archive_assembler.as_mut() {
            assembler.expire();
        }
        let frame = if let Some(first) = initial_frame.take() {
            first
        } else {
            match timeout(
                CONNECTION_TIMEOUT,
                stream.read_frame_with_async_admission(|command, length| {
                    admit_peer_frame_with_arrival(
                        &peer_info.hostname,
                        command,
                        length,
                        &sync_engine,
                        &mut composite_arrival,
                    )
                }),
            )
            .await
            {
                Ok(Ok(f)) => f,
                Ok(Err(ProtocolError::IncompleteFrame { .. })) => continue,
                Ok(Err(e)) => {
                    warn!("Inbound peer protocol error: {e}");
                    debug!("Protocol error address: {peer_addr}");
                    break;
                }
                Err(_) => {
                    if last_activity.elapsed() > IDLE_TIMEOUT {
                        debug!("Connection {} idle timeout", peer_addr);
                        break;
                    }
                    continue;
                }
            }
        };

        let frame_arrival = composite_arrival.take();
        last_activity = tokio::time::Instant::now();

        let still_authorized = {
            let settings = settings.lock().await;
            peer_is_allowed(&settings, &peer_info.hostname, &peer_public_key, &source)
        };
        if !still_authorized {
            secure::write_error(&mut stream, "Peer authorization was revoked").await?;
            break;
        }

        let receive_epoch = if matches!(
            frame.command,
            Command::FileBatchStart | Command::FileMeta | Command::FileChunk
        ) {
            if let Some((epoch, _)) = &file_session {
                *epoch
            } else {
                let epoch = sync_engine
                    .lock()
                    .await
                    .start_receive_session(&peer_info.hostname);
                file_session = Some((
                    epoch,
                    sync::ReceiveSuspendGuard::new(
                        sync_engine.clone(),
                        peer_info.hostname.clone(),
                        epoch,
                    ),
                ));
                epoch
            }
        } else {
            0
        };

        match frame.command {
            Command::Heartbeat => {
                let mode = {
                    let settings = settings.lock().await;
                    if !peer_is_allowed(&settings, &peer_info.hostname, &peer_public_key, &source)
                        || (stream.negotiated_capabilities().lazy_clipboard
                            && stream.advertised_lazy_receive_disabled()
                                == (secure::native_lazy_receive_supported()
                                    && settings.lazy_clipboard_enabled))
                    {
                        break;
                    }
                    exchanges_lan_hints
                        .then(|| secure::decode_lan_hint_payload(&frame.payload))
                        .flatten()
                        .map(|hints| {
                            super::record_peer_lan_update(&settings, &peer_info.hostname, &hints);
                            settings.connection_mode.clone()
                        })
                };
                let payload = mode.map_or_else(
                    || Ok(Vec::new()),
                    |mode| secure::encode_lan_hint_payload(&local_lan_ips_for_mode(&mode)),
                )?;
                let ack = Frame::try_new(Command::HeartbeatAck, 0, frame.sequence, payload)?;
                stream.write_frame(&ack).await?;
            }
            Command::TextPayload => {
                if let Err(error) = process_reliable_event(
                    &mut stream,
                    &frame,
                    &peer_info.hostname,
                    &sync_engine,
                    &database,
                    &mut last_reliable_sequence,
                    crate::api::bump_clipboard_version,
                )
                .await
                {
                    if error.is_retryable() {
                        warn!("Temporarily unable to apply text event from remote peer: {error}");
                        debug!("Transient text event failure address: {peer_addr}");
                        continue;
                    }
                    warn!("Rejected text event from remote peer: {error}");
                    debug!("Rejected text event address: {peer_addr}");
                    secure::write_error(&mut stream, &error.to_string()).await?;
                }
            }
            Command::ImagePayload => {
                if let Err(error) = process_reliable_event(
                    &mut stream,
                    &frame,
                    &peer_info.hostname,
                    &sync_engine,
                    &database,
                    &mut last_reliable_sequence,
                    crate::api::bump_clipboard_version,
                )
                .await
                {
                    if error.is_retryable() {
                        warn!("Temporarily unable to apply image event from remote peer: {error}");
                        debug!("Transient image event failure address: {peer_addr}");
                        continue;
                    }
                    warn!("Rejected image event from remote peer: {error}");
                    debug!("Rejected image event address: {peer_addr}");
                    secure::write_error(&mut stream, &error.to_string()).await?;
                }
            }
            Command::ImageChunk => {
                if !image_chunks_enabled {
                    secure::write_image_chunk_error(&mut stream).await?;
                    continue;
                }
                if frame.payload.get(28..30) == Some(&[0, 0]) {
                    if let Err(error) = check_peer_event_budget(&peer_info.hostname, 0) {
                        secure::write_error(&mut stream, &error).await?;
                        continue;
                    }
                }
                match image_assembler.accept(&frame.payload) {
                    Ok((message_id, None)) => {
                        let ack = Frame::try_new(
                            Command::EventAck,
                            0,
                            frame.sequence,
                            message_id.ack_payload(),
                        )?;
                        stream.write_frame(&ack).await?;
                    }
                    Ok((_, Some(envelope))) => {
                        let image_frame = Frame::try_new(
                            Command::ImagePayload,
                            0,
                            frame.sequence,
                            envelope.encode(),
                        )?;
                        if let Err(error) = process_reliable_event(
                            &mut stream,
                            &image_frame,
                            &peer_info.hostname,
                            &sync_engine,
                            &database,
                            &mut last_reliable_sequence,
                            crate::api::bump_clipboard_version,
                        )
                        .await
                        {
                            if error.is_retryable() {
                                warn!("Temporarily unable to apply compressed image: {error}");
                            } else {
                                secure::write_error(&mut stream, &error.to_string()).await?;
                            }
                        }
                    }
                    Err(error) => {
                        warn!("Disabling compressed image chunks for this session: {error}");
                        image_chunks_enabled = false;
                        secure::write_image_chunk_error(&mut stream).await?;
                    }
                }
            }
            Command::ArchiveUpdatePayload | Command::ArchiveUpdateChunk => {
                use tailsync_core::protocol::composite::{AckResult, CompositeAck};
                let sequence = frame.sequence;
                let complete = if frame.command == Command::ArchiveUpdateChunk {
                    let metadata =
                        tailsync_core::composite::chunks::inspect_archive(&frame.payload)?;
                    if metadata.index == 0 {
                        check_peer_event_budget(&peer_info.hostname, 0)?;
                    }
                    let mut assembler = archive_assembler
                        .take()
                        .expect("Archive assembler is restored after every chunk");
                    let payload = frame.payload;
                    let (assembler, result) = tokio::task::spawn_blocking(move || {
                        let result = assembler.accept_with_revision(&payload, 0, None);
                        (assembler, result)
                    })
                    .await?;
                    archive_assembler = Some(assembler);
                    match result {
                        Ok(accepted) => match accepted.complete {
                            Some((envelope, _, _)) => {
                                Some((envelope, metadata.index, accepted.budget))
                            }
                            None => {
                                let ack = CompositeAck {
                                    message_id: metadata.message_id,
                                    digest: metadata.digest,
                                    chunk_index: metadata.index,
                                    result: AckResult::Chunk,
                                };
                                stream
                                    .write_frame(&Frame::try_new(
                                        Command::ArchiveUpdateAck,
                                        0,
                                        sequence,
                                        ack.encode(),
                                    )?)
                                    .await?;
                                None
                            }
                        },
                        Err(error) => {
                            secure::write_error(&mut stream, &error.to_string()).await?;
                            None
                        }
                    }
                } else {
                    Some((
                        crate::protocol::EventEnvelope::decode(&frame.payload)?,
                        u16::MAX,
                        None,
                    ))
                };
                if let Some((envelope, index, budget)) = complete {
                    let _budget = budget;
                    if last_reliable_sequence.is_some_and(|last| sequence <= last) {
                        secure::write_error(&mut stream, "Archive sequence is out of order")
                            .await?;
                        continue;
                    }
                    let authorization_settings = settings.clone();
                    let authorization_hostname = peer_info.hostname.clone();
                    let authorization_key = peer_public_key.clone();
                    let authorization_source = source.clone();
                    let authorized = Arc::new(move || {
                        let settings = authorization_settings.blocking_lock();
                        settings.sync_enabled
                            && peer_is_allowed(
                                &settings,
                                &authorization_hostname,
                                &authorization_key,
                                &authorization_source,
                            )
                    });
                    match tailsync_core::peer::archive_receiver::receive(
                        envelope,
                        source_device_id.clone(),
                        authenticated_peer_digest,
                        index,
                        database.clone(),
                        authorized,
                        Arc::new(crate::api::bump_clipboard_version),
                    )
                    .await
                    {
                        Ok(ack) => {
                            stream
                                .write_frame(&Frame::try_new(
                                    Command::ArchiveUpdateAck,
                                    0,
                                    sequence,
                                    ack.encode(),
                                )?)
                                .await?;
                            last_reliable_sequence = Some(sequence);
                        }
                        Err(error) => secure::write_error(&mut stream, &error).await?,
                    }
                }
            }
            Command::CompositePayload | Command::CompositeChunk => {
                let composite_arrival =
                    frame_arrival.expect("composite frame was admitted with arrival context");
                use tailsync_core::protocol::composite::{AckResult, CompositeAck};
                let sequence = frame.sequence;
                let complete = if frame.command == Command::CompositeChunk {
                    let metadata = tailsync_core::composite::chunks::inspect(&frame.payload)?;
                    if metadata.index == 0 {
                        check_peer_event_budget(&peer_info.hostname, 0)?;
                    }
                    let mut assembler = composite_assembler
                        .take()
                        .expect("the assembler is restored after every chunk");
                    let payload = frame.payload;
                    let (assembler, result) = tokio::task::spawn_blocking(move || {
                        let result = assembler.accept_with_revision(
                            &payload,
                            composite_arrival.0,
                            composite_arrival.1,
                        );
                        (assembler, result)
                    })
                    .await?;
                    composite_assembler = Some(assembler);
                    match result {
                        Ok(accepted) => match accepted.complete {
                            Some((envelope, generation, revision)) => Some((
                                envelope,
                                generation,
                                revision,
                                metadata.index,
                                accepted.validated,
                                accepted.budget,
                            )),
                            None => {
                                let ack = CompositeAck {
                                    message_id: metadata.message_id,
                                    digest: metadata.digest,
                                    chunk_index: metadata.index,
                                    result: AckResult::Chunk,
                                };
                                stream
                                    .write_frame(&Frame::try_new(
                                        Command::CompositeAck,
                                        0,
                                        sequence,
                                        ack.encode(),
                                    )?)
                                    .await?;
                                None
                            }
                        },
                        Err(error) => {
                            secure::write_error(&mut stream, &error.to_string()).await?;
                            None
                        }
                    }
                } else {
                    Some((
                        crate::protocol::EventEnvelope::decode(&frame.payload)?,
                        composite_arrival.0,
                        composite_arrival.1,
                        u16::MAX,
                        None,
                        None,
                    ))
                };
                if let Some((envelope, generation, revision, index, validated, budget)) = complete {
                    if last_reliable_sequence.is_some_and(|last| sequence <= last) {
                        secure::write_error(&mut stream, "Composite sequence is out of order")
                            .await?;
                        continue;
                    }
                    let authorization_settings = settings.clone();
                    let authorization_hostname = peer_info.hostname.clone();
                    let authorization_key = peer_public_key.clone();
                    let authorization_source = source.clone();
                    let authorized = Arc::new(move || {
                        peer_is_allowed(
                            &authorization_settings.blocking_lock(),
                            &authorization_hostname,
                            &authorization_key,
                            &authorization_source,
                        )
                    });
                    match tailsync_core::peer::composite_receiver::receive_assembled(
                        envelope,
                        source_device_id.clone(),
                        peer_info.hostname.clone(),
                        authenticated_peer_digest,
                        generation,
                        revision,
                        index,
                        sync_engine.clone(),
                        database.clone(),
                        authorized,
                        validated,
                        budget,
                    )
                    .await
                    {
                        Ok(ack) => {
                            tailsync_core::sync_warning::record_composite_result(
                                &peer_info.hostname,
                                ack.result,
                            );
                            last_reliable_sequence = Some(sequence);
                            crate::api::bump_clipboard_version();
                            stream
                                .write_frame(&Frame::try_new(
                                    Command::CompositeAck,
                                    0,
                                    sequence,
                                    ack.encode(),
                                )?)
                                .await?;
                        }
                        Err(error) => {
                            warn!("Composite receive could not complete: {error}");
                            break;
                        }
                    }
                }
            }
            Command::ClipboardOffer => {
                use tailsync_core::protocol::lazy::{
                    ClipboardOffer, ClipboardOfferAck, LazyOfferAckStatus, LazyOfferKind,
                };
                if !stream.negotiated_capabilities().lazy_clipboard {
                    secure::write_error(&mut stream, "Lazy clipboard was not negotiated").await?;
                    continue;
                }
                let offer = match ClipboardOffer::decode(&frame.payload) {
                    Ok(offer) => offer,
                    Err(error) => {
                        secure::write_error(&mut stream, &error.to_string()).await?;
                        continue;
                    }
                };
                let now_ms = crate::protocol::unix_timestamp_ms();
                if let Err(error) = offer.validate_timestamp(now_ms) {
                    secure::write_error(&mut stream, &error.to_string()).await?;
                    continue;
                }
                let status = if offer.kind == LazyOfferKind::FileBatch {
                    LazyOfferAckStatus::Rejected
                } else {
                    let expected_revision = sync_engine.lock().await.clipboard_revision();
                    let operation_key = operation_lock::OperationKey::new(
                        &source_device_id,
                        offer.offer_id.as_hex(),
                    );
                    let operation = match operation_lock::global()
                        .acquire_with_timeout(operation_key, sync::lazy::LAZY_INFLIGHT_WAIT_TIMEOUT)
                        .await
                    {
                        Ok(guard) => Arc::new(guard),
                        Err(error) => {
                            secure::write_error(&mut stream, &error).await?;
                            continue;
                        }
                    };
                    let mut attempts = 0usize;
                    let arrival_outcome = loop {
                        let durable_receipt =
                            match tailsync_core::peer::effect_journal::lookup_durable_receipt_status(
                                source_device_id.clone(),
                                offer.offer_id,
                            )
                            .await
                            {
                                Ok(status) => status,
                                Err(error) => {
                                    break Err(format!(
                                        "{}lazy clipboard receipt lookup failed: {error}",
                                        crate::protocol::TEMPORARY_PRESSURE_MARKER
                                    ));
                                }
                            };
                        let (engine_seen, lazy_mgr) = {
                            let engine = sync_engine.lock().await;
                            (
                                engine.has_seen_message(&source_device_id, offer.offer_id),
                                engine.lazy_clipboard(),
                            )
                        };
                        match lazy_mgr.evaluate_offer_arrival(
                            &source_device_id,
                            offer.offer_id,
                            engine_seen,
                            durable_receipt,
                        ) {
                            sync::lazy::LazyOfferArrivalDisposition::AlreadySettled(prior) => {
                                // Already reached a terminal outcome on either lazy or eager
                                // paths (including across restarts via EffectJournal): return
                                // that terminal ACK idempotently without re-registering on the
                                // OS clipboard or overwriting a newer local user copy.
                                break Ok(Some(prior));
                            }
                            sync::lazy::LazyOfferArrivalDisposition::DurableInFlightOrUnresolved => {
                                break Ok(Some(LazyOfferAckStatus::Rejected));
                            }
                            sync::lazy::LazyOfferArrivalDisposition::InFlight {
                                watcher, ..
                            } => {
                                attempts += 1;
                                if attempts > 2
                                    || sync::lazy::wait_for_inflight(
                                        watcher,
                                        sync::lazy::LAZY_INFLIGHT_WAIT_TIMEOUT,
                                    )
                                    .await
                                    .is_none()
                                {
                                    break Err(format!(
                                        "{}lazy clipboard transition already in progress",
                                        crate::protocol::TEMPORARY_PRESSURE_MARKER
                                    ));
                                }
                            }
                            sync::lazy::LazyOfferArrivalDisposition::Proceed => break Ok(None),
                        }
                    };
                    let arrival_outcome = match arrival_outcome {
                        Ok(outcome) => outcome,
                        Err(error) => {
                            drop(operation);
                            secure::write_error(&mut stream, &error).await?;
                            continue;
                        }
                    };
                    let (sync_enabled, lazy_enabled, authorized) = {
                        let settings = settings.lock().await;
                        (
                            settings.sync_enabled,
                            settings.lazy_clipboard_enabled,
                            peer_is_allowed(
                                &settings,
                                &peer_info.hostname,
                                &peer_public_key,
                                &source,
                            ),
                        )
                    };
                    if !authorized {
                        drop(operation);
                        secure::write_error(&mut stream, "Peer authorization was revoked").await?;
                        break;
                    }
                    if !sync_enabled {
                        drop(operation);
                        secure::write_error(
                            &mut stream,
                            &format!(
                                "{}clipboard synchronization is paused",
                                crate::protocol::TEMPORARY_PRESSURE_MARKER
                            ),
                        )
                        .await?;
                        continue;
                    }
                    let composite_admitted = if offer.kind == LazyOfferKind::Composite {
                        stream.negotiated_capabilities().composite_clipboard
                            && tailsync_core::secure::composite_serviceable()
                            && database.lock().await.has_composite_schema()
                    } else {
                        true
                    };
                    if let Some(decided) = arrival_outcome {
                        decided
                    } else if !lazy_enabled
                        || !composite_admitted
                        || expected_revision.is_none()
                        || sync::lazy::effective_remaining_ttl_ms(
                            &offer,
                            crate::protocol::unix_timestamp_ms(),
                        )
                        .is_none()
                    {
                        LazyOfferAckStatus::Rejected
                    } else {
                        match crate::lazy_clipboard::register_remote_offer(
                            offer.clone(),
                            peer_info.hostname.clone(),
                            source_device_id.clone(),
                            expected_revision,
                            operation.clone(),
                        )
                        .await
                        {
                            Ok(status) => {
                                if status == LazyOfferAckStatus::Accepted {
                                    crate::api::push_arrival_notification(
                                        tailsync_core::notifications::ClipboardArrival {
                                            source_id: source_device_id.clone(),
                                            source_name: peer_info.hostname.clone(),
                                            event_id: offer.offer_id.as_hex(),
                                            kind: "lazy".into(),
                                            count: 1,
                                            entry_id: None,
                                        },
                                    );
                                }
                                status
                            }
                            Err(error)
                                if tailsync_core::peer::delivery::peer_error_is_temporary(
                                    &error,
                                ) =>
                            {
                                drop(operation);
                                secure::write_error(&mut stream, &error).await?;
                                continue;
                            }
                            Err(error) => {
                                warn!("Could not register remote lazy offer: {error}");
                                LazyOfferAckStatus::Rejected
                            }
                        }
                    }
                };
                let ack = ClipboardOfferAck {
                    offer_id: offer.offer_id,
                    status,
                };
                stream
                    .write_frame(&Frame::try_new(
                        Command::ClipboardOfferAck,
                        0,
                        frame.sequence,
                        ack.encode(),
                    )?)
                    .await?;
            }
            Command::ClipboardFetchReq => {
                use tailsync_core::protocol::lazy::{
                    ClipboardFetchChunk, ClipboardFetchComplete, ClipboardFetchReject,
                    ClipboardFetchReq, LazyFetchRejectReason, LAZY_FETCH_CHUNK_SIZE,
                };
                if !stream.negotiated_capabilities().lazy_clipboard {
                    secure::write_error(&mut stream, "Lazy clipboard was not negotiated").await?;
                    continue;
                }
                let req = match ClipboardFetchReq::decode(&frame.payload) {
                    Ok(req) => req,
                    Err(error) => {
                        secure::write_error(&mut stream, &error.to_string()).await?;
                        continue;
                    }
                };
                timeout(sync::lazy::LAZY_PASTE_FETCH_DEADLINE, async {
                    let offers = sync_engine.lock().await.lazy_offers();
                    match offers.lookup_for_peer(req.offer_id, authenticated_peer_digest) {
                        Err(reason) => {
                            let reject = ClipboardFetchReject::new(
                                req.offer_id,
                                reason,
                                "Requested clipboard offer is no longer available",
                            );
                            stream
                                .write_frame(&Frame::try_new(
                                    Command::ClipboardFetchReject,
                                    0,
                                    frame.sequence,
                                    reject.encode()?,
                                )?)
                                .await?;
                        }
                        Ok((offer, sync::lazy::LazyOfferSource::DiskEvent { payload, .. })) => {
                            match sync::lazy::LazyOfferSource::read_disk_content(payload).await {
                                Ok((bytes, _lease)) => {
                                    let mut seq = frame.sequence;
                                    let mut offset = 0u64;
                                    for part in bytes.chunks(LAZY_FETCH_CHUNK_SIZE) {
                                        let chunk = ClipboardFetchChunk {
                                            offer_id: offer.offer_id,
                                            file_index: 0,
                                            offset,
                                            data: part.to_vec(),
                                        };
                                        let encoded = chunk.encode()?;
                                        stream
                                            .write_frame(&Frame::try_new(
                                                Command::ClipboardFetchChunk,
                                                0,
                                                seq,
                                                encoded,
                                            )?)
                                            .await?;
                                        offset += part.len() as u64;
                                        seq = seq.wrapping_add(1);
                                    }
                                    let done = ClipboardFetchComplete {
                                        offer_id: offer.offer_id,
                                        total_bytes: offer.total_bytes,
                                        content_digest: offer.content_digest,
                                    };
                                    stream
                                        .write_frame(&Frame::try_new(
                                            Command::ClipboardFetchComplete,
                                            0,
                                            seq,
                                            done.encode(),
                                        )?)
                                        .await?;
                                }
                                Err(error) => {
                                    let reject = ClipboardFetchReject::new(
                                        req.offer_id,
                                        LazyFetchRejectReason::TemporaryPressure,
                                        error,
                                    );
                                    stream
                                        .write_frame(&Frame::try_new(
                                            Command::ClipboardFetchReject,
                                            0,
                                            frame.sequence,
                                            reject.encode()?,
                                        )?)
                                        .await?;
                                }
                            }
                        }
                        Ok((offer, sync::lazy::LazyOfferSource::Files(prepared_files))) => {
                            let mut seq = frame.sequence;
                            let mut failed_reason: Option<(LazyFetchRejectReason, String)> = None;
                            for (idx, prepared) in prepared_files.iter().enumerate() {
                                if let Err(error) = sync::revalidate_prepared_file(prepared) {
                                    failed_reason = Some((
                                        LazyFetchRejectReason::SourceChanged,
                                        error.to_string(),
                                    ));
                                    break;
                                }
                                let mut file = match tokio::fs::File::open(&prepared.path).await {
                                    Ok(f) => f,
                                    Err(error) => {
                                        failed_reason = Some((
                                            LazyFetchRejectReason::SourceChanged,
                                            format!("Could not open source file: {error}"),
                                        ));
                                        break;
                                    }
                                };
                                let mut buf = vec![0u8; LAZY_FETCH_CHUNK_SIZE];
                                let mut offset = 0u64;
                                loop {
                                    match file.read(&mut buf).await {
                                        Ok(0) => break,
                                        Ok(n) => {
                                            let chunk = ClipboardFetchChunk {
                                                offer_id: offer.offer_id,
                                                file_index: idx as u32,
                                                offset,
                                                data: buf[..n].to_vec(),
                                            };
                                            let encoded = chunk.encode()?;
                                            stream
                                                .write_frame(&Frame::try_new(
                                                    Command::ClipboardFetchChunk,
                                                    0,
                                                    seq,
                                                    encoded,
                                                )?)
                                                .await?;
                                            offset += n as u64;
                                            seq = seq.wrapping_add(1);
                                        }
                                        Err(error) => {
                                            failed_reason = Some((
                                                LazyFetchRejectReason::SourceChanged,
                                                format!("Source file read error: {error}"),
                                            ));
                                            break;
                                        }
                                    }
                                }
                                if failed_reason.is_some() {
                                    break;
                                }
                            }
                            if let Some((reason, detail)) = failed_reason {
                                let reject =
                                    ClipboardFetchReject::new(req.offer_id, reason, detail);
                                stream
                                    .write_frame(&Frame::try_new(
                                        Command::ClipboardFetchReject,
                                        0,
                                        seq,
                                        reject.encode()?,
                                    )?)
                                    .await?;
                            } else {
                                let done = ClipboardFetchComplete {
                                    offer_id: offer.offer_id,
                                    total_bytes: offer.total_bytes,
                                    content_digest: offer.content_digest,
                                };
                                stream
                                    .write_frame(&Frame::try_new(
                                        Command::ClipboardFetchComplete,
                                        0,
                                        seq,
                                        done.encode(),
                                    )?)
                                    .await?;
                            }
                        }
                    }
                    Ok::<(), Box<dyn std::error::Error + Send + Sync>>(())
                })
                .await
                .map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "Lazy clipboard fetch response timed out",
                    )
                })??;
            }
            Command::FileBatchStart => {
                let manifest: sync::FileBatchManifest = serde_json::from_slice(&frame.payload)?;
                tracing::info!(
                    session_id = %session_id,
                    peer = %peer_info.hostname,
                    peer_fingerprint = %source_device_id,
                    batch_id = %manifest.batch_id.as_hex(),
                    sequence = frame.sequence,
                    "file batch start received"
                );
                let admission = admit_incoming_file_batch(
                    &manifest,
                    &peer_info,
                    &source_device_id,
                    &sync_engine,
                    &database,
                    receive_epoch,
                )
                .await;
                let result: Result<(), String> = match admission {
                    Ok(BatchAdmission::Admitted) => Ok(()),
                    Ok(BatchAdmission::Rejected(error)) => Err(error),
                    // A protocol or storage failure aborts the session, matching
                    // the `?` behaviour of the block this replaced.
                    Err(error) => return Err(error.into()),
                };
                if let Err(error) = &result {
                    sync_engine
                        .lock()
                        .await
                        .notify_file_batch_failed(Some(manifest.batch_id), error);
                }
                let response = match result {
                    Ok(()) => Frame::try_new(
                        Command::FileBatchAccept,
                        0,
                        frame.sequence,
                        manifest.batch_id.0.to_vec(),
                    )?,
                    Err(error) => Frame::try_new(
                        Command::FileBatchReject,
                        0,
                        frame.sequence,
                        error.into_bytes(),
                    )?,
                };
                stream.write_frame(&response).await?;
            }
            Command::FileBatchComplete => {
                let bytes: [u8; 16] = frame
                    .payload
                    .as_slice()
                    .try_into()
                    .map_err(|_| "Invalid file batch completion ID")?;
                let batch_id = TransferId(bytes);
                tracing::info!(
                    session_id = %session_id,
                    peer = %peer_info.hostname,
                    peer_fingerprint = %source_device_id,
                    batch_id = %batch_id.as_hex(),
                    sequence = frame.sequence,
                    "file batch completion received"
                );
                let result = sync::SyncEngine::finish_file_batch_shared(
                    &sync_engine,
                    &peer_info.hostname,
                    batch_id,
                )
                .await;
                if let Err(error) = &result {
                    sync_engine
                        .lock()
                        .await
                        .notify_file_batch_failed(Some(batch_id), error);
                }
                let acknowledged = result.is_ok();
                let response = match result {
                    Ok(()) => Frame::try_new(
                        Command::FileBatchAccept,
                        0,
                        frame.sequence,
                        batch_id.0.to_vec(),
                    )?,
                    Err(error) => Frame::try_new(
                        Command::FileBatchReject,
                        0,
                        frame.sequence,
                        error.into_bytes(),
                    )?,
                };
                stream.write_frame(&response).await?;
                if acknowledged {
                    if let Err(error) = sync::SyncEngine::acknowledge_file_batch_shared(
                        &sync_engine,
                        &peer_info.hostname,
                        batch_id,
                        &db::get_incoming_dir(),
                    )
                    .await
                    {
                        warn!(
                            "File batch {batch_id:?} was acknowledged but cleanup remains pending: {error}"
                        );
                    }
                }
            }
            Command::FileBatchCancel => {
                let bytes: [u8; 16] = frame
                    .payload
                    .as_slice()
                    .try_into()
                    .map_err(|_| "Invalid file batch cancellation ID")?;
                let batch_id = TransferId(bytes);
                tracing::info!(
                    session_id = %session_id,
                    peer = %peer_info.hostname,
                    peer_fingerprint = %source_device_id,
                    batch_id = %batch_id.as_hex(),
                    sequence = frame.sequence,
                    "file batch cancellation received"
                );
                let was_receiving = sync::SyncEngine::cancel_file_batch_shared(
                    &sync_engine,
                    &peer_info.hostname,
                    batch_id,
                )
                .await;
                if !was_receiving {
                    crate::api::request_file_batch_cancel(&batch_id.as_hex());
                }
            }
            Command::FileMeta => {
                let mut meta: sync::FileMeta = serde_json::from_slice(&frame.payload)?;
                if let Err(error) = sync::validate_incoming_file_meta(&mut meta) {
                    let message = error.to_string();
                    secure::write_error(&mut stream, &message).await?;
                    continue;
                }
                let resumable = meta.transfer_id.is_some();
                tracing::info!(
                    session_id = %session_id,
                    peer = %peer_info.hostname,
                    peer_fingerprint = %source_device_id,
                    transfer_id = ?meta.transfer_id.map(|id| id.as_hex()),
                    batch_id = ?meta.batch.map(|batch| batch.batch_id.as_hex()),
                    sequence = frame.sequence,
                    size = meta.size,
                    resumable,
                    "file metadata received"
                );
                info!(
                    "Receiving file from {}: {} ({} bytes)",
                    peer_addr, meta.name, meta.size
                );
                let incoming_dir = db::get_incoming_dir();
                tailsync_core::private_fs::create_private_dir_all(&incoming_dir)?;
                let file_path =
                    incoming_dir.join(format!("{:016x}-{}", rand::random::<u64>(), meta.name));
                let meta_batch_id = meta.batch.map(|batch| batch.batch_id);
                let result = sync::SyncEngine::begin_file_receive_shared(
                    &sync_engine,
                    meta,
                    &file_path,
                    peer_info.hostname.clone(),
                    receive_epoch,
                )
                .await;
                let result = match result {
                    Ok(mut progress) => {
                        if let Some(pending) = progress.completed.take() {
                            sync::verify_and_commit_received_file(
                                &sync_engine,
                                &peer_info.hostname,
                                pending,
                            )
                            .await
                            .map(|()| progress)
                        } else {
                            Ok(progress)
                        }
                    }
                    Err(error) => Err(error),
                };
                match result {
                    Ok(progress) if resumable => {
                        let response = Frame::try_new(
                            Command::FileResume,
                            0,
                            frame.sequence,
                            FileOffset {
                                transfer_id: progress.transfer_id,
                                next_offset: progress.next_offset,
                            }
                            .encode(),
                        )?;
                        stream.write_frame(&response).await?;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        sync_engine
                            .lock()
                            .await
                            .notify_file_batch_failed(meta_batch_id, &error);
                        if let Some(batch_id) = meta_batch_id {
                            sync::SyncEngine::cancel_file_batch_shared(
                                &sync_engine,
                                &peer_info.hostname,
                                batch_id,
                            )
                            .await;
                        }
                        secure::write_error(&mut stream, &error).await?;
                    }
                }
            }
            Command::FileChunk => {
                if frame.payload.starts_with(b"FCH1") {
                    match FileChunkPayload::decode(&frame.payload) {
                        Ok(chunk) => {
                            tracing::debug!(
                                session_id = %session_id,
                                peer = %peer_info.hostname,
                                peer_fingerprint = %source_device_id,
                                transfer_id = %chunk.transfer_id.as_hex(),
                                offset = chunk.offset,
                                bytes = chunk.data.len(),
                                sequence = frame.sequence,
                                "file chunk received"
                            );
                            let expected_end = chunk.offset.saturating_add(chunk.data.len() as u64);
                            let chunk_batch_id = sync_engine
                                .lock()
                                .await
                                .batch_for_transfer(&peer_info.hostname, chunk.transfer_id);
                            let result = sync::SyncEngine::handle_resumable_file_chunk_shared(
                                &sync_engine,
                                &chunk,
                                peer_info.hostname.clone(),
                            )
                            .await;
                            let result = match result {
                                Ok(mut progress) => {
                                    if let Some(pending) = progress.completed.take() {
                                        sync::verify_and_commit_received_file(
                                            &sync_engine,
                                            &peer_info.hostname,
                                            pending,
                                        )
                                        .await
                                        .map(|()| progress)
                                        .map_err(sync::FileReceiveError::from)
                                    } else {
                                        Ok(progress)
                                    }
                                }
                                Err(error) => Err(error),
                            };
                            match result {
                                Ok(progress) => {
                                    let command = if progress.next_offset >= expected_end {
                                        Command::FileAck
                                    } else {
                                        Command::FileResume
                                    };
                                    let response = Frame::try_new(
                                        command,
                                        0,
                                        frame.sequence,
                                        FileOffset {
                                            transfer_id: chunk.transfer_id,
                                            next_offset: progress.next_offset,
                                        }
                                        .encode(),
                                    )?;
                                    tracing::debug!(
                                        session_id = %session_id,
                                        peer = %peer_info.hostname,
                                        peer_fingerprint = %source_device_id,
                                        transfer_id = %chunk.transfer_id.as_hex(),
                                        next_offset = progress.next_offset,
                                        sequence = frame.sequence,
                                        command = ?command,
                                        "file transfer acknowledgement sent"
                                    );
                                    stream.write_frame(&response).await?;
                                }
                                Err(error) if error.is_metadata_unavailable() => {
                                    let next_offset = sync::persisted_file_resume_offset(
                                        &peer_info.hostname,
                                        chunk.transfer_id,
                                        &db::get_incoming_dir(),
                                    )
                                    .unwrap_or(0);
                                    let response = Frame::try_new(
                                        Command::FileResume,
                                        0,
                                        frame.sequence,
                                        FileOffset {
                                            transfer_id: chunk.transfer_id,
                                            next_offset,
                                        }
                                        .encode(),
                                    )?;
                                    stream.write_frame(&response).await?;
                                }
                                Err(error) => {
                                    let error_message = error.to_string();
                                    sync_engine
                                        .lock()
                                        .await
                                        .notify_file_batch_failed(chunk_batch_id, &error_message);
                                    if let Some(batch_id) = chunk_batch_id {
                                        sync::SyncEngine::cancel_file_batch_shared(
                                            &sync_engine,
                                            &peer_info.hostname,
                                            batch_id,
                                        )
                                        .await;
                                    }
                                    secure::write_error(&mut stream, &error_message).await?;
                                }
                            }
                        }
                        Err(error) => {
                            secure::write_error(&mut stream, &error.to_string()).await?;
                            return Err(error.into());
                        }
                    }
                } else {
                    sync::SyncEngine::handle_file_chunk_shared(
                        &sync_engine,
                        &frame.payload,
                        peer_info.hostname.clone(),
                    )
                    .await;
                }
            }
            Command::CancelTransfer => {
                warn!("Transfer cancelled by remote peer");
                debug!("Transfer cancellation address: {peer_addr}");
                sync::SyncEngine::cancel_receive_shared(&sync_engine, &peer_info.hostname).await;
            }
            Command::PeerError => {
                let msg = String::from_utf8_lossy(&frame.payload);
                warn!("Remote peer error: {msg}");
                debug!("Remote error address: {peer_addr}");
            }
            _ => {
                debug!("Unhandled command {:?} from {}", frame.command, peer_addr);
            }
        }
    }

    debug!("Connection {peer_addr} closed");
    Ok(())
}

pub(super) use tailsync_core::peer::directory::source_matches_mode;

pub(super) fn local_peer_identity(mode: &str) -> secure::PeerIdentity {
    secure::set_audio_health(crate::audio::available());
    // Peer authentication is bound to the Noise static key and hostname. The
    // socket address is recorded separately, so handshakes must not block on
    // spawning `tailscale status` for every connection attempt.
    secure::PeerIdentity {
        hostname: lan::local_hostname(),
        tailscale_ip: String::new(),
        iroh_endpoint_id: tailsync_core::peer::types::ConnectionMode::parse(mode)
            .is_some_and(|mode| mode.allows(tailsync_core::peer::types::ConnectionInterface::Iroh))
            .then(iroh::local_endpoint_id)
            .flatten(),
    }
}

#[cfg(test)]
mod acceptance_tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn encrypted_heartbeat_replaces_and_withdraws_authenticated_lan_hints() {
        let hostname = "heartbeat-lan-fixture";
        let client_identity = DeviceIdentity::generate_for_test();
        let server_identity = DeviceIdentity::generate_for_test();
        let server_key = server_identity.public_key().to_vec();
        let mut fixture_settings = crypto::Settings {
            connection_mode: "auto".into(),
            ..Default::default()
        };
        fixture_settings
            .trusted_peer_keys
            .insert(hostname.into(), client_identity.public_key_base64());
        fixture_settings
            .trusted_peer_addresses
            .entry(hostname.into())
            .or_default()
            .insert("tailscale".into(), "100.64.0.42".into());
        let settings = Arc::new(Mutex::new(fixture_settings));
        let (client_io, server_io) = tokio::io::duplex(4096);
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let accepted = secure::accept(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "heartbeat-lan-server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("100.64.0.42:49153".parse().unwrap()),
                Arc::new(Mutex::new(sync::SyncEngine::new())),
                Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap())),
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });
        let first_address = std::net::Ipv4Addr::new(10, 250, 20, 1);
        let second_address = std::net::Ipv4Addr::new(10, 250, 20, 2);
        let mut client = secure::connect_with_advertised_capabilities_and_lan_ips(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: hostname.into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "heartbeat-lan-server",
            &server_key,
            secure::CapabilitySet::disabled(),
            Some(&[first_address.to_string()]),
        )
        .await
        .unwrap();
        assert!(client.remote_lan_ips().is_some());
        assert_eq!(lan::authenticated_lan_hints(hostname), [first_address]);

        for (sequence, addresses) in [(1, vec![second_address]), (2, vec![])] {
            let hints = addresses
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            let heartbeat = Frame::try_new(
                Command::Heartbeat,
                0,
                sequence,
                secure::encode_lan_hint_payload(&hints).unwrap(),
            )
            .unwrap();
            client.write_frame(&heartbeat).await.unwrap();
            let ack = timeout(Duration::from_secs(2), client.read_frame())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                (ack.command, ack.sequence),
                (Command::HeartbeatAck, sequence)
            );
            assert!(secure::decode_lan_hint_payload(&ack.payload).is_some());
            assert_eq!(lan::authenticated_lan_hints(hostname), addresses);
        }
        assert!(!settings.lock().await.trusted_peer_addresses[hostname].contains_key("lan"));
        client.shutdown().await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a second OS instance running the lazy_one_way_sender example"]
    async fn lazy_one_way_receiver_saves_eager_fallback_without_registering() {
        use tailsync_core::protocol::lazy::LazyOfferAckStatus;

        let root = std::env::var_os("TAILSYNC_DATA_DIR").expect("disposable receiver data path");
        let source_key = std::env::var("TAILSYNC_ONE_WAY_SOURCE_KEY").expect("fixture source key");
        let source_ip: IpAddr = std::env::var("TAILSYNC_ONE_WAY_SOURCE_IP")
            .expect("fixture source IP")
            .parse()
            .unwrap();
        let bind =
            std::env::var("TAILSYNC_ONE_WAY_BIND").expect("private receiver listener address");
        let source_host = "lazy-one-way-source";
        let use_native_advertisement =
            std::env::var_os("TAILSYNC_TEST_MACOS_LAZY_OPT_OUT").is_some();
        let (one_way_mode, source_interface) =
            if tailsync_core::peer::directory::is_tailscale_address(source_ip) {
                ("tailscale_only", "tailscale")
            } else {
                ("lan_only", "lan")
            };
        let capabilities = if use_native_advertisement {
            let advertised = secure::CapabilitySwitches {
                lazy_clipboard: true,
                ..Default::default()
            }
            .clipboard_advertisement(true);
            assert!(cfg!(target_os = "macos") && advertised.lazy_clipboard_receive_disabled);
            advertised
        } else {
            let reverse = SocketAddr::new(source_ip, TCP_PORT);
            assert!(
                !matches!(
                    timeout(Duration::from_secs(2), TcpStream::connect(reverse)).await,
                    Ok(Ok(_))
                ),
                "the fixture must not accept reverse traffic"
            );
            secure::CapabilitySet {
                lazy_clipboard: true,
                ..secure::CapabilitySet::disabled()
            }
        };
        let listener = TcpListener::bind(bind).await.unwrap();
        let identity = Arc::new(DeviceIdentity::generate_for_test());
        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: true,
            connection_mode: if use_native_advertisement {
                "auto"
            } else {
                one_way_mode
            }
            .into(),
            ..Default::default()
        };
        raw_settings
            .trusted_peer_keys
            .insert(source_host.into(), source_key);
        raw_settings.enabled_peers.insert(source_host.into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&std::path::PathBuf::from(root).join("history"))
                .unwrap(),
        ));
        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());
        let tested = Arc::new(AtomicUsize::new(0));
        let _hook_guard = crate::lazy_clipboard::install_test_register_override({
            let identity = identity.clone();
            let settings = settings.clone();
            let tested = tested.clone();
            move |_offer, source_peer, source_device_id, revision| {
                let identity = identity.clone();
                let settings = settings.clone();
                let tested = tested.clone();
                async move {
                    assert!(
                        !use_native_advertisement,
                        "macOS opt-out must not receive Offers"
                    );
                    assert_eq!(source_peer, source_host);
                    assert!(revision.is_some());
                    assert_eq!(
                        settings.lock().await.trusted_peer_addresses[source_host][source_interface],
                        source_ip.to_string(),
                    );
                    let outcome = crate::lazy_clipboard::register_only_with_verified_lazy_route(
                        &identity,
                        &settings,
                        source_peer,
                        source_device_id,
                        |_, _| async {
                            panic!("an unverified route must not reach native registration")
                        },
                    )
                    .await?;
                    assert_eq!(outcome, LazyOfferAckStatus::Rejected);
                    tested.fetch_add(1, Ordering::SeqCst);
                    Ok(outcome)
                }
            }
        })
        .await;
        println!(
            "READY {} {}",
            listener.local_addr().unwrap(),
            identity.public_key_base64()
        );
        let (tcp, remote) = timeout(Duration::from_secs(45), listener.accept())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remote.ip(), source_ip);
        let (_pairing, pairing_window) = watch::channel(false);
        let accepted = secure::accept_with_advertised_capabilities(
            tcp,
            &identity,
            secure::PeerIdentity {
                hostname: "lazy-one-way-receiver".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            pairing_window,
            capabilities,
        )
        .await
        .unwrap();
        assert!(accepted.connection.negotiated_capabilities().lazy_clipboard);
        timeout(
            Duration::from_secs(10),
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp(remote),
                sync_engine,
                database.clone(),
                settings,
                None,
                None,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            tested.load(Ordering::SeqCst),
            if use_native_advertisement { 0 } else { 2 }
        );
        assert_eq!(platform.text_writes.load(Ordering::SeqCst), 1);
        assert_eq!(platform.image_writes.load(Ordering::SeqCst), 1);
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            2
        );
        if use_native_advertisement {
            println!("MACOS_LAZY_OPT_OUT_EAGER_SAVED_EXACTLY_ONCE");
        } else {
            println!("LAZY_ONE_WAY_FALLBACK_SAVED_EXACTLY_ONCE");
        }
    }

    #[test]
    fn inbound_test_peer_does_not_modify_user_configuration() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-inbound-isolation-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir(&root).unwrap();
        let module = module_path!().split_once("::").unwrap().1;
        // Windows known-folder queries need the native USERPROFILE; HOME is
        // sufficient to redirect any implicit legacy-history discovery.
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                format!("{module}::inbound_isolation_worker"),
                "--exact".into(),
                "--ignored".into(),
                "--nocapture".into(),
            ])
            .env("TAILSYNC_INBOUND_ISOLATION_WORKER", &root)
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("home/.local/share"))
            .env("TMPDIR", &root)
            .env("TMP", &root)
            .env("TEMP", &root)
            .env_remove("TAILSYNC_DATA_DIR")
            .env_remove("TAILSYNC_STORAGE_DIR")
            .env_remove("TAILSYNC_V1_DATA_DIR")
            .output()
            .unwrap();
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            output.status.success(),
            "isolated inbound worker failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    #[ignore = "subprocess worker; run by inbound_test_peer_does_not_modify_user_configuration"]
    async fn inbound_isolation_worker() {
        let Some(root) = std::env::var_os("TAILSYNC_INBOUND_ISOLATION_WORKER") else {
            return;
        };
        let production = db::default_user_data_dir_for_test()
            .expect("query normal data directory with the native profile preserved");
        let isolated = db::get_data_dir();
        // Fail before writing anything if the test build selects user data.
        assert_ne!(
            isolated, production,
            "a test handshake would overwrite the user's config-v2.json"
        );
        let user_config = production.join("config-v2.json");
        let before = std::fs::read(&user_config).ok();
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let mut trusted = crypto::Settings::default();
        trusted.trusted_peer_keys.insert(
            "client".into(),
            STANDARD.encode(client_identity.public_key()),
        );
        let settings = Arc::new(Mutex::new(trusted));
        let (client, server) = open_session(
            server_identity,
            &client_identity,
            settings,
            Arc::new(Mutex::new(sync::SyncEngine::new())),
            Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap())),
        )
        .await;
        let client = client.expect("fixture client admitted");
        let saved: crypto::Settings =
            serde_json::from_slice(&std::fs::read(isolated.join("config-v2.json")).unwrap())
                .unwrap();
        assert_eq!(
            saved.trusted_peer_keys["client"],
            STANDARD.encode(client_identity.public_key())
        );
        assert_eq!(saved.trusted_peer_addresses["client"]["lan"], "127.0.0.1");
        assert_eq!(
            std::fs::read(&user_config).ok(),
            before,
            "test admission changed user configuration"
        );
        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        std::fs::write(
            std::path::PathBuf::from(root).join("isolated-root.txt"),
            isolated.to_string_lossy().as_bytes(),
        )
        .unwrap();
        std::fs::remove_dir_all(isolated).unwrap();
    }

    type BeforeTextWriteHook =
        Box<dyn FnOnce(&RecordingPlatform) -> Result<(), tailsync_core::sync::WriteFailure> + Send>;

    #[derive(Default)]
    struct RecordingPlatform {
        text_writes: AtomicUsize,
        image_writes: AtomicUsize,
        composite_writes: AtomicUsize,
        native_revision: AtomicUsize,
        before_text_write: std::sync::Mutex<Option<BeforeTextWriteHook>>,
    }

    impl sync::SyncPlatform for RecordingPlatform {
        fn write_text(&self, _text: &str) -> Result<(), String> {
            self.text_writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn write_text_cancellable_typed(
            &self,
            text: &str,
            expected_revision: Option<i64>,
            cancelled: Arc<std::sync::atomic::AtomicBool>,
        ) -> Result<(), tailsync_core::sync::WriteFailure> {
            if cancelled.load(Ordering::Acquire) {
                return Err(tailsync_core::sync::WriteFailure::no_effect(
                    "cancelled before write",
                ));
            }
            let hook = self.before_text_write.lock().unwrap().take();
            if let Some(hook) = hook {
                hook(self)?;
            }
            if expected_revision.is_some() && expected_revision != self.clipboard_revision() {
                return Err(tailsync_core::sync::WriteFailure::superseded(
                    "clipboard revision changed",
                ));
            }
            self.write_text(text)
                .map_err(tailsync_core::sync::WriteFailure::no_effect)?;
            self.native_revision.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn write_image(&self, _width: u32, _height: u32, _rgba: &[u8]) -> Result<(), String> {
            self.image_writes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn write_image_cancellable_typed(
            &self,
            width: u32,
            height: u32,
            rgba: &[u8],
            expected_revision: Option<i64>,
            cancelled: Arc<std::sync::atomic::AtomicBool>,
        ) -> Result<(), sync::WriteFailure> {
            if cancelled.load(Ordering::Acquire) {
                return Err(sync::WriteFailure::no_effect("cancelled before write"));
            }
            if expected_revision.is_some() && expected_revision != self.clipboard_revision() {
                return Err(sync::WriteFailure::superseded("clipboard revision changed"));
            }
            self.write_image(width, height, rgba)
                .map_err(sync::WriteFailure::no_effect)?;
            self.native_revision.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn clipboard_revision(&self) -> Option<i64> {
            Some((self.native_revision.load(Ordering::SeqCst) + 1) as i64)
        }
        fn write_composite(
            &self,
            _: &tailsync_core::composite::PortableBundle,
            expected: Option<i64>,
        ) -> Result<tailsync_core::composite::NativePublish, String> {
            use crate::protocol::native_clipboard::{PublishReceipt, PublishState};
            use tailsync_core::composite::NativePublish;
            if expected != self.clipboard_revision() {
                return Ok(NativePublish::Superseded(PublishReceipt {
                    state: PublishState::Superseded,
                    revision: self.clipboard_revision().unwrap(),
                    token: [0; 16],
                }));
            }
            self.composite_writes.fetch_add(1, Ordering::SeqCst);
            self.native_revision.fetch_add(1, Ordering::SeqCst);
            Ok(NativePublish::Published(PublishReceipt {
                state: PublishState::Published,
                revision: self.clipboard_revision().unwrap(),
                token: [1; 16],
            }))
        }
        fn set_file_progress(&self, _name: &str, _received: u64, _total: u64) {}

        fn clear_file_progress(&self, _batch_id: Option<TransferId>, _device: Option<&str>) {}

        fn set_file_batch_progress(&self, _progress: sync::FileBatchProgress) {}

        fn files_received(&self, _commit: sync::FileReceiveCommit) -> sync::PlatformResultFuture {
            Box::pin(async { Ok(()) })
        }

        fn file_batch_failed(&self, _batch_id: Option<TransferId>, _message: &str) {}
    }

    async fn open_session(
        server_identity: Arc<DeviceIdentity>,
        client_identity: &DeviceIdentity,
        settings: Arc<Mutex<crypto::Settings>>,
        sync_engine: Arc<Mutex<sync::SyncEngine>>,
        database: Arc<Mutex<db::HistoryDB>>,
    ) -> (
        Result<secure::SecureConnection, String>,
        tokio::task::JoinHandle<()>,
    ) {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let expected_server_key = server_identity.public_key().to_vec();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: true,
                    image_compressed_chunks: true,
                    pairing_commit_proof: false,
                    composite_clipboard: true,
                    lazy_clipboard: false,
                },
            )
            .await
            .expect("fixture handshake");
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49152".parse().unwrap()),
                sync_engine,
                database,
                settings,
                None,
                None,
            )
            .await
            .expect("fixture receive session");
        });
        let client = secure::connect_with_capabilities(
            client_io,
            client_identity,
            secure::PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: true,
                image_compressed_chunks: true,
                pairing_commit_proof: false,
                composite_clipboard: true,
                lazy_clipboard: false,
            },
        )
        .await
        .map_err(|error| error.to_string());
        (client, server)
    }

    async fn open_iroh_admission_session(
        trusted: bool,
        enabled: bool,
    ) -> (
        Result<secure::SecureConnection, String>,
        tokio::task::JoinHandle<()>,
        String,
    ) {
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let endpoint_key =
            ring::signature::Ed25519KeyPair::from_seed_unchecked(&rand::random::<[u8; 32]>())
                .unwrap();
        let endpoint_id = hex::encode(ring::signature::KeyPair::public_key(&endpoint_key).as_ref());
        let expected_hostname = lan::local_hostname();
        let expected_server_key = server_identity.public_key().to_vec();
        let mut current = crypto::Settings {
            connection_mode: "iroh_only".into(),
            ..crypto::Settings::default()
        };
        if trusted {
            current.trusted_peer_keys.insert(
                "iroh-admission-client".into(),
                STANDARD.encode(client_identity.public_key()),
            );
        }
        current
            .enabled_peers
            .insert("iroh-admission-client".into(), enabled);
        let settings = Arc::new(Mutex::new(current));
        let pairing = PairingManager::new(settings.clone(), server_identity.clone());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        let database = Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap()));
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let remote_endpoint_id = endpoint_id.clone();
        let server = tokio::spawn(async move {
            handle_iroh_connection(
                server_io,
                remote_endpoint_id,
                sync_engine,
                database,
                settings,
                server_identity,
                pairing,
                None,
            )
            .await
            .expect("fixture Iroh admission");
        });
        let client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "iroh-admission-client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: Some(endpoint_id.clone()),
            },
            &expected_hostname,
            &expected_server_key,
            secure::CapabilitySwitches::default(),
        )
        .await
        .map_err(|error| error.to_string());
        (client, server, endpoint_id)
    }

    #[tokio::test]
    async fn untrusted_iroh_session_does_not_register_rtt_capability() {
        let (client, server, endpoint_id) = open_iroh_admission_session(false, true).await;
        assert!(client.is_err());
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(!iroh::supports_rtt(&endpoint_id));
    }

    #[tokio::test]
    async fn disabled_iroh_session_does_not_register_rtt_capability() {
        let (client, server, endpoint_id) = open_iroh_admission_session(true, false).await;
        assert!(client.is_err());
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert!(!iroh::supports_rtt(&endpoint_id));
    }

    #[tokio::test]
    async fn trusted_iroh_session_registers_rtt_capability() {
        let (client, server, endpoint_id) = open_iroh_admission_session(true, true).await;
        let client = client.expect("trusted Iroh session");
        assert!(iroh::supports_rtt(&endpoint_id));
        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    fn image_fixture() -> Vec<Vec<u8>> {
        let mut rgba = vec![0_u8; 1024 * 1024 * 4];
        let mut state = 0x7ace_b00c_u32;
        for byte in rgba.iter_mut().take(1024 * 1024) {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = state as u8;
        }
        let packed = tailsync_core::protocol::pack_rgba_image(1024, 1024, &rgba).unwrap();
        let envelope = tailsync_core::protocol::EventEnvelope::new(packed);
        let chunks = tailsync_core::image_chunks::compress(&envelope)
            .unwrap()
            .expect("fixture must use compressed chunks");
        assert!(
            chunks.len() >= 2,
            "fixture must exercise a partial assembly"
        );
        chunks
    }

    #[tokio::test]
    #[cfg(all(target_os = "macos", feature = "protocol-composite-clipboard"))]
    #[ignore = "writes the supplied composite fixture to the macOS general pasteboard"]
    async fn eager_composite_publishes_to_macos_general_for_native_paste() {
        use crate::protocol::composite::{AckResult, CompositeAck};

        let root = std::env::var_os("TAILSYNC_DATA_DIR").expect("disposable receiver data path");
        assert!(std::fs::read_dir(&root).unwrap().next().is_none());
        let fixture = std::env::var_os("TAILSYNC_NATIVE_PASTE_FIXTURE")
            .expect("portable composite fixture path");
        let expected_revision = std::env::var("TAILSYNC_NATIVE_PASTE_REVISION")
            .expect("opt in with the current general pasteboard revision")
            .parse::<i64>()
            .unwrap();
        let wire = std::fs::read(fixture).unwrap();
        crate::probe_clipboard_helper();
        assert!(secure::composite_serviceable());
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let mut trusted = crypto::Settings {
            sync_enabled: true,
            connection_mode: "auto".into(),
            ..Default::default()
        };
        trusted.trusted_peer_keys.insert(
            "client".into(),
            STANDARD.encode(client_identity.public_key()),
        );
        trusted.enabled_peers.insert("client".into(), true);
        let settings = Arc::new(Mutex::new(trusted));
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test_composite(
                &std::path::PathBuf::from(root).join("history"),
            )
            .unwrap(),
        ));
        let mut engine = sync::SyncEngine::new();
        engine.set_platform(Arc::new(crate::sync_adapter::TauriSyncPlatform::new(
            crate::clipboard::ClipboardRuntime::Headless,
            database.clone(),
            settings.clone(),
        )));
        assert_eq!(engine.clipboard_revision(), Some(expected_revision));
        let (client, server) = open_session(
            server_identity,
            &client_identity,
            settings,
            Arc::new(Mutex::new(engine)),
            database.clone(),
        )
        .await;
        let mut client = client.unwrap();
        assert!(client.negotiated_capabilities().composite_clipboard);
        assert_eq!(
            crate::clipboard_composite::revision(),
            Some(expected_revision)
        );
        let envelope = crate::protocol::EventEnvelope::encode_content(
            crate::protocol::MessageId(rand::random()),
            crate::protocol::unix_timestamp_ms(),
            &wire,
        );
        client
            .write_frame(&Frame::try_new(Command::CompositePayload, 0, 1, envelope).unwrap())
            .await
            .unwrap();
        let ack = timeout(Duration::from_secs(10), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack.command, Command::CompositeAck);
        assert_eq!(
            CompositeAck::decode(&ack.payload).unwrap().result,
            AckResult::Applied
        );
        let revision = crate::clipboard_composite::revision().unwrap();
        assert_ne!(revision, expected_revision);
        println!("NATIVE_COMPOSITE_APPLIED {revision}");
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );
        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn malformed_image_chunk_is_rejected_without_partial_apply_and_next_session_recovers() {
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let mut trusted = crypto::Settings {
            connection_mode: "auto".into(),
            ..crypto::Settings::default()
        };
        trusted.trusted_peer_keys.insert(
            "client".into(),
            STANDARD.encode(client_identity.public_key()),
        );
        let settings = Arc::new(Mutex::new(trusted));
        let platform = Arc::new(RecordingPlatform::default());
        let mut engine = sync::SyncEngine::new();
        engine.set_platform(platform.clone());
        let sync_engine = Arc::new(Mutex::new(engine));
        let database = Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap()));
        let chunks = image_fixture();
        let first = chunks[0].clone();
        let second = chunks[1].clone();

        let (client, server) = open_session(
            server_identity.clone(),
            &client_identity,
            settings.clone(),
            sync_engine.clone(),
            database.clone(),
        )
        .await;
        let mut client = client.expect("trusted fixture must connect");
        assert!(client.negotiated_capabilities().image_compressed_chunks);
        client
            .write_frame(&Frame::try_new(Command::ImageChunk, 0, 1, first.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            client.read_frame().await.unwrap().command,
            Command::EventAck
        );
        assert!(database
            .lock()
            .await
            .get_all(None, None, 10, 0)
            .unwrap()
            .is_empty());
        assert_eq!(platform.image_writes.load(Ordering::SeqCst), 0);

        // A duplicate/late first chunk is invalid while the second is due.
        client
            .write_frame(&Frame::try_new(Command::ImageChunk, 0, 2, first.clone()).unwrap())
            .await
            .unwrap();
        let error = client.read_frame().await.unwrap();
        assert_eq!(error.command, Command::PeerError);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&error.payload).unwrap()["code"],
            "invalid_image_chunk"
        );
        client
            .write_frame(&Frame::try_new(Command::ImageChunk, 0, 3, second.clone()).unwrap())
            .await
            .unwrap();
        let disabled = client.read_frame().await.unwrap();
        assert_eq!(disabled.command, Command::PeerError);
        assert_eq!(disabled.payload, error.payload);
        assert!(database
            .lock()
            .await
            .get_all(None, None, 10, 0)
            .unwrap()
            .is_empty());
        assert_eq!(platform.image_writes.load(Ordering::SeqCst), 0);
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();

        let mut forged_raw_length = first.clone();
        forged_raw_length[36..40].copy_from_slice(&u32::MAX.to_be_bytes());
        let mut bad_digest = chunks.clone();
        for chunk in &mut bad_digest {
            chunk[40] ^= 1;
        }
        let mut inflated = chunks.clone();
        for chunk in &mut inflated {
            chunk[36..40].copy_from_slice(&12_u32.to_be_bytes());
        }
        for (case, payloads) in [
            ("out_of_order", vec![second.clone()]),
            ("forged_raw_length", vec![forged_raw_length]),
            ("bad_digest", bad_digest),
            ("inflated_image", inflated),
        ] {
            let (candidate, task) = open_session(
                server_identity.clone(),
                &client_identity,
                settings.clone(),
                sync_engine.clone(),
                database.clone(),
            )
            .await;
            let mut candidate = candidate.expect("trusted fixture must connect");
            for (index, payload) in payloads.iter().enumerate() {
                candidate
                    .write_frame(
                        &Frame::try_new(Command::ImageChunk, 0, index as u32 + 1, payload.clone())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let response = candidate.read_frame().await.unwrap();
                if index + 1 == payloads.len() {
                    assert_eq!(response.command, Command::PeerError, "{case}");
                    assert_eq!(response.payload, error.payload, "{case}");
                } else {
                    assert_eq!(response.command, Command::EventAck, "{case}");
                }
            }
            assert!(database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .is_empty());
            assert_eq!(platform.image_writes.load(Ordering::SeqCst), 0, "{case}");
            drop(candidate);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
        }

        let (fresh, fresh_server) = open_session(
            server_identity,
            &client_identity,
            settings,
            sync_engine,
            database.clone(),
        )
        .await;
        let mut fresh = fresh.expect("fresh trusted fixture must connect");
        fresh
            .write_frame(&Frame::try_new(Command::ImageChunk, 0, 1, first).unwrap())
            .await
            .unwrap();
        assert_eq!(fresh.read_frame().await.unwrap().command, Command::EventAck);
        assert!(database
            .lock()
            .await
            .get_all(None, None, 10, 0)
            .unwrap()
            .is_empty());
        assert_eq!(platform.image_writes.load(Ordering::SeqCst), 0);
        drop(fresh);
        tokio::time::timeout(Duration::from_secs(2), fresh_server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn authenticated_but_unpaired_peer_cannot_enter_receive_loop() {
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let settings = Arc::new(Mutex::new(crypto::Settings::default()));
        let database = Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap()));
        let (client, server) = open_session(
            server_identity,
            &client_identity,
            settings,
            Arc::new(Mutex::new(sync::SyncEngine::new())),
            database.clone(),
        )
        .await;
        assert!(client
            .err()
            .expect("unpaired peer must be rejected")
            .contains("not paired"));
        assert!(database
            .lock()
            .await
            .get_all(None, None, 10, 0)
            .unwrap()
            .is_empty());
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn disabling_a_paired_peer_revokes_its_active_receive_session() {
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let mut trusted = crypto::Settings {
            connection_mode: "auto".into(),
            ..crypto::Settings::default()
        };
        trusted.trusted_peer_keys.insert(
            "client".into(),
            STANDARD.encode(client_identity.public_key()),
        );
        let settings = Arc::new(Mutex::new(trusted));
        let database = Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap()));
        let (client, server) = open_session(
            server_identity,
            &client_identity,
            settings.clone(),
            Arc::new(Mutex::new(sync::SyncEngine::new())),
            database.clone(),
        )
        .await;
        let mut client = client.expect("paired peer must connect");
        settings
            .lock()
            .await
            .enabled_peers
            .insert("client".into(), false);
        client
            .write_frame(&Frame::try_new(Command::Heartbeat, 0, 1, Vec::new()).unwrap())
            .await
            .unwrap();
        let rejection = client.read_frame().await.unwrap();
        assert_eq!(rejection.command, Command::PeerError);
        assert!(String::from_utf8_lossy(&rejection.payload).contains("revoked"));
        assert!(database
            .lock()
            .await
            .get_all(None, None, 10, 0)
            .unwrap()
            .is_empty());
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[cfg(feature = "protocol-composite-clipboard")]
    #[tokio::test]
    async fn composite_authenticated_finish_retry_and_new_native_copy_use_production_receiver() {
        use crate::protocol::composite::{AckResult, CompositeAck};
        use rand::{RngCore, SeedableRng};
        use tailsync_core::composite::*;
        // The recording adapter is the healthy native provider for this fixture.
        // Production handshake intentionally refuses unknown helper health (K8).
        struct HelperHealthGuard(Option<bool>);
        impl Drop for HelperHealthGuard {
            fn drop(&mut self) {
                match self.0 {
                    Some(healthy) => tailsync_core::secure::set_helper_health(healthy),
                    None => tailsync_core::secure::reset_helper_health_for_test(),
                }
            }
        }
        let _helper_health = HelperHealthGuard(tailsync_core::secure::helper_health());
        tailsync_core::secure::set_helper_health(true);
        let root = std::env::temp_dir().join(format!(
            "tailsync-composite-server-{:016x}",
            rand::random::<u64>()
        ));
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test_composite(&root).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let mut trusted = crypto::Settings {
            connection_mode: "auto".into(),
            ..crypto::Settings::default()
        };
        trusted.trusted_peer_keys.insert(
            "client".into(),
            STANDARD.encode(client_identity.public_key()),
        );
        let settings = Arc::new(Mutex::new(trusted));
        let platform = Arc::new(RecordingPlatform::default());
        let mut engine = sync::SyncEngine::new();
        engine.set_platform(platform.clone());
        let engine = Arc::new(Mutex::new(engine));
        let (client, server) = open_session(
            server_identity,
            &client_identity,
            settings.clone(),
            engine,
            database.clone(),
        )
        .await;
        let mut client = client.unwrap();
        assert!(client.negotiated_capabilities().composite_clipboard);
        let mut rgba = vec![0; 512 * 512 * 4];
        rand::rngs::StdRng::seed_from_u64(101).fill_bytes(&mut rgba);
        let bundle = PortableBundle {
            representations: vec![
                Representation {
                    mime: Mime::Text,
                    bytes: b"server fixture".to_vec(),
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
        let event = crate::protocol::EventEnvelope::new(bundle.encode().unwrap());
        let chunks = chunks::encode(&event).unwrap();
        assert!(chunks.len() > 1);
        // Initial delivery and loss/retry of the final ACK both traverse Noise,
        // admission, assembler, durable effect journal, and the history commit.
        for base in [10, 100] {
            for (index, payload) in chunks.iter().enumerate() {
                client
                    .write_frame(
                        &Frame::try_new(
                            Command::CompositeChunk,
                            0,
                            base + index as u32,
                            payload.clone(),
                        )
                        .unwrap(),
                    )
                    .await
                    .unwrap();
                let frame = client.read_frame().await.unwrap();
                assert_eq!(frame.command, Command::CompositeAck);
                assert_eq!(frame.sequence, base + index as u32);
                let ack = CompositeAck::decode(&frame.payload).unwrap();
                assert_eq!(ack.message_id, event.message_id);
                assert_eq!(
                    ack.result,
                    if index + 1 == chunks.len() {
                        AckResult::Applied
                    } else {
                        AckResult::Chunk
                    }
                );
            }
        }
        assert_eq!(platform.composite_writes.load(Ordering::SeqCst), 1);
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );
        let mut slow = event.clone();
        slow.message_id = crate::protocol::MessageId::random();
        let chunks = chunks::encode(&slow).unwrap();
        for (index, payload) in chunks.iter().enumerate() {
            client
                .write_frame(
                    &Frame::try_new(
                        Command::CompositeChunk,
                        0,
                        200 + index as u32,
                        payload.clone(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            let frame = client.read_frame().await.unwrap();
            let ack = CompositeAck::decode(&frame.payload).unwrap();
            if index == 0 {
                platform.native_revision.fetch_add(1, Ordering::SeqCst);
            }
            assert_eq!(
                ack.result,
                if index + 1 == chunks.len() {
                    AckResult::Superseded
                } else {
                    AckResult::Chunk
                }
            );
        }
        assert_eq!(platform.composite_writes.load(Ordering::SeqCst), 1);
        // Mid-session revocation is checked before processing a new frame.
        settings
            .lock()
            .await
            .enabled_peers
            .insert("client".into(), false);
        client
            .write_frame(
                &Frame::try_new(Command::CompositeChunk, 0, 300, chunks[0].clone()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            client.read_frame().await.unwrap().command,
            Command::PeerError
        );
        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(feature = "protocol-composite-clipboard")]
    #[tokio::test]
    async fn review_new_event_after_idle_local_copy_should_apply() {
        use crate::protocol::composite::{AckResult, CompositeAck};
        use tailsync_core::composite::{Completeness, Mime, PortableBundle, Representation};
        tailsync_core::secure::set_helper_health(true);
        let root = std::env::temp_dir().join(format!(
            "tailsync-review-idle-{:016x}",
            rand::random::<u64>()
        ));
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test_composite(&root).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let mut trusted = crypto::Settings {
            connection_mode: "auto".into(),
            ..crypto::Settings::default()
        };
        trusted.trusted_peer_keys.insert(
            "client".into(),
            STANDARD.encode(client_identity.public_key()),
        );
        let platform = Arc::new(RecordingPlatform::default());
        let mut engine = sync::SyncEngine::new();
        engine.set_platform(platform.clone());
        let engine = Arc::new(Mutex::new(engine));
        let (client, server) = open_session(
            server_identity,
            &client_identity,
            Arc::new(Mutex::new(trusted)),
            engine.clone(),
            database.clone(),
        )
        .await;
        let mut client = client.unwrap();
        assert!(client.negotiated_capabilities().composite_clipboard);
        client
            .write_frame(&Frame::try_new(Command::Heartbeat, 0, 1, vec![]).unwrap())
            .await
            .unwrap();
        assert_eq!(
            client.read_frame().await.unwrap().command,
            Command::HeartbeatAck
        );
        // Let the real server loop enter its next blocking socket read.
        tokio::time::sleep(Duration::from_millis(50)).await;
        platform.native_revision.fetch_add(1, Ordering::SeqCst);
        engine.lock().await.supersede_file_clipboard();
        // This remote copy is created AFTER the receiving user's local copy.
        let bundle = PortableBundle {
            representations: vec![Representation {
                mime: Mime::Text,
                bytes: b"new remote copy after local copy".to_vec(),
            }],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        let mut results = Vec::new();
        for sequence in [2, 3] {
            let event = crate::protocol::EventEnvelope::new(bundle.encode().unwrap());
            client
                .write_frame(
                    &Frame::try_new(Command::CompositePayload, 0, sequence, event.encode())
                        .unwrap(),
                )
                .await
                .unwrap();
            let response = client.read_frame().await.unwrap();
            assert_eq!(response.command, Command::CompositeAck);
            results.push(CompositeAck::decode(&response.payload).unwrap().result);
        }
        let writes = platform.composite_writes.load(Ordering::SeqCst);
        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        drop(engine);
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            results,
            vec![AckResult::Applied, AckResult::Applied],
            "first fresh copy was rejected after idle; next copy works; actual writes={writes}"
        );
    }

    #[tokio::test]
    async fn lazy_fetch_only_serves_issued_offers_even_when_sync_is_paused() {
        use tailsync_core::protocol::lazy::{
            ClipboardFetchChunk, ClipboardFetchComplete, ClipboardFetchReject, ClipboardFetchReq,
            LazyFetchRejectReason,
        };

        let root = std::env::temp_dir().join(format!(
            "tailsync-lazy-fetch-test-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source_file = root.join("sample.txt");
        let file_bytes = b"lazy clipboard file content 1234567890".to_vec();
        std::fs::write(&source_file, &file_bytes).unwrap();

        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
        ));
        let mut s = crypto::Settings::default();
        s.trusted_peer_keys
            .insert("client".into(), client_identity.public_key_base64());
        s.enabled_peers.insert("client".into(), true);
        let settings = Arc::new(Mutex::new(s));

        // 1. Register an ADR-009 encrypted outbox lazy text offer (> 64 KiB).
        let text_bytes: Arc<[u8]> = Arc::from(vec![b'Z'; 70 * 1024].into_boxed_slice());
        let offer_store = sync_engine.lock().await.lazy_offers();
        let shared_text = crate::network::SharedEvent::encode_shared_with_lazy_async(
            Command::TextPayload,
            text_bytes.clone(),
            true,
            Some(offer_store.clone()),
        )
        .await
        .unwrap();
        let text_offer = shared_text.lazy_offer().unwrap().clone();

        // 2. Register a validated FileBatch lazy offer.
        let prepared = sync::prepare_file_batch(vec![source_file.clone()], 1).unwrap();
        let file_offer = sync::lazy::build_offer_for_file_batch(&prepared).unwrap();
        offer_store.register_file_offer(file_offer.clone(), prepared.files.clone());
        let existing_file_epoch = sync_engine.lock().await.start_receive_session("client");

        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_sync = sync_engine.clone();
        let server_db = database.clone();
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: false,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49152".parse().unwrap()),
                server_sync,
                server_db,
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });

        let mut client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: false,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();
        assert!(client.negotiated_capabilities().lazy_clipboard);
        #[cfg(target_os = "macos")]
        assert!(!client.negotiated_capabilities().allows_lazy_offers());
        super::super::pool::confirm_lazy_fetch_route(&mut client)
            .await
            .unwrap();
        settings.lock().await.sync_enabled = false;

        let request = |offer_id, sequence| {
            Frame::try_new(
                Command::ClipboardFetchReq,
                0,
                sequence,
                ClipboardFetchReq { offer_id }.encode(),
            )
            .unwrap()
        };
        client
            .write_frame(&request(text_offer.offer_id, 0))
            .await
            .unwrap();
        let unissued = client.read_frame().await.unwrap();
        assert_eq!(unissued.command, Command::ClipboardFetchReject);
        assert_eq!(
            ClipboardFetchReject::decode(&unissued.payload)
                .unwrap()
                .reason,
            LazyFetchRejectReason::NotFound,
        );

        let recipient = *blake3::hash(client_identity.public_key()).as_bytes();
        for offer_id in [text_offer.offer_id, file_offer.offer_id] {
            assert!(offer_store
                .prepare_wire_offer_for_peer(offer_id, Duration::from_secs(15), recipient)
                .is_some());
            assert!(offer_store.lookup_for_peer(offer_id, [0; 32]).is_err());
        }

        // Fetch the encrypted disk text offer.
        client
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardFetchReq,
                    0,
                    1,
                    ClipboardFetchReq {
                        offer_id: text_offer.offer_id,
                    }
                    .encode(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let mut got_text = Vec::new();
        loop {
            let frame = client.read_frame().await.unwrap();
            match frame.command {
                Command::ClipboardFetchChunk => {
                    let chunk = ClipboardFetchChunk::decode(&frame.payload).unwrap();
                    assert_eq!(chunk.offer_id, text_offer.offer_id);
                    got_text.extend_from_slice(&chunk.data);
                }
                Command::ClipboardFetchComplete => {
                    let done = ClipboardFetchComplete::decode(&frame.payload).unwrap();
                    assert_eq!(done.content_digest, text_offer.content_digest);
                    break;
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        assert_eq!(got_text, text_bytes.as_ref());

        // Fetch the file-batch offer.
        client
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardFetchReq,
                    0,
                    2,
                    ClipboardFetchReq {
                        offer_id: file_offer.offer_id,
                    }
                    .encode(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let mut got_file = Vec::new();
        loop {
            let frame = client.read_frame().await.unwrap();
            match frame.command {
                Command::ClipboardFetchChunk => {
                    let chunk = ClipboardFetchChunk::decode(&frame.payload).unwrap();
                    assert_eq!(chunk.file_index, 0);
                    got_file.extend_from_slice(&chunk.data);
                }
                Command::ClipboardFetchComplete => {
                    let done = ClipboardFetchComplete::decode(&frame.payload).unwrap();
                    assert_eq!(done.content_digest, file_offer.content_digest);
                    break;
                }
                other => panic!("unexpected frame {other:?}"),
            }
        }
        assert_eq!(got_file, file_bytes);

        // Unknown offer ID cleanly returns ClipboardFetchReject::NotFound.
        client
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardFetchReq,
                    0,
                    3,
                    ClipboardFetchReq {
                        offer_id: crate::protocol::MessageId([0xee; 16]),
                    }
                    .encode(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let reject_frame = client.read_frame().await.unwrap();
        assert_eq!(reject_frame.command, Command::ClipboardFetchReject);
        let reject = ClipboardFetchReject::decode(&reject_frame.payload).unwrap();
        assert_eq!(reject.reason, LazyFetchRejectReason::NotFound);

        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            sync_engine.lock().await.start_receive_session("client"),
            existing_file_epoch + 1,
            "lazy-only connections must not advance a file receiver's epoch",
        );
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lazy_offer_over_idle_persistent_connection_is_not_swallowed_by_earlier_local_copy() {
        use tailsync_core::protocol::lazy::{
            ClipboardOffer, ClipboardOfferAck, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
            LAZY_OFFER_TTL_MS,
        };
        use tailsync_core::sync::SyncPlatform;

        let root = std::env::temp_dir().join(format!(
            "tailsync-lazy-arrival-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();

        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: true,
            ..Default::default()
        };
        raw_settings
            .trusted_peer_keys
            .insert("client".into(), client_identity.public_key_base64());
        raw_settings.enabled_peers.insert("client".into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));

        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());

        let platform_for_hook = platform.clone();
        let _hook_guard = crate::lazy_clipboard::install_test_register_override(
            move |_offer, _peer, _dev, expected_revision| {
                let current = platform_for_hook.clipboard_revision();
                async move {
                    if expected_revision.is_none() || expected_revision == current {
                        Ok(LazyOfferAckStatus::Accepted)
                    } else {
                        Ok(LazyOfferAckStatus::Superseded)
                    }
                }
            },
        )
        .await;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_sync = sync_engine.clone();
        let server_db = database.clone();
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: false,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49153".parse().unwrap()),
                server_sync,
                server_db,
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });

        let mut client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: false,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();

        // Prime the persistent connection with a Heartbeat so the receive loop
        // enters its next iteration and blocks idle inside read_frame_with_admission
        // (having sampled pre-read `composite_arrival` at revision 1).
        client
            .write_frame(&Frame::try_new(Command::Heartbeat, 0, 1, vec![]).unwrap())
            .await
            .unwrap();
        let hb = client.read_frame().await.unwrap();
        assert_eq!(hb.command, Command::HeartbeatAck);
        tokio::time::sleep(Duration::from_millis(20)).await;

        // Simulate a local user copy during the idle window BEFORE the offer arrives.
        platform.native_revision.fetch_add(1, Ordering::SeqCst);
        assert_eq!(platform.clipboard_revision(), Some(2));

        let offer = ClipboardOffer {
            offer_id: crate::protocol::MessageId([0x91; 16]),
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: 128 * 1024,
            content_digest: [0x22; 32],
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 2, offer.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_frame = client.read_frame().await.unwrap();
        assert_eq!(ack_frame.command, Command::ClipboardOfferAck);
        let ack = ClipboardOfferAck::decode(&ack_frame.payload).unwrap();
        assert_eq!(ack.offer_id, offer.offer_id);
        assert_eq!(
            ack.status,
            LazyOfferAckStatus::Accepted,
            "local copy prior to offer arrival on an idle persistent connection must NOT swallow the offer"
        );

        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lazy_offer_is_superseded_when_local_copy_happens_between_arrival_and_registration() {
        use tailsync_core::protocol::lazy::{
            ClipboardOffer, ClipboardOfferAck, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
            LAZY_OFFER_TTL_MS,
        };
        use tailsync_core::sync::SyncPlatform;

        let root = std::env::temp_dir().join(format!(
            "tailsync-lazy-supersede-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();

        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: true,
            ..Default::default()
        };
        raw_settings
            .trusted_peer_keys
            .insert("client".into(), client_identity.public_key_base64());
        raw_settings.enabled_peers.insert("client".into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));

        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());

        let platform_for_hook = platform.clone();
        let _hook_guard = crate::lazy_clipboard::install_test_register_override(
            move |_offer, _peer, _dev, expected_revision| {
                let platform = platform_for_hook.clone();
                async move {
                    // Simulate a local copy landing AFTER ClipboardOffer arrived
                    // and expected_revision was sampled, but BEFORE OS registration CAS.
                    assert_eq!(expected_revision, Some(1));
                    platform.native_revision.fetch_add(1, Ordering::SeqCst);
                    let current = platform.clipboard_revision();
                    assert_eq!(current, Some(2));
                    if expected_revision == current {
                        Ok(LazyOfferAckStatus::Accepted)
                    } else {
                        Ok(LazyOfferAckStatus::Superseded)
                    }
                }
            },
        )
        .await;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_sync = sync_engine.clone();
        let server_db = database.clone();
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: false,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49154".parse().unwrap()),
                server_sync,
                server_db,
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });

        let mut client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: false,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();

        let offer = ClipboardOffer {
            offer_id: crate::protocol::MessageId([0x92; 16]),
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: 128 * 1024,
            content_digest: [0x33; 32],
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 1, offer.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_frame = client.read_frame().await.unwrap();
        assert_eq!(ack_frame.command, Command::ClipboardOfferAck);
        let ack = ClipboardOfferAck::decode(&ack_frame.payload).unwrap();
        assert_eq!(ack.offer_id, offer.offer_id);
        assert_eq!(
            ack.status,
            LazyOfferAckStatus::Superseded,
            "local copy between offer arrival and OS registration must win"
        );

        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lazy_file_batch_offer_is_rejected_without_touching_clipboard() {
        use tailsync_core::protocol::lazy::{
            ClipboardOffer, ClipboardOfferAck, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
            LazyOfferedFile, LAZY_FILE_OFFER_TTL_MS,
        };

        let root = std::env::temp_dir().join(format!(
            "tailsync-lazy-file-reject-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();

        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: true,
            ..Default::default()
        };
        raw_settings
            .trusted_peer_keys
            .insert("client".into(), client_identity.public_key_base64());
        raw_settings.enabled_peers.insert("client".into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));

        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());

        let register_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_hook = register_calls.clone();
        let _hook_guard = crate::lazy_clipboard::install_test_register_override(
            move |_offer, _peer, _dev, _expected_revision| {
                calls_for_hook.fetch_add(1, Ordering::SeqCst);
                async move { Ok(LazyOfferAckStatus::Accepted) }
            },
        )
        .await;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let server_sync = sync_engine.clone();
        let server_db = database.clone();
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: false,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49155".parse().unwrap()),
                server_sync,
                server_db,
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });

        let mut client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: false,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();

        let files = vec![LazyOfferedFile {
            name: "report.bin".into(),
            size: 4096,
            hash: "0123456789abcdef".into(),
        }];
        let offer = ClipboardOffer {
            offer_id: crate::protocol::MessageId([0x93; 16]),
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ttl_ms: LAZY_FILE_OFFER_TTL_MS,
            kind: LazyOfferKind::FileBatch,
            formats: LazyFormatMask::files(),
            total_bytes: 4096,
            content_digest: sync::lazy::file_batch_offer_digest(&files),
            image_dimensions: None,
            files,
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 1, offer.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_frame = client.read_frame().await.unwrap();
        assert_eq!(ack_frame.command, Command::ClipboardOfferAck);
        let ack = ClipboardOfferAck::decode(&ack_frame.payload).unwrap();
        assert_eq!(ack.offer_id, offer.offer_id);
        assert_eq!(
            ack.status,
            LazyOfferAckStatus::Rejected,
            "disabled FileBatch lazy offers must be rejected at the receiver entry point"
        );
        assert_eq!(
            register_calls.load(Ordering::SeqCst),
            0,
            "rejected FileBatch offer must not register on the OS clipboard"
        );

        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lazy_to_eager_text_retry_does_not_overwrite_newer_local_copy_after_lost_ack() {
        use tailsync_core::protocol::lazy::{
            ClipboardOffer, ClipboardOfferAck, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
            LAZY_OFFER_TTL_MS,
        };

        let root = std::env::temp_dir().join(format!(
            "tailsync-lazy-eager-idemp-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();

        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: true,
            ..Default::default()
        };
        raw_settings
            .trusted_peer_keys
            .insert("client".into(), client_identity.public_key_base64());
        raw_settings.enabled_peers.insert("client".into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));

        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());
        let lazy_mgr = sync_engine.lock().await.lazy_clipboard();

        let mgr_for_hook = lazy_mgr.clone();
        let platform_for_hook = platform.clone();
        let _hook_guard = crate::lazy_clipboard::install_test_register_override(
            move |offer, peer, dev, _expected_revision| {
                let mgr = mgr_for_hook.clone();
                let plat = platform_for_hook.clone();
                async move {
                    use tailsync_core::sync::SyncPlatform;
                    let reg = mgr.begin_registration(offer, peer, dev, [0xab; 16]);
                    plat.native_revision.fetch_add(1, Ordering::SeqCst);
                    assert!(mgr.commit_registration(reg, plat.clipboard_revision()));
                    Ok(LazyOfferAckStatus::Accepted)
                }
            },
        )
        .await;

        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let server_sync = sync_engine.clone();
        let server_db = database.clone();
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: false,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49156".parse().unwrap()),
                server_sync,
                server_db,
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });

        let mut client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: false,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();

        // 1. Send ClipboardOffer for msg_id_1 -> server registers & commits it (simulate lost ACK).
        let text_body = "R".repeat(70 * 1024);
        let msg_id_1 = crate::protocol::MessageId([0xa1; 16]);
        let ts_1 = crate::protocol::unix_timestamp_ms();
        let offer_1 = ClipboardOffer {
            offer_id: msg_id_1,
            timestamp_ms: ts_1,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: text_body.len() as u64,
            content_digest: *blake3::hash(text_body.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 1, offer_1.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_1 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for ack_1")
            .unwrap();
        assert_eq!(ack_1.command, Command::ClipboardOfferAck);
        assert_eq!(
            ClipboardOfferAck::decode(&ack_1.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );

        // 2. Local user copies newer content AND receiver turns off lazy_clipboard_enabled.
        let _ = lazy_mgr.supersede_local();
        platform.native_revision.fetch_add(1, Ordering::SeqCst);
        settings.lock().await.lazy_clipboard_enabled = false;

        // 2b. Retrying the already-accepted ClipboardOffer after lazy mode is disabled MUST
        //     still return Accepted (not Rejected) so the sender stops instead of downgrading.
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 2, offer_1.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let retry_offer_ack_1 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for retry_offer_ack_1")
            .unwrap();
        assert_eq!(retry_offer_ack_1.command, Command::ClipboardOfferAck);
        assert_eq!(
            ClipboardOfferAck::decode(&retry_offer_ack_1.payload)
                .unwrap()
                .status,
            LazyOfferAckStatus::Accepted
        );

        // 3. Sender retries the SAME msg_id_1 via eager TextPayload (simulating low TTL / evicted /
        //    store-missing fallback after lost ACK): MUST NOT overwrite the user's newer copy!
        let env_1 =
            crate::protocol::EventEnvelope::encode_content(msg_id_1, ts_1, text_body.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 3, env_1).unwrap())
            .await
            .unwrap();
        let eager_ack_1 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for eager_ack_1")
            .unwrap();
        assert_eq!(eager_ack_1.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            0,
            "eager retry of an already-accepted lazy offer superseded by a newer local copy MUST NOT overwrite clipboard"
        );
        assert!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .is_empty(),
            "superseded lazy->eager retry must not write stale history"
        );

        // 4. A brand-new event (msg_id_2) that was NEVER accepted as lazy (rejected because lazy is off)
        //    MUST still succeed normally via eager fallback!
        let msg_id_2 = crate::protocol::MessageId([0xa2; 16]);
        let ts_2 = crate::protocol::unix_timestamp_ms();
        let body_2 = "F".repeat(70 * 1024);
        let offer_2 = ClipboardOffer {
            offer_id: msg_id_2,
            timestamp_ms: ts_2,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_2.len() as u64,
            content_digest: *blake3::hash(body_2.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 4, offer_2.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_2 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for ack_2")
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_2.payload).unwrap().status,
            LazyOfferAckStatus::Rejected
        );
        let env_2 =
            crate::protocol::EventEnvelope::encode_content(msg_id_2, ts_2, body_2.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 5, env_2).unwrap())
            .await
            .unwrap();
        let eager_ack_2 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for eager_ack_2")
            .unwrap();
        assert_eq!(eager_ack_2.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            1,
            "never-accepted fallback event must apply normally via eager path"
        );
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );

        // 5. Re-enable lazy, accept msg_id_3 as the active UNPASTED promise (no local copy since),
        //    then sender falls back to eager TextPayload for msg_id_3 -> MUST safely upgrade in-place
        //    with exactly 1 clipboard write + 1 history row, clear the active lazy promise, and
        //    prevent any subsequent lazy history duplication.
        settings.lock().await.lazy_clipboard_enabled = true;
        let msg_id_3 = crate::protocol::MessageId([0xa3; 16]);
        let ts_3 = crate::protocol::unix_timestamp_ms();
        let body_3 = "U".repeat(70 * 1024);
        let offer_3 = ClipboardOffer {
            offer_id: msg_id_3,
            timestamp_ms: ts_3,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_3.len() as u64,
            content_digest: *blake3::hash(body_3.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 6, offer_3.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_3 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for ack_3")
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_3.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );
        assert_eq!(lazy_mgr.active_offer().unwrap().0.offer_id, msg_id_3);

        let env_3 =
            crate::protocol::EventEnvelope::encode_content(msg_id_3, ts_3, body_3.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 7, env_3).unwrap())
            .await
            .unwrap();
        let eager_ack_3 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for eager_ack_3")
            .unwrap();
        assert_eq!(eager_ack_3.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            2,
            "accepted active unpasted promise must upgrade cleanly via eager fallback"
        );
        assert!(
            lazy_mgr.active_offer().is_none(),
            "upgraded lazy promise must be cleared after eager commit"
        );
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            2
        );

        // 6. Accept msg_id_4 and mark it already pasted/persisted on lazy path -> eager retry MUST
        //    be treated as an idempotent duplicate (no second clipboard write or history row).
        let msg_id_4 = crate::protocol::MessageId([0xa4; 16]);
        let ts_4 = crate::protocol::unix_timestamp_ms();
        let body_4 = "P".repeat(70 * 1024);
        let offer_4 = ClipboardOffer {
            offer_id: msg_id_4,
            timestamp_ms: ts_4,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_4.len() as u64,
            content_digest: *blake3::hash(body_4.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 8, offer_4.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_4 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for ack_4")
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_4.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );
        let (reg_4, _, _) = lazy_mgr.active_instance().unwrap();
        match lazy_mgr.begin_fetch_or_wait_for_instance(reg_4, msg_id_4) {
            sync::lazy::FetchClaim::Leader { notifier, .. } => {
                assert!(lazy_mgr.finish_fetch(
                    reg_4,
                    msg_id_4,
                    Ok(Arc::new(sync::lazy::MaterializedPayload::Text(
                        body_4.clone()
                    ))),
                    notifier,
                ));
            }
            _ => panic!("expected leader fetch for msg_id_4"),
        }
        let claim_4 = lazy_mgr
            .claim_history_persistence(reg_4, msg_id_4)
            .expect("claim msg_id_4");
        lazy_mgr.complete_history_persistence(reg_4, msg_id_4, &claim_4.source_device_id);

        let env_4 =
            crate::protocol::EventEnvelope::encode_content(msg_id_4, ts_4, body_4.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 9, env_4).unwrap())
            .await
            .unwrap();
        let eager_ack_4 = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .expect("timeout waiting for eager_ack_4")
            .unwrap();
        assert_eq!(eager_ack_4.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            2,
            "already-pasted lazy offer must not be re-written by eager retry"
        );
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            2,
            "already-pasted lazy offer must not create duplicate history on eager retry"
        );

        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lazy_to_eager_upgrade_protects_local_copy_when_os_revision_changed_before_finished_ipc(
    ) {
        use tailsync_core::composite::{Completeness, Mime, PortableBundle, Representation};
        use tailsync_core::protocol::composite::{AckResult, CompositeAck};
        use tailsync_core::protocol::lazy::{
            ClipboardOffer, ClipboardOfferAck, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
            LAZY_OFFER_TTL_MS,
        };
        use tailsync_core::sync::SyncPlatform;

        let root = std::env::temp_dir().join(format!(
            "tailsync-r4-rev-cas-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test_composite(&root.join("db")).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();

        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: true,
            ..Default::default()
        };
        raw_settings.trusted_peer_keys.insert(
            "client-r4-rev-cas".into(),
            client_identity.public_key_base64(),
        );
        raw_settings
            .enabled_peers
            .insert("client-r4-rev-cas".into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));

        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());
        let lazy_mgr = sync_engine.lock().await.lazy_clipboard();

        // Simulate realistic OS helper registration: advances native_revision and commits the
        // exact confirmed OS revision into `LazyClipboardManager`.
        let mgr_for_hook = lazy_mgr.clone();
        let platform_for_hook = platform.clone();
        let _hook_guard = crate::lazy_clipboard::install_test_register_override(
            move |offer, peer, dev, _expected_revision| {
                let mgr = mgr_for_hook.clone();
                let plat = platform_for_hook.clone();
                async move {
                    let reg = mgr.begin_registration(offer, peer, dev, [0xbc; 16]);
                    plat.native_revision.fetch_add(1, Ordering::SeqCst);
                    let rev = plat.clipboard_revision();
                    assert!(mgr.commit_registration(reg, rev));
                    Ok(LazyOfferAckStatus::Accepted)
                }
            },
        )
        .await;

        let (client_io, server_io) = tokio::io::duplex(512 * 1024);
        let server_sync = sync_engine.clone();
        let server_db = database.clone();
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: true,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49161".parse().unwrap()),
                server_sync,
                server_db,
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });

        let mut client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client-r4-rev-cas".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: true,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();

        // Case 1a (Text): Offer A registered at rev_A. User copies B locally -> OS revision moves
        // to rev_B, WITHOUT Finished IPC or supersede_local() having run yet!
        let msg_a = crate::protocol::MessageId([0xb1; 16]);
        let ts_a = crate::protocol::unix_timestamp_ms();
        let body_a = "A".repeat(70 * 1024);
        let offer_a = ClipboardOffer {
            offer_id: msg_a,
            timestamp_ms: ts_a,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_a.len() as u64,
            content_digest: *blake3::hash(body_a.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 1, offer_a.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_a = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_a.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );
        // Simulate local copy B on OS clipboard WITHOUT clearing `lazy_mgr.active` (delayed Finished IPC).
        platform.native_revision.fetch_add(1, Ordering::SeqCst);
        assert!(lazy_mgr.active_offer().is_some());

        // Eager retry of A MUST NOT overwrite B!
        let env_a = crate::protocol::EventEnvelope::encode_content(msg_a, ts_a, body_a.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 2, env_a).unwrap())
            .await
            .unwrap();
        let eager_ack_a = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eager_ack_a.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            0,
            "eager text retry MUST NOT overwrite local copy B when OS revision already moved past promise A (even before Finished IPC)"
        );

        // Case 1b (Composite): Offer C registered at rev_C. User copies B2 locally -> OS revision
        // moves to rev_B2 without Finished IPC -> CompositePayload retry of C MUST NOT overwrite B2!
        let msg_c = crate::protocol::MessageId([0xb2; 16]);
        let ts_c = crate::protocol::unix_timestamp_ms();
        let bundle_c = PortableBundle {
            representations: vec![
                Representation {
                    mime: Mime::Text,
                    bytes: b"rich-c".to_vec(),
                },
                Representation {
                    mime: Mime::Html,
                    bytes: b"<b>rich-c</b>".to_vec(),
                },
            ],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        let wire_c = bundle_c.encode().unwrap();
        let offer_c = ClipboardOffer {
            offer_id: msg_c,
            timestamp_ms: ts_c,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Composite,
            formats: LazyFormatMask::from_bits(LazyFormatMask::PLAIN_TEXT | LazyFormatMask::HTML)
                .unwrap(),
            total_bytes: wire_c.len() as u64,
            content_digest: *blake3::hash(&wire_c).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 3, offer_c.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_c = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        let composite_admitted = client.negotiated_capabilities().composite_clipboard
            && tailsync_core::secure::composite_serviceable()
            && database.lock().await.has_composite_schema();
        let env_c = crate::protocol::EventEnvelope::encode_content(msg_c, ts_c, &wire_c);
        if composite_admitted {
            assert_eq!(
                ClipboardOfferAck::decode(&ack_c.payload).unwrap().status,
                LazyOfferAckStatus::Accepted
            );
            platform.native_revision.fetch_add(1, Ordering::SeqCst);
            client
                .write_frame(&Frame::try_new(Command::CompositePayload, 0, 4, env_c).unwrap())
                .await
                .unwrap();
            let eager_ack_c = timeout(Duration::from_secs(3), client.read_frame())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(eager_ack_c.command, Command::CompositeAck);
            assert_eq!(
                CompositeAck::decode(&eager_ack_c.payload).unwrap().result,
                AckResult::Superseded
            );
        } else {
            // TS-LAZY-04: without negotiated composite capability + serviceable composite
            // + composite DB schema, receiver MUST reject Composite ClipboardOffer without
            // registering on the OS clipboard.
            assert_eq!(
                ClipboardOfferAck::decode(&ack_c.payload).unwrap().status,
                LazyOfferAckStatus::Rejected
            );
            let source_id = secure::fingerprint(client_identity.public_key());
            let rev_c = (platform.native_revision.fetch_add(1, Ordering::SeqCst) + 1) as i64;
            let _ = lazy_mgr.install_offer(
                offer_c.clone(),
                "client".into(),
                source_id.clone(),
                [0xb2; 16],
                Some(rev_c),
            );
            platform.native_revision.fetch_add(1, Ordering::SeqCst);
            let (gen_now, rev_now) = {
                let e = sync_engine.lock().await;
                (e.clipboard_generation(), e.clipboard_revision())
            };
            let direct_ack = tailsync_core::peer::composite_receiver::receive_assembled(
                crate::protocol::EventEnvelope::decode(&env_c).unwrap(),
                source_id,
                "client".into(),
                *blake3::hash(client_identity.public_key()).as_bytes(),
                gen_now,
                rev_now,
                u16::MAX,
                sync_engine.clone(),
                database.clone(),
                Arc::new(|| true),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(direct_ack.result, AckResult::Superseded);
        }
        assert_eq!(
            platform.composite_writes.load(Ordering::SeqCst),
            0,
            "eager composite retry MUST NOT overwrite local copy when OS revision moved past promise C"
        );

        // Case 1c (Race AFTER upgrade claimed, BEFORE native write): Offer D registered at rev_D,
        // upgrade claims while OS is still at rev_D, then local copy B3 bumps OS revision inside
        // `before_text_write` right before native CAS -> native CAS MUST see rev_B3 != rev_D and protect B3!
        let msg_d = crate::protocol::MessageId([0xb3; 16]);
        let ts_d = crate::protocol::unix_timestamp_ms();
        let body_d = "D".repeat(70 * 1024);
        let offer_d = ClipboardOffer {
            offer_id: msg_d,
            timestamp_ms: ts_d,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_d.len() as u64,
            content_digest: *blake3::hash(body_d.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 5, offer_d.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_d = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_d.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );
        *platform.before_text_write.lock().unwrap() = Some(Box::new(|plat| {
            // Simulate user copying B3 right before native write executes.
            plat.native_revision.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }));
        let env_d = crate::protocol::EventEnvelope::encode_content(msg_d, ts_d, body_d.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 6, env_d).unwrap())
            .await
            .unwrap();
        let eager_ack_d = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eager_ack_d.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            0,
            "local copy landing after upgrade claim and before native write must win CAS and protect B3"
        );

        // Case 1d (Happy path): Offer E is STILL the current OS promise -> eager upgrade MUST succeed!
        let msg_e = crate::protocol::MessageId([0xb4; 16]);
        let ts_e = crate::protocol::unix_timestamp_ms();
        let body_e = "E".repeat(70 * 1024);
        let offer_e = ClipboardOffer {
            offer_id: msg_e,
            timestamp_ms: ts_e,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_e.len() as u64,
            content_digest: *blake3::hash(body_e.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 7, offer_e.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_e = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_e.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );
        let env_e = crate::protocol::EventEnvelope::encode_content(msg_e, ts_e, body_e.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 8, env_e).unwrap())
            .await
            .unwrap();
        let eager_ack_e = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eager_ack_e.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            1,
            "unchanged current OS promise must still upgrade cleanly via eager path"
        );

        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn reverse_eager_commit_deduplicates_later_lazy_offer_for_text_and_composite_even_after_re_enabling_lazy(
    ) {
        use tailsync_core::composite::{Completeness, Mime, PortableBundle, Representation};
        use tailsync_core::protocol::composite::{AckResult, CompositeAck};
        use tailsync_core::protocol::lazy::{
            ClipboardOffer, ClipboardOfferAck, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
            LAZY_OFFER_TTL_MS,
        };
        use tailsync_core::sync::SyncPlatform;

        let root = std::env::temp_dir().join(format!(
            "tailsync-r4-rev-dedup-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test_composite(&root.join("db")).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();

        // Start with lazy disabled!
        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: false,
            ..Default::default()
        };
        raw_settings.trusted_peer_keys.insert(
            "client-r4-rev-dedup".into(),
            client_identity.public_key_base64(),
        );
        raw_settings
            .enabled_peers
            .insert("client-r4-rev-dedup".into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));

        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());
        let lazy_mgr = sync_engine.lock().await.lazy_clipboard();

        let register_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_hook = register_calls.clone();
        let mgr_for_hook = lazy_mgr.clone();
        let plat_for_hook = platform.clone();
        let _hook_guard = crate::lazy_clipboard::install_test_register_override(
            move |offer, peer, dev, _expected_revision| {
                calls_for_hook.fetch_add(1, Ordering::SeqCst);
                let mgr = mgr_for_hook.clone();
                let plat = plat_for_hook.clone();
                async move {
                    let reg = mgr.begin_registration(offer, peer, dev, [0xcc; 16]);
                    plat.native_revision.fetch_add(1, Ordering::SeqCst);
                    assert!(mgr.commit_registration(reg, plat.clipboard_revision()));
                    Ok(LazyOfferAckStatus::Accepted)
                }
            },
        )
        .await;

        let (client_io, server_io) = tokio::io::duplex(512 * 1024);
        let server_identity1 = server_identity.clone();
        let server_sync = sync_engine.clone();
        let server_db = database.clone();
        let server_settings = settings.clone();
        let server = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io,
                &server_identity1,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: true,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49162".parse().unwrap()),
                server_sync,
                server_db,
                server_settings,
                None,
                None,
            )
            .await
            .unwrap();
        });

        let mut client = secure::connect_with_capabilities(
            client_io,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client-r4-rev-dedup".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: true,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();

        // 1. Text: Offer rejected (lazy off) -> eager TextPayload commits (ACK lost) -> enable lazy
        //    + user copies B -> same-ID Offer MUST return terminal Accepted with 0 register calls!
        let msg_text = crate::protocol::MessageId([0xc1; 16]);
        let ts_text = crate::protocol::unix_timestamp_ms();
        let body_text = "T".repeat(70 * 1024);
        let offer_text = ClipboardOffer {
            offer_id: msg_text,
            timestamp_ms: ts_text,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_text.len() as u64,
            content_digest: *blake3::hash(body_text.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 1, offer_text.encode().unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        let rej_text = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&rej_text.payload).unwrap().status,
            LazyOfferAckStatus::Rejected
        );
        let env_text =
            crate::protocol::EventEnvelope::encode_content(msg_text, ts_text, body_text.as_bytes());
        client
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 2, env_text).unwrap())
            .await
            .unwrap();
        let ack_text = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack_text.command, Command::EventAck);
        assert_eq!(platform.text_writes.load(Ordering::SeqCst), 1);

        // User copies B locally & re-enables lazy clipboard.
        platform.native_revision.fetch_add(1, Ordering::SeqCst);
        settings.lock().await.lazy_clipboard_enabled = true;

        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 3, offer_text.encode().unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        let dup_text_ack = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&dup_text_ack.payload)
                .unwrap()
                .status,
            LazyOfferAckStatus::Accepted
        );
        assert_eq!(
            register_calls.load(Ordering::SeqCst),
            0,
            "same-ID lazy offer after eager text commit MUST NOT re-register on OS clipboard"
        );
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );

        // 2. Composite: disable lazy -> Offer rejected -> eager CompositePayload commits -> enable
        //    lazy + user copies B2 -> same-ID Offer MUST return terminal Accepted with 0 register calls!
        settings.lock().await.lazy_clipboard_enabled = false;
        let msg_comp = crate::protocol::MessageId([0xc2; 16]);
        let ts_comp = crate::protocol::unix_timestamp_ms();
        let bundle_comp = PortableBundle {
            representations: vec![
                Representation {
                    mime: Mime::Text,
                    bytes: b"comp-body".to_vec(),
                },
                Representation {
                    mime: Mime::Html,
                    bytes: b"<i>comp-body</i>".to_vec(),
                },
            ],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        let wire_comp = bundle_comp.encode().unwrap();
        let offer_comp = ClipboardOffer {
            offer_id: msg_comp,
            timestamp_ms: ts_comp,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Composite,
            formats: LazyFormatMask::from_bits(LazyFormatMask::PLAIN_TEXT | LazyFormatMask::HTML)
                .unwrap(),
            total_bytes: wire_comp.len() as u64,
            content_digest: *blake3::hash(&wire_comp).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 4, offer_comp.encode().unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        let rej_comp = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&rej_comp.payload).unwrap().status,
            LazyOfferAckStatus::Rejected
        );
        let env_comp =
            crate::protocol::EventEnvelope::encode_content(msg_comp, ts_comp, &wire_comp);
        if client.negotiated_capabilities().composite_clipboard {
            client
                .write_frame(&Frame::try_new(Command::CompositePayload, 0, 5, env_comp).unwrap())
                .await
                .unwrap();
            let ack_comp = timeout(Duration::from_secs(3), client.read_frame())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(ack_comp.command, Command::CompositeAck);
            assert_eq!(
                CompositeAck::decode(&ack_comp.payload).unwrap().result,
                AckResult::Applied
            );
        } else {
            let source_id = secure::fingerprint(client_identity.public_key());
            let (gen_now, rev_now) = {
                let e = sync_engine.lock().await;
                (e.clipboard_generation(), e.clipboard_revision())
            };
            let direct_ack = tailsync_core::peer::composite_receiver::receive_assembled(
                crate::protocol::EventEnvelope::decode(&env_comp).unwrap(),
                source_id,
                "client".into(),
                *blake3::hash(client_identity.public_key()).as_bytes(),
                gen_now,
                rev_now,
                u16::MAX,
                sync_engine.clone(),
                database.clone(),
                Arc::new(|| true),
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(direct_ack.result, AckResult::Applied);
        }
        assert_eq!(platform.composite_writes.load(Ordering::SeqCst), 1);

        // User copies B2 & re-enables lazy clipboard.
        platform.native_revision.fetch_add(1, Ordering::SeqCst);
        settings.lock().await.lazy_clipboard_enabled = true;

        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 6, offer_comp.encode().unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        let dup_comp_ack = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&dup_comp_ack.payload)
                .unwrap()
                .status,
            LazyOfferAckStatus::Accepted
        );
        assert_eq!(
            register_calls.load(Ordering::SeqCst),
            0,
            "same-ID lazy offer after eager composite commit MUST NOT re-register on OS clipboard"
        );
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            2
        );

        // 3. Brand-new never-received event MUST still register normally!
        let msg_new = crate::protocol::MessageId([0xc3; 16]);
        let offer_new = ClipboardOffer {
            offer_id: msg_new,
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_text.len() as u64,
            content_digest: *blake3::hash(body_text.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 7, offer_new.encode().unwrap())
                    .unwrap(),
            )
            .await
            .unwrap();
        let new_ack = timeout(Duration::from_secs(3), client.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&new_ack.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );
        assert_eq!(register_calls.load(Ordering::SeqCst), 1);

        drop(client);
        timeout(Duration::from_secs(2), server)
            .await
            .unwrap()
            .unwrap();

        // 4. Simulate daemon restart (brand-new SyncEngine with EMPTY in-memory seen/lazy tables):
        //    retrying BOTH msg_text and msg_comp as ClipboardOffer MUST STILL return terminal
        //    Accepted with 0 additional register calls thanks to the durable EffectJournal!
        let fresh_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        fresh_engine.lock().await.set_platform(platform.clone());
        let (client_io2, server_io2) = tokio::io::duplex(256 * 1024);
        let server_identity2 = server_identity.clone();
        let server_db2 = database.clone();
        let server_settings2 = settings.clone();
        let server2 = tokio::spawn(async move {
            let (_, pairing_window) = watch::channel(false);
            let accepted = secure::accept_with_pairing_window_and_capabilities(
                server_io2,
                &server_identity2,
                secure::PeerIdentity {
                    hostname: "server".into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: None,
                },
                pairing_window,
                secure::CapabilitySwitches {
                    file_sliding_window: false,
                    image_compressed_chunks: false,
                    pairing_commit_proof: false,
                    composite_clipboard: true,
                    lazy_clipboard: true,
                },
            )
            .await
            .unwrap();
            handle_accepted_connection(
                accepted,
                InboundSource::Tcp("127.0.0.1:49165".parse().unwrap()),
                fresh_engine,
                server_db2,
                server_settings2,
                None,
                None,
            )
            .await
            .unwrap();
        });
        let mut client2 = secure::connect_with_capabilities(
            client_io2,
            &client_identity,
            secure::PeerIdentity {
                hostname: "client-r4-rev-dedup".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            "server",
            &expected_server_key,
            secure::CapabilitySwitches {
                file_sliding_window: false,
                image_compressed_chunks: false,
                pairing_commit_proof: false,
                composite_clipboard: true,
                lazy_clipboard: true,
            },
        )
        .await
        .unwrap();
        for (seq, retry_offer) in [(1u32, offer_text), (2u32, offer_comp)] {
            client2
                .write_frame(
                    &Frame::try_new(
                        Command::ClipboardOffer,
                        0,
                        seq,
                        retry_offer.encode().unwrap(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            let ack = timeout(Duration::from_secs(3), client2.read_frame())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                ClipboardOfferAck::decode(&ack.payload).unwrap().status,
                LazyOfferAckStatus::Accepted
            );
        }
        assert_eq!(
            register_calls.load(Ordering::SeqCst),
            1,
            "durable EffectJournal must deduplicate eager->lazy retries even after restart"
        );
        drop(client2);
        timeout(Duration::from_secs(2), server2)
            .await
            .unwrap()
            .unwrap();

        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lazy_concurrent_eager_upgrade_inflight_does_not_ack_before_settlement_and_delivers_after_no_effect_abort(
    ) {
        use tailsync_core::protocol::lazy::{
            ClipboardOffer, ClipboardOfferAck, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
            LAZY_OFFER_TTL_MS,
        };
        use tailsync_core::sync::SyncPlatform;

        let root = std::env::temp_dir().join(format!(
            "tailsync-r4-inflight-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
        ));
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let expected_server_key = server_identity.public_key().to_vec();

        let mut raw_settings = crypto::Settings {
            sync_enabled: true,
            lazy_clipboard_enabled: true,
            ..Default::default()
        };
        raw_settings.trusted_peer_keys.insert(
            "client-r4-inflight".into(),
            client_identity.public_key_base64(),
        );
        raw_settings
            .enabled_peers
            .insert("client-r4-inflight".into(), true);
        let settings = Arc::new(Mutex::new(raw_settings));

        let platform = Arc::new(RecordingPlatform::default());
        let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
        sync_engine.lock().await.set_platform(platform.clone());
        let lazy_mgr = sync_engine.lock().await.lazy_clipboard();

        let racing_id = crate::protocol::MessageId([0xd3; 16]);
        let registration_started = Arc::new(tokio::sync::Notify::new());
        let release_registration = Arc::new(tokio::sync::Notify::new());
        let started_for_hook = registration_started.clone();
        let release_for_hook = release_registration.clone();
        let mgr_for_hook = lazy_mgr.clone();
        let plat_for_hook = platform.clone();
        let _hook_guard = crate::lazy_clipboard::install_test_register_override(
            move |offer, peer, dev, _expected_revision| {
                let mgr = mgr_for_hook.clone();
                let plat = plat_for_hook.clone();
                let registration_started = started_for_hook.clone();
                let release_registration = release_for_hook.clone();
                async move {
                    if offer.offer_id == racing_id {
                        registration_started.notify_one();
                        release_registration.notified().await;
                    }
                    let reg = mgr.begin_registration(offer, peer, dev, [0xdd; 16]);
                    plat.native_revision.fetch_add(1, Ordering::SeqCst);
                    assert!(mgr.commit_registration(reg, plat.clipboard_revision()));
                    Ok(LazyOfferAckStatus::Accepted)
                }
            },
        )
        .await;

        let spawn_session = |port: u16| {
            let server_identity = server_identity.clone();
            let client_identity = client_identity.clone();
            let expected_server_key = expected_server_key.clone();
            let server_sync = sync_engine.clone();
            let server_db = database.clone();
            let server_settings = settings.clone();
            async move {
                let (client_io, server_io) = tokio::io::duplex(256 * 1024);
                let server = tokio::spawn(async move {
                    let (_, pairing_window) = watch::channel(false);
                    let accepted = secure::accept_with_pairing_window_and_capabilities(
                        server_io,
                        &server_identity,
                        secure::PeerIdentity {
                            hostname: "server".into(),
                            tailscale_ip: String::new(),
                            iroh_endpoint_id: None,
                        },
                        pairing_window,
                        secure::CapabilitySwitches {
                            file_sliding_window: false,
                            image_compressed_chunks: false,
                            pairing_commit_proof: false,
                            composite_clipboard: false,
                            lazy_clipboard: true,
                        },
                    )
                    .await
                    .unwrap();
                    handle_accepted_connection(
                        accepted,
                        InboundSource::Tcp(format!("127.0.0.1:{port}").parse().unwrap()),
                        server_sync,
                        server_db,
                        server_settings,
                        None,
                        None,
                    )
                    .await
                    .unwrap();
                });
                let client = secure::connect_with_capabilities(
                    client_io,
                    &client_identity,
                    secure::PeerIdentity {
                        hostname: "client-r4-inflight".into(),
                        tailscale_ip: String::new(),
                        iroh_endpoint_id: None,
                    },
                    "server",
                    &expected_server_key,
                    secure::CapabilitySwitches {
                        file_sliding_window: false,
                        image_compressed_chunks: false,
                        pairing_commit_proof: false,
                        composite_clipboard: false,
                        lazy_clipboard: true,
                    },
                )
                .await
                .unwrap();
                (client, server)
            }
        };

        let (mut client_a, server_a) = spawn_session(49163).await;
        let (mut client_b, server_b) = spawn_session(49164).await;

        // 1. Register Offer M on session A -> Accepted.
        let msg_m = crate::protocol::MessageId([0xd1; 16]);
        let ts_m = crate::protocol::unix_timestamp_ms();
        let body_m = "M".repeat(70 * 1024);
        let offer_m = ClipboardOffer {
            offer_id: msg_m,
            timestamp_ms: ts_m,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_m.len() as u64,
            content_digest: *blake3::hash(body_m.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client_a
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 1, offer_m.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_m = timeout(Duration::from_secs(3), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_m.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );

        // 2. Barrier inside `before_text_write`: session A claims the eager upgrade, pauses BEFORE
        //    native write, and will fail with a proven no-effect error once released!
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        *platform.before_text_write.lock().unwrap() = Some(Box::new(move |_plat| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            Err(tailsync_core::sync::WriteFailure::no_effect(
                "transient clipboard busy before write",
            ))
        }));

        let env_m = crate::protocol::EventEnvelope::encode_content(msg_m, ts_m, body_m.as_bytes());
        client_a
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 2, env_m.clone()).unwrap())
            .await
            .unwrap();
        // Wait until A has claimed the upgrade and entered native write (still 0 writes!).
        tokio::task::spawn_blocking(move || entered_rx.recv().unwrap())
            .await
            .unwrap();
        assert_eq!(platform.text_writes.load(Ordering::SeqCst), 0);

        // 3. Session B sends the SAME eager TextPayload while A is still in-flight!
        client_b
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 1, env_m).unwrap())
            .await
            .unwrap();
        // Session B MUST NOT receive a premature EventAck while A has not settled!
        let premature_b = timeout(Duration::from_millis(120), client_b.read_frame()).await;
        assert!(
            premature_b.is_err(),
            "session B MUST NOT receive premature EventAck while session A's eager upgrade has no effect yet"
        );

        // 4. Release session A so A aborts with a proven no-effect failure -> session B wakes up,
        //    claims the upgrade, writes to clipboard ONCE, commits history ONCE, and gets EventAck!
        let _ = release_tx.send(());
        let ack_b = timeout(Duration::from_secs(3), client_b.read_frame())
            .await
            .expect("session B should complete and ACK once session A aborts with no effect")
            .unwrap();
        assert_eq!(ack_b.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            1,
            "session B must deliver the event once after session A aborted with no effect"
        );
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );

        // 5. Now test A SUCCEEDING while B waits -> B must deduplicate (0 extra writes, 1 history row)!
        let msg_n = crate::protocol::MessageId([0xd2; 16]);
        let ts_n = crate::protocol::unix_timestamp_ms();
        let body_n = "N".repeat(70 * 1024);
        let offer_n = ClipboardOffer {
            offer_id: msg_n,
            timestamp_ms: ts_n,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: body_n.len() as u64,
            content_digest: *blake3::hash(body_n.as_bytes()).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        client_a
            .write_frame(
                &Frame::try_new(Command::ClipboardOffer, 0, 3, offer_n.encode().unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let ack_n_offer = timeout(Duration::from_secs(3), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&ack_n_offer.payload)
                .unwrap()
                .status,
            LazyOfferAckStatus::Accepted
        );
        let (entered2_tx, entered2_rx) = std::sync::mpsc::channel::<()>();
        let (release2_tx, release2_rx) = std::sync::mpsc::channel::<()>();
        *platform.before_text_write.lock().unwrap() = Some(Box::new(move |_plat| {
            let _ = entered2_tx.send(());
            let _ = release2_rx.recv();
            Ok(())
        }));
        let env_n = crate::protocol::EventEnvelope::encode_content(msg_n, ts_n, body_n.as_bytes());
        client_a
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 4, env_n.clone()).unwrap())
            .await
            .unwrap();
        tokio::task::spawn_blocking(move || entered2_rx.recv().unwrap())
            .await
            .unwrap();
        client_b
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 2, env_n).unwrap())
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_millis(120), client_b.read_frame())
                .await
                .is_err(),
            "session B must wait for A's real outcome before receiving EventAck"
        );
        let _ = release2_tx.send(());
        let ack_a_n = timeout(Duration::from_secs(3), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        let ack_b_n = timeout(Duration::from_secs(3), client_b.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ack_a_n.command, Command::EventAck);
        assert_eq!(ack_b_n.command, Command::EventAck);
        assert_eq!(
            platform.text_writes.load(Ordering::SeqCst),
            2,
            "when session A succeeds, waiting session B must deduplicate without a second write"
        );
        assert_eq!(
            database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            2
        );

        let racing_offer = ClipboardOffer {
            offer_id: racing_id,
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ..offer_n
        };
        client_a
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardOffer,
                    0,
                    5,
                    racing_offer.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        timeout(Duration::from_secs(3), registration_started.notified())
            .await
            .unwrap();
        let racing_envelope = crate::protocol::EventEnvelope::encode_content(
            racing_id,
            racing_offer.timestamp_ms,
            body_n.as_bytes(),
        );
        client_b
            .write_frame(&Frame::try_new(Command::TextPayload, 0, 3, racing_envelope).unwrap())
            .await
            .unwrap();
        let premature = timeout(Duration::from_millis(120), client_b.read_frame()).await;
        release_registration.notify_one();
        assert!(
            premature.is_err(),
            "eager retry must not apply while the same event's first lazy registration is open"
        );
        let offer_ack = timeout(Duration::from_secs(3), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            ClipboardOfferAck::decode(&offer_ack.payload)
                .unwrap()
                .status,
            LazyOfferAckStatus::Accepted
        );
        let eager_ack = timeout(Duration::from_secs(3), client_b.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eager_ack.command, Command::EventAck);
        assert_eq!(platform.text_writes.load(Ordering::SeqCst), 3);
        assert!(lazy_mgr.active_instance().is_none());

        let queued_offer = ClipboardOffer {
            offer_id: crate::protocol::MessageId([0xd4; 16]),
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ..racing_offer
        };
        let held = operation_lock::global()
            .acquire(operation_lock::OperationKey::new(
                secure::fingerprint(client_identity.public_key()),
                queued_offer.offer_id.as_hex(),
            ))
            .await
            .unwrap();
        client_a
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardOffer,
                    0,
                    6,
                    queued_offer.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let busy = timeout(Duration::from_secs(4), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(busy.command, Command::PeerError);
        assert!(tailsync_core::peer::delivery::peer_error_is_temporary(
            std::str::from_utf8(&busy.payload).unwrap()
        ));
        assert!(lazy_mgr.active_instance().is_none());
        drop(held);
        client_a
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardOffer,
                    0,
                    7,
                    queued_offer.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let retried = timeout(Duration::from_secs(3), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retried.command, Command::ClipboardOfferAck);
        assert_eq!(
            ClipboardOfferAck::decode(&retried.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );

        let paused_offer = ClipboardOffer {
            offer_id: crate::protocol::MessageId([0xd5; 16]),
            ..queued_offer
        };
        settings.lock().await.sync_enabled = false;
        client_a
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardOffer,
                    0,
                    8,
                    paused_offer.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let paused = timeout(Duration::from_secs(3), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            paused.command,
            Command::PeerError,
            "paused synchronization must not request an eager fallback"
        );
        assert!(tailsync_core::peer::delivery::peer_error_is_temporary(
            std::str::from_utf8(&paused.payload).unwrap()
        ));
        settings.lock().await.sync_enabled = true;
        client_a
            .write_frame(
                &Frame::try_new(
                    Command::ClipboardOffer,
                    0,
                    9,
                    paused_offer.encode().unwrap(),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        let resumed = timeout(Duration::from_secs(3), client_a.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(resumed.command, Command::ClipboardOfferAck);
        assert_eq!(
            ClipboardOfferAck::decode(&resumed.payload).unwrap().status,
            LazyOfferAckStatus::Accepted
        );

        drop(client_a);
        drop(client_b);
        timeout(Duration::from_secs(2), server_a)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(2), server_b)
            .await
            .unwrap()
            .unwrap();
        drop(database);
        std::fs::remove_dir_all(root).unwrap();
    }
}
