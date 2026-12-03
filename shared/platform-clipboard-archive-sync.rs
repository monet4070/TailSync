fn enqueue_automatic_archive(
    queue: &crate::automatic_images::AutomaticImageArchive,
    ticket: tailsync_runtime::automatic_image_archive::CaptureTicket,
    origin: tailsync_core::composite::origin::Origin,
    commit: tailsync_runtime::history::ArchiveCommit,
) {
    if queue.enqueue_captured(ticket, origin, commit.id, commit.guard)
        == tailsync_runtime::automatic_image_archive::EnqueueResult::Full
    {
        warn!("Automatic image archive queue full; images remain available for manual saving");
    }
}

struct FrozenClipboardBroadcast {
    event: network::SharedEvent,
    binding: Option<tailsync_runtime::history::ArchiveCommit>,
}

async fn freeze_composite_broadcast(
    settings: &Arc<Mutex<crypto::Settings>>,
    database: Arc<Mutex<db::HistoryDB>>,
    binding: Option<tailsync_runtime::history::ArchiveCommit>,
    payload: Arc<[u8]>,
) -> Option<FrozenClipboardBroadcast> {
    let (sync_enabled, lazy_enabled) = {
        let s = settings.lock().await;
        (s.sync_enabled, s.lazy_clipboard_enabled)
    };
    if !sync_enabled {
        return None;
    }
    // Composites carrying an already-saved archive revision (or unbound external
    // image references filtered in `build_offer_for_event`) must stay on the
    // eager composite path so follow-up `ArchiveUpdate` frames always find the
    // receiver's base history row without stalling on `BaseMissing`.
    let allow_lazy = lazy_enabled
        && !binding
            .as_ref()
            .is_some_and(tailsync_runtime::history::ArchiveCommit::has_saved_archive);
    let event = match network::SharedEvent::encode_shared_with_lazy_async(
        Command::CompositePayload,
        payload.clone(),
        allow_lazy,
        crate::lazy_clipboard::offer_store(),
    )
    .await
    {
        Ok(event) => event,
        Err(error) => {
            warn!("Skipping composite broadcast: {error}");
            tailsync_core::sync_warning::record_capture_not_shared();
            return None;
        }
    };
    let bound = match binding {
        Some(binding) => match tailsync_runtime::archive_sync::bind_local_event(
            database, binding, &event, payload,
        )
        .await
        {
            Ok(bound) => bound,
            Err(error) => {
                warn!("Archive event binding skipped: {error}");
                None
            }
        },
        None => None,
    };
    Some(FrozenClipboardBroadcast {
        event,
        binding: bound,
    })
}

async fn dispatch_composite_broadcast(
    capture: CaptureBroadcastGate,
    pool: &Arc<Mutex<network::ConnectionPool>>,
    settings: &Arc<Mutex<crypto::Settings>>,
    queue: &crate::automatic_images::AutomaticImageArchive,
    frozen: FrozenClipboardBroadcast,
) -> Option<tailsync_runtime::history::ArchiveCommit> {
    let FrozenClipboardBroadcast {
        event,
        binding: bound,
    } = frozen;
    broadcast_shared_to_peers(Some(capture), pool, settings, event, true).await;
    if let Some(commit) = &bound {
        if commit.has_saved_archive() {
            queue.committed(commit.clone());
        }
    }
    bound
}
