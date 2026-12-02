use super::{
    files_to_broadcast, outgoing_batch_failure_disposition, peer_is_transfer_eligible,
    run_outgoing_recovery_loop, run_periodic_maintenance, run_transfer_maintenance_tick,
    summarize_file_batch_failures,
    validate_prepared_batch_sources_with, validate_prepared_file_source, ClipboardEventGate,
    FileBatchDeliveryError, OutgoingBatchFailureDisposition,
    IDENTICAL_CLIPBOARD_EVENT_DEBOUNCE_MS,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::time::{Duration, Instant};

#[tokio::test]
async fn outgoing_recovery_commits_history_before_removing_completed_journal() {
    use tokio::sync::Mutex;
    let root = std::env::temp_dir().join(format!("tailsync-recovery-history-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("payload.bin");
    std::fs::write(&source, b"history recovery payload").unwrap();
    let prepared = crate::sync::prepare_file_batch(vec![source], 1).unwrap();
    let batch_id = prepared.manifest.batch_id;
    crate::sync::persist_outgoing_batch_with_identities(&prepared, &[("peer".into(), "peer-key".into())]).unwrap();
    crate::sync::mark_outgoing_peer_completed_with_identity(batch_id, "peer", "peer-key").unwrap();
    let settings = Arc::new(Mutex::new(crate::crypto::Settings {
        notifications_enabled: false,
        ..crate::crypto::Settings::default()
    }));
    let pool = Arc::new(Mutex::new(crate::network::ConnectionPool::new(
        Arc::new(crate::identity::DeviceIdentity::generate_for_test()), settings.clone(),
    )));
    let database = Arc::new(Mutex::new(crate::db::HistoryDB::open_isolated_for_test(&root.join("history")).unwrap()));
    let journal = crate::sync::load_outgoing_batches().into_iter().find(|batch| batch.batch_id() == batch_id).unwrap();
    assert!(!journal.local_history_saved);
    super::resume_outgoing_batches(
        vec![journal], Vec::new(), super::ClipboardRuntime::Headless,
        database.clone(), pool, settings,
    ).await;
    assert!(database.lock().await.has_complete_file_batch(&batch_id.as_hex()).unwrap());
    assert!(!crate::sync::load_outgoing_batches().iter().any(|batch| batch.batch_id() == batch_id));
    drop(database);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn outgoing_recovery_keeps_journal_when_local_history_fails() {
    use tokio::sync::Mutex;
    let root = std::env::temp_dir().join(format!("tailsync-recovery-missing-source-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("payload.bin");
    std::fs::write(&source, b"history recovery payload").unwrap();
    let prepared = crate::sync::prepare_file_batch(vec![source.clone()], 1).unwrap();
    let batch_id = prepared.manifest.batch_id;
    crate::sync::persist_outgoing_batch_with_identities(&prepared, &[("peer".into(), "peer-key".into())]).unwrap();
    crate::sync::mark_outgoing_peer_completed_with_identity(batch_id, "peer", "peer-key").unwrap();
    std::fs::remove_file(source).unwrap();
    let settings = Arc::new(Mutex::new(crate::crypto::Settings {
        notifications_enabled: false,
        ..crate::crypto::Settings::default()
    }));
    let pool = Arc::new(Mutex::new(crate::network::ConnectionPool::new(
        Arc::new(crate::identity::DeviceIdentity::generate_for_test()), settings.clone(),
    )));
    let database = Arc::new(Mutex::new(crate::db::HistoryDB::open_isolated_for_test(&root.join("history")).unwrap()));
    let journal = crate::sync::load_outgoing_batches().into_iter().find(|batch| batch.batch_id() == batch_id).unwrap();
    super::resume_outgoing_batches(
        vec![journal], Vec::new(), super::ClipboardRuntime::Headless,
        database.clone(), pool, settings,
    ).await;
    let restored = crate::sync::load_outgoing_batches().into_iter().find(|batch| batch.batch_id() == batch_id).unwrap();
    assert!(!restored.local_history_saved);
    assert_eq!(restored.attempt_count, 1);
    assert!(!database.lock().await.has_complete_file_batch(&batch_id.as_hex()).unwrap());
    crate::sync::remove_outgoing_batch(batch_id).unwrap();
    drop(database);
    std::fs::remove_dir_all(root).unwrap();
}

fn transfer_peer(
    enabled: bool,
    trusted: bool,
    online: bool,
) -> crate::network::tailscale::PeerInfo {
    crate::network::tailscale::PeerInfo {
        hostname: "peer".to_string(),
        tailscale_ip: "100.64.0.2".to_string(),
        online,
        enabled,
        address: "100.64.0.2:53317".to_string(),
        connection_mode: "auto".to_string(),
        trusted,
        fingerprint: String::new(),
        candidates: Vec::new(),
        current_interface: None,
        current_address: None,
        status: Default::default(),
    }
}
#[test]
fn consecutive_native_events_for_identical_content_are_debounced() {
    let mut gate = ClipboardEventGate::default();
    let first = Instant::now();

    assert!(gate.should_process(true, true, first));
    assert!(!gate.should_process(false, true, first + Duration::from_millis(100)));
    assert!(gate.should_process(
        false,
        true,
        first + Duration::from_millis(IDENTICAL_CLIPBOARD_EVENT_DEBOUNCE_MS)
    ));
    assert!(!gate.should_process(false, false, first + Duration::from_secs(2)));
}

#[test]
fn changed_content_bypasses_the_native_event_debounce() {
    let mut gate = ClipboardEventGate::default();
    let first = Instant::now();

    assert!(gate.should_process(true, true, first));
    assert!(gate.should_process(true, true, first + Duration::from_millis(10)));
}

#[test]
fn immediate_transfers_require_enabled_trusted_peers_with_a_route() {
    assert!(peer_is_transfer_eligible(&transfer_peer(true, true, true)));
    assert!(!peer_is_transfer_eligible(&transfer_peer(
        false, true, true
    )));
    assert!(!peer_is_transfer_eligible(&transfer_peer(
        true, false, true
    )));
    assert!(peer_is_transfer_eligible(&transfer_peer(true, true, false)));
}

#[test]
fn iroh_node_ids_are_valid_broadcast_targets_without_ip_parsing() {
    let mut peer = transfer_peer(true, true, false);
    peer.address = "7f5a1b2c3d4e5f60718293a4b5c6d7e8".into();
    peer.candidates = vec![crate::network::PeerCandidate::new(
        crate::network::ConnectionInterface::Iroh,
        peer.address.clone(),
    )];
    assert!(peer_is_transfer_eligible(&peer));
}

#[test]
fn file_batch_failures_are_summarized_once() {
    assert_eq!(
        summarize_file_batch_failures(&[(
            "Mac".into(),
            FileBatchDeliveryError::Retryable("connection lost".into()),
        )]),
        "File transfer to Mac failed: connection lost"
    );
    assert_eq!(
        summarize_file_batch_failures(&[
            (
                "Mac".into(),
                FileBatchDeliveryError::Retryable("connection lost".into()),
            ),
            (
                "Laptop".into(),
                FileBatchDeliveryError::Retryable("timed out".into()),
            ),
        ]),
        "File transfer failed on 2 devices: Mac, Laptop"
    );
}

#[test]
fn permanent_source_failure_retires_the_outgoing_batch() {
    let missing_source = vec![(
        "Mac".into(),
        FileBatchDeliveryError::SourceUnavailable(
            "Cannot re-open /tmp/deleted.png: No such file or directory (os error 2)".into(),
        ),
    )];
    assert_eq!(
        outgoing_batch_failure_disposition(&missing_source),
        OutgoingBatchFailureDisposition::Retire
    );

    let transient_transport = vec![(
        "Mac".into(),
        FileBatchDeliveryError::Retryable("connection lost".into()),
    )];
    assert_eq!(
        outgoing_batch_failure_disposition(&transient_transport),
        OutgoingBatchFailureDisposition::Retry
    );
}

#[tokio::test]
async fn outgoing_recovery_retries_pending_work_after_the_peer_returns() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let recovery_attempts = attempts.clone();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);

    let worker = tokio::spawn(run_outgoing_recovery_loop(
        shutdown_rx,
        Duration::from_millis(1),
        Duration::from_secs(60),
        move || {
            let attempts = recovery_attempts.clone();
            async move {
                // The first pass models the receiver being offline. Keeping
                // the journal pending must schedule a second pass, where the
                // peer has returned and the transfer succeeds.
                attempts.fetch_add(1, Ordering::SeqCst) == 0
            }
        },
    ));

    tokio::time::timeout(Duration::from_millis(250), async {
        while attempts.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("recovery worker did not retry pending work");
    shutdown_tx.send(true).unwrap();
    worker.await.unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
}

#[test]
fn source_validation_is_shared_for_one_two_and_eight_peers() {
    let root = std::env::temp_dir().join(format!(
        "tailsync-shared-source-validation-{:016x}",
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let first = root.join("first.bin");
    let second = root.join("second.bin");
    std::fs::write(&first, b"first").unwrap();
    std::fs::write(&second, b"second").unwrap();
    let prepared = crate::sync::prepare_file_batch(vec![first, second], 1).unwrap();
    for peer_count in [1, 2, 8] {
        let calls = AtomicUsize::new(0);
        let validated = validate_prepared_batch_sources_with(Arc::new(prepared.clone()), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
        let peer_views = (0..peer_count)
            .map(|_| validated.clone())
            .collect::<Vec<_>>();

        assert_eq!(peer_views.len(), peer_count);
        assert_eq!(peer_views[0].file_count(), prepared.files.len());
        assert_eq!(calls.load(Ordering::SeqCst), prepared.files.len());
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn shared_source_validation_rejects_changes_and_missing_files() {
    let root = std::env::temp_dir().join(format!(
        "tailsync-shared-source-mutation-{:016x}",
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let changed = root.join("changed.bin");
    let missing = root.join("missing.bin");
    std::fs::write(&changed, b"first").unwrap();
    std::fs::write(&missing, b"second").unwrap();
    let prepared = crate::sync::prepare_file_batch(vec![changed.clone(), missing.clone()], 1).unwrap();

    std::fs::write(&changed, b"other").unwrap();
    let changed_error = validate_prepared_batch_sources_with(
        Arc::new(prepared.clone()),
        validate_prepared_file_source,
    )
    .unwrap_err();
    assert!(matches!(changed_error, FileBatchDeliveryError::SourceUnavailable(_)));

    std::fs::write(&changed, b"first").unwrap();
    let missing_prepared =
        crate::sync::prepare_file_batch(vec![missing.clone()], 2).unwrap();
    std::fs::remove_file(&missing).unwrap();
    let missing_error = validate_prepared_batch_sources_with(
        Arc::new(missing_prepared),
        validate_prepared_file_source,
    )
    .unwrap_err();
    assert!(matches!(missing_error, FileBatchDeliveryError::SourceUnavailable(_)));

    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn periodic_maintenance_runs_and_stops_on_shutdown() {
    let runs = Arc::new(AtomicUsize::new(0));
    let runs_for_worker = runs.clone();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(run_periodic_maintenance(
        shutdown_rx,
        Duration::from_millis(1),
        move || {
            let runs = runs_for_worker.clone();
            async move {
                if runs.fetch_add(1, Ordering::SeqCst) >= 1 {
                    // The test controls shutdown below; this branch simply
                    // proves one slow callback does not create overlap.
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
        },
    ));

    tokio::time::timeout(Duration::from_millis(250), async {
        while runs.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("periodic maintenance did not run twice");
    shutdown_tx.send(true).unwrap();
    worker.await.unwrap();
    let completed = runs.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(runs.load(Ordering::SeqCst), completed);
}

#[test]
fn repeated_native_events_for_a_managed_file_never_broadcast() {
    let managed_directory = std::path::PathBuf::from("tailsync-data/clipboard-files");
    let path = managed_directory.join("transfer/report.pdf");
    let paths = vec![path.clone()];

    assert!(files_to_broadcast(&paths, &managed_directory).is_empty());
    assert!(files_to_broadcast(&paths, &managed_directory).is_empty());
}

#[test]
fn user_owned_file_is_still_broadcast() {
    let managed_directory = std::path::PathBuf::from("tailsync-data/clipboard-files");
    let path = std::path::PathBuf::from("documents/report.pdf");

    assert_eq!(
        files_to_broadcast(std::slice::from_ref(&path), &managed_directory),
        vec![path]
    );
}

#[test]
fn managed_directory_name_prefix_is_not_treated_as_managed() {
    let managed_directory = std::path::PathBuf::from("tailsync-data/clipboard-files");
    let path = std::path::PathBuf::from("tailsync-data/clipboard-files-export/report.pdf");

    assert_eq!(
        files_to_broadcast(std::slice::from_ref(&path), &managed_directory),
        vec![path]
    );
}

#[test]
fn canonical_alias_of_a_managed_file_is_not_broadcast() {
    let root = std::env::temp_dir().join(format!(
        "tailsync-managed-path-test-{:016x}",
        rand::random::<u64>()
    ));
    let actual_managed_directory = root.join("clipboard-files");
    let managed_directory = root.join("alias/../clipboard-files");
    std::fs::create_dir_all(root.join("alias")).unwrap();
    let transfer_directory = actual_managed_directory.join("transfer");
    std::fs::create_dir_all(&transfer_directory).unwrap();
    let file = transfer_directory.join("report.pdf");
    std::fs::write(&file, b"report").unwrap();

    assert!(files_to_broadcast(&[file], &managed_directory).is_empty());

    std::fs::remove_dir_all(root).unwrap();
}

/// S5-P2-1: the resident maintenance task must actually reconcile orphaned payload
/// files against the rows that still exist — a committed row delete is not evidence
/// that its payload left the disk.
#[tokio::test]
async fn transfer_maintenance_tick_sweeps_aged_orphaned_payloads() {
    use crate::db::HistoryDB;
    use tokio::sync::Mutex;

    // The storage root is process-global, so serialize this with a local lock.
    let _guard = storage_root_lock().lock().await;

    let original = crate::db::get_storage_dir();
    let root = std::env::temp_dir().join(format!(
        "tailsync-maintenance-sweep-{:016x}",
        rand::random::<u64>()
    ));
    crate::db::configure_storage_dir(Some(&root)).unwrap();
    let database = Arc::new(Mutex::new(HistoryDB::new().unwrap()));

    let payload_dir = root.join("file-history");
    std::fs::create_dir_all(&payload_dir).unwrap();
    let orphan = payload_dir.join("orphan.bin");
    std::fs::write(&orphan, b"orphan").unwrap();
    let aged = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    std::fs::File::options()
        .write(true)
        .open(&orphan)
        .unwrap()
        .set_modified(aged)
        .unwrap();

    run_transfer_maintenance_tick(&database).await;

    assert!(
        !orphan.exists(),
        "the maintenance tick must sweep an aged orphaned payload"
    );
    drop(database);
    crate::db::configure_storage_dir(Some(&original)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// The storage root is process-global, so every test that reconfigures it must take
/// this lock; a per-test lock would let two tests clobber each other's root.
fn storage_root_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Shared setup for the batch-admission invariants: a process-global storage root,
/// a database and an engine, plus two 4 MiB manifests.
#[allow(clippy::type_complexity)]
fn admission_fixture() -> (
    std::path::PathBuf,
    std::path::PathBuf,
    Arc<tokio::sync::Mutex<crate::db::HistoryDB>>,
    Arc<tokio::sync::Mutex<crate::sync::SyncEngine>>,
    crate::sync::FileBatchManifest,
    crate::sync::FileBatchManifest,
    crate::secure::PeerIdentity,
) {
    use crate::db::HistoryDB;
    use crate::secure::PeerIdentity;
    use tokio::sync::Mutex;

    let original = crate::db::get_storage_dir();
    let root =
        std::env::temp_dir().join(format!("tailsync-admission-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&root).unwrap();
    crate::db::configure_storage_dir(Some(&root)).unwrap();
    let database = Arc::new(Mutex::new(HistoryDB::new().unwrap()));
    let sync_engine = Arc::new(Mutex::new(crate::sync::SyncEngine::new()));

    const BATCH_BYTES: usize = 4 * 1024 * 1024;
    let manifest_for = |fill: u8, name: &str| {
        let source = root.join(name);
        std::fs::write(&source, vec![fill; BATCH_BYTES]).unwrap();
        crate::sync::prepare_file_batch(vec![source], 1)
            .unwrap()
            .manifest
    };
    let manifest_a = manifest_for(0xA1, "a.bin");
    let manifest_b = manifest_for(0xB2, "b.bin");

    let peer = PeerIdentity {
        hostname: "peer".to_string(),
        tailscale_ip: String::new(),
        iroh_endpoint_id: None,
    };
    (
        original,
        root,
        database,
        sync_engine,
        manifest_a,
        manifest_b,
        peer,
    )
}

async fn admit(
    database: &Arc<tokio::sync::Mutex<crate::db::HistoryDB>>,
    sync_engine: &Arc<tokio::sync::Mutex<crate::sync::SyncEngine>>,
    manifest: &crate::sync::FileBatchManifest,
    peer: &crate::secure::PeerIdentity,
) -> Result<crate::network::BatchAdmission, String> {
    crate::network::admit_incoming_file_batch(
        manifest,
        peer,
        "device-fingerprint",
        sync_engine,
        database,
        1,
    )
    .await
}

/// S4-P1-3: admission must be serialized by the shared admission lock. The lock is
/// what makes the pending-byte accounting below sound, because the read and the
/// reservation have to happen without another admission in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_batch_admission_waits_for_the_shared_admission_lock() {
    use crate::network::BatchAdmission;

    let _guard = storage_root_lock().lock().await;

    let (original, root, database, sync_engine, manifest_a, _b, peer) = admission_fixture();
    database.lock().await.set_storage_quota(6 * 1024 * 1024);

    // Hold the admission lock as an in-flight admission would, and wait for the
    // holder to confirm it has the lock: relying on a fixed sleep would let a slow
    // scheduler run the admission first and make the measurement meaningless.
    let holding = Arc::new(tokio::sync::Notify::new());
    let holding_for_holder = holding.clone();
    let holder = tokio::spawn(async move {
        let _in_flight = crate::sync::file_batch_admission_lock().lock().await;
        holding_for_holder.notify_one();
        tokio::time::sleep(Duration::from_millis(300)).await;
    });
    holding.notified().await;

    let started = Instant::now();
    let result = admit(&database, &sync_engine, &manifest_a, &peer).await;
    let waited = started.elapsed();
    holder.await.unwrap();

    assert!(
        matches!(result, Ok(BatchAdmission::Admitted)),
        "the batch should still be admitted once the lock is free: {result:?}"
    );
    assert!(
        waited >= Duration::from_millis(200),
        "admission must wait for the shared admission lock, but returned after {waited:?}"
    );

    drop(database);
    crate::db::configure_storage_dir(Some(&original)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// S4-P1-3: with admissions serialized, the pending bytes of an already admitted
/// batch must be counted, so a second batch cannot claim the same space.
#[tokio::test]
async fn a_second_batch_cannot_claim_space_reserved_by_the_first() {
    use crate::network::BatchAdmission;

    let _guard = storage_root_lock().lock().await;

    let (original, root, database, sync_engine, manifest_a, manifest_b, peer) = admission_fixture();
    // Fits one 4 MiB batch plus the database, but not two.
    database.lock().await.set_storage_quota(6 * 1024 * 1024);

    let first = admit(&database, &sync_engine, &manifest_a, &peer).await;
    assert!(
        matches!(first, Ok(BatchAdmission::Admitted)),
        "the first batch should fit the quota: {first:?}"
    );

    let second = admit(&database, &sync_engine, &manifest_b, &peer).await;
    assert!(
        matches!(second, Ok(BatchAdmission::Rejected(_))),
        "the second batch must not claim the space the first reserved: {second:?}"
    );

    drop(database);
    crate::db::configure_storage_dir(Some(&original)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// S4-P1-3: the admission lock must already be held when the batch state is read,
/// not only around the reservation. Otherwise two concurrent batches can both read
/// `pending_bytes == 0` and both reserve — the exact double-claim this item is about.
#[tokio::test]
async fn the_admission_lock_is_held_while_the_batch_state_is_read() {
    use crate::network::{admit_incoming_file_batch, ADMISSION_LOCK_COVERAGE_VIOLATIONS};

    let _guard = storage_root_lock().lock().await;
    let (original, root, database, sync_engine, manifest_a, _manifest_b, peer) =
        admission_fixture();
    database.lock().await.set_storage_quota(6 * 1024 * 1024);

    let before = ADMISSION_LOCK_COVERAGE_VIOLATIONS.load(Ordering::SeqCst);
    let _ = admit_incoming_file_batch(
        &manifest_a,
        &peer,
        "device-fingerprint",
        &sync_engine,
        &database,
        1,
    )
    .await;
    let after = ADMISSION_LOCK_COVERAGE_VIOLATIONS.load(Ordering::SeqCst);

    assert_eq!(
        after, before,
        "the admission lock must be held while the batch state is read, not only around the reservation"
    );

    drop(database);
    crate::db::configure_storage_dir(Some(&original)).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn production_fanout_and_resume_reuse_source_hashes_and_check_completion() {
    use tailsync_core::peer::{delivery::PendingFrame, pool::PoolSender, types::{DeliveryReceipt, ResolvedTarget}};
    use crate::{crypto::Settings, identity::DeviceIdentity, protocol::Command};
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    for peer_count in [1, 2, 8] {
        for change_after_transfer in [false, true] {
            let root = std::env::temp_dir().join(format!("tailsync-fanout-gate-{}", rand::random::<u64>()));
            std::fs::create_dir_all(&root).unwrap();
            let source = root.join("source.bin"); std::fs::write(&source, b"initial bytes").unwrap();
            let prepared = Arc::new(crate::sync::prepare_file_batch(vec![source.clone()], 1).unwrap());
            let identity = Arc::new(DeviceIdentity::generate_for_test());
            let mut settings = Settings::default();
            let key = STANDARD.encode(identity.public_key());
            let mut peers = Vec::new();
            for index in 0..peer_count { let mut peer = transfer_peer(true, true, true); peer.hostname = format!("peer-{index}"); peer.address = "192.168.1.2".into(); peer.tailscale_ip = peer.address.clone(); peer.candidates = vec![tailsync_core::peer::types::PeerCandidate::new(tailsync_core::peer::types::ConnectionInterface::Lan, peer.address.clone())]; settings.trusted_peer_keys.insert(peer.hostname.clone(), key.clone()); peers.push(peer); }
            let pool = Arc::new(tokio::sync::Mutex::new(crate::network::ConnectionPool::new(identity, Arc::new(tokio::sync::Mutex::new(settings)))));
            let mut pumps = Vec::new();
            for peer in &peers {
                let (priority, mut priority_rx) = tokio::sync::mpsc::channel(64);
                let (bulk, mut bulk_rx) = tokio::sync::mpsc::channel(64);
                let (shutdown, mut shutdown_rx) = tokio::sync::watch::channel(false);
                let sender = PoolSender::new(priority, bulk, shutdown);
                pool.lock().await.insert_file_sender(ResolvedTarget::Tcp("192.168.1.2:19890".parse().unwrap()), peer.hostname.clone(), sender);
                let source = source.clone();
                pumps.push(tokio::spawn(async move {
                    let mut resumed = false;
                    loop {
                        let queued = tokio::select! { biased; _ = shutdown_rx.changed() => break,
                            frame = priority_rx.recv() => frame, frame = bulk_rx.recv() => frame };
                        let Some(queued) = queued else { break; };
                        let mut receipt = DeliveryReceipt::default();
                        match queued.command() {
                            Command::FileMeta => { receipt.next_offset = Some(0); },
                            Command::FileChunk => {
                                let chunk = crate::protocol::FileChunkPayload::decode(&queued.payload().unwrap()).unwrap();
                                if !resumed { resumed = true; receipt.resume_required = true; receipt.next_offset = Some(0); }
                                else { receipt.next_offset = Some(chunk.offset + chunk.data.len() as u64); }
                            },
                            Command::FileBatchComplete if change_after_transfer => { std::fs::write(&source, b"changed bytes").unwrap(); },
                            _ => {},
                        }
                        PendingFrame::new(queued, 1).complete(Ok(receipt));
                    }
                    assert!(resumed, "production restart path was not exercised");
                }));
            }
            let (delivered, failures) = super::transfer::deliver_prepared_batch_to_peers(prepared.clone(), peers, pool.clone()).await;
            if change_after_transfer { assert!(delivered.is_empty()); assert_eq!(failures.len(), peer_count); }
            else { assert_eq!(delivered.len(), peer_count); assert!(failures.is_empty()); }
            assert_eq!(crate::sync::source_hash_reads_for_test(&prepared.files[0].path), if change_after_transfer { 2 } else { 3 }, "hash passes grew with peers/restarts");
            pool.lock().await.disconnect_all(); for pump in pumps { pump.await.unwrap(); }
            std::fs::remove_dir_all(root).unwrap();
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn production_admission_and_gc_run_storage_work_off_the_async_thread() {
    let _guard = storage_root_lock().lock().await;
    let (original, root, database, engine, manifest, _other, peer) = admission_fixture();
    let async_thread = std::thread::current().id();
    let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = observed.clone();
    database.lock().await.observe_storage_work_for_test(Arc::new(move |operation| {
        assert_ne!(std::thread::current().id(), async_thread, "{operation} blocked the async executor");
        capture.lock().unwrap().push(operation);
    }));
    assert!(matches!(admit(&database, &engine, &manifest, &peer).await.unwrap(), crate::network::BatchAdmission::Admitted));
    super::run_transfer_maintenance_tick(&database).await;
    let calls = observed.lock().unwrap().clone();
    assert_eq!(calls, ["receipt", "quota", "gc"], "the production call sites must all be observed");
    drop(database);
    crate::db::configure_storage_dir(Some(&original)).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn lazy_enabled_file_batches_retain_durable_24h_manifest_across_restart_mutation_and_legacy_peers() {
    use std::collections::HashMap;
    use tailsync_core::peer::{
        delivery::PendingFrame,
        pool::PoolSender,
        types::{DeliveryReceipt, ResolvedTarget},
    };
    use tokio::sync::Mutex;
    use crate::protocol::Command;

    let _guard = storage_root_lock().lock().await;
    let original = crate::db::get_storage_dir();
    let root = std::env::temp_dir().join(format!(
        "tailsync-lazy-file-durable-{}-{:08x}",
        std::process::id(),
        rand::random::<u32>()
    ));
    let storage_dir = root.join("storage");
    std::fs::create_dir_all(&storage_dir).unwrap();
    crate::db::configure_storage_dir(Some(&storage_dir)).unwrap();

    let source_path = root.join("archive.bin");
    std::fs::write(&source_path, vec![0x5a; 4096]).unwrap();

    let peer_identity = crate::identity::DeviceIdentity::generate_for_test();
    let peer_hostname = "legacy-or-offline-peer".to_string();
    let peer_fp = peer_identity.fingerprint();

    let mut raw_settings = crate::crypto::Settings {
        sync_enabled: true,
        lazy_clipboard_enabled: true,
        ..Default::default()
    };
    raw_settings
        .trusted_peer_keys
        .insert(peer_hostname.clone(), peer_identity.public_key_base64());
    raw_settings.enabled_peers.insert(peer_hostname.clone(), true);
    raw_settings.trusted_peer_addresses.insert(
        peer_hostname.clone(),
        HashMap::from([("lan".to_string(), "192.168.1.99".to_string())]),
    );
    raw_settings
        .paired_peer_endpoints
        .insert(peer_hostname.clone(), "192.168.1.99".into());

    let settings = Arc::new(Mutex::new(raw_settings));
    let database = Arc::new(Mutex::new(
        crate::db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
    ));
    let local_identity = Arc::new(crate::identity::DeviceIdentity::generate_for_test());
    let pool = Arc::new(Mutex::new(crate::network::ConnectionPool::new(
        local_identity,
        settings.clone(),
    )));

    // Attach a mock peer sender that fails file transfer (simulating restart/offline
    // before file bytes complete) and asserts NO ClipboardOffer is ever emitted for files.
    let (priority_tx, mut priority_rx) = tokio::sync::mpsc::channel(32);
    let (bulk_tx, mut bulk_rx) = tokio::sync::mpsc::channel(32);
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    let sender = PoolSender::new(priority_tx, bulk_tx, shutdown_tx);
    pool.lock().await.insert_file_sender(
        ResolvedTarget::Tcp("192.168.1.99:19890".parse().unwrap()),
        peer_hostname.clone(),
        sender,
    );
    let observed_commands = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_for_pump = observed_commands.clone();
    let pump = tokio::spawn(async move {
        let mut batch_id = None;
        loop {
            let queued = tokio::select! {
                biased;
                _ = shutdown_rx.changed() => break,
                f = priority_rx.recv() => f,
                f = bulk_rx.recv() => f,
            };
            let Some(queued) = queued else { break };
            let cmd = queued.command();
            observed_for_pump.lock().unwrap().push(cmd);
            if cmd == Command::FileBatchStart {
                let manifest: crate::sync::FileBatchManifest =
                    serde_json::from_slice(&queued.payload().unwrap()).unwrap();
                batch_id = Some(manifest.batch_id);
            }
            // Dropping queued frame without completion reports worker-closed retryable failure.
            drop(queued);
        }
        batch_id.expect("the test peer must receive FileBatchStart")
    });

    super::transfer::send_file_batch_to_peers(
        vec![source_path.clone()],
        1,
        None,
        super::ClipboardRuntime::Headless,
        pool.clone(),
        database.clone(),
        settings.clone(),
    )
    .await;

    pool.lock().await.disconnect_all();
    let failed_batch_id = pump.await.unwrap();

    // 1. Must use durable resumable file protocol (FileBatchStart), NEVER lazy ClipboardOffer!
    let cmds = observed_commands.lock().unwrap().clone();
    assert!(
        !cmds.contains(&Command::ClipboardOffer),
        "file batches must not use premature lazy ClipboardOffer ACKs"
    );
    assert!(
        cmds.contains(&Command::FileBatchStart),
        "file batches must stay on the resumable file-batch transfer path"
    );

    // 2. Durable outgoing manifest MUST remain persisted across a simulated restart
    //    (still listing the undelivered peer for 24h retry)!
    let persisted = crate::sync::load_outgoing_batches()
        .into_iter()
        .find(|batch| batch.batch_id() == failed_batch_id)
        .expect("the undelivered batch must keep its durable manifest");
    assert_eq!(persisted.peers, vec![peer_hostname.clone()]);
    assert_eq!(persisted.peer_fingerprints, vec![peer_fp.clone()]);
    assert!(persisted.completed_peers.is_empty());

    // 3. Mutating the source file is caught by durable revalidation (SourceUnavailable / changed).
    std::fs::write(&source_path, b"mutated-after-prepare").unwrap();
    let prepared_for_check = crate::sync::prepare_file_batch(vec![source_path.clone()], 2).unwrap();
    std::fs::write(&source_path, b"mutated-again-longer").unwrap();
    assert!(
        crate::sync::revalidate_prepared_file(&prepared_for_check.files[0]).is_err(),
        "mutated source file must fail revalidation"
    );

    // 4. Clean up durable outgoing batch, then verify a peer completing full
    //    FileBatchStart -> FileMeta -> FileChunk -> FileBatchComplete removes the
    //    durable outgoing batch only after actual file bytes are delivered!
    crate::sync::remove_outgoing_batch(failed_batch_id).unwrap();
    std::fs::write(&source_path, vec![0x3c; 2048]).unwrap();
    let (priority_tx2, mut priority_rx2) = tokio::sync::mpsc::channel(32);
    let (bulk_tx2, mut bulk_rx2) = tokio::sync::mpsc::channel(32);
    let (shutdown_tx2, mut shutdown_rx2) = tokio::sync::watch::channel(false);
    pool.lock().await.insert_file_sender(
        ResolvedTarget::Tcp("192.168.1.99:19890".parse().unwrap()),
        peer_hostname.clone(),
        PoolSender::new(priority_tx2, bulk_tx2, shutdown_tx2),
    );
    let pump2 = tokio::spawn(async move {
        let mut batch_id = None;
        let mut completed_batch_id = None;
        loop {
            let queued = tokio::select! {
                biased;
                _ = shutdown_rx2.changed() => break,
                f = priority_rx2.recv() => f,
                f = bulk_rx2.recv() => f,
            };
            let Some(queued) = queued else { break };
            let mut receipt = DeliveryReceipt::default();
            match queued.command() {
                Command::FileBatchStart => {
                    let manifest: crate::sync::FileBatchManifest =
                        serde_json::from_slice(&queued.payload().unwrap()).unwrap();
                    batch_id = Some(manifest.batch_id);
                }
                Command::FileMeta => receipt.next_offset = Some(0),
                Command::FileChunk => {
                    let chunk =
                        crate::protocol::FileChunkPayload::decode(&queued.payload().unwrap())
                            .unwrap();
                    receipt.next_offset = Some(chunk.offset + chunk.data.len() as u64);
                }
                Command::FileBatchComplete => {
                    let id = batch_id.expect("completion must follow FileBatchStart");
                    assert!(
                        crate::sync::load_outgoing_batches()
                            .iter()
                            .any(|batch| batch.batch_id() == id),
                        "the manifest must still exist before the peer acknowledges completion"
                    );
                    completed_batch_id = Some(id);
                }
                _ => {}
            }
            PendingFrame::new(queued, 1).complete(Ok(receipt));
        }
        completed_batch_id.expect("the test peer must receive FileBatchComplete")
    });

    super::transfer::send_file_batch_to_peers(
        vec![source_path.clone()],
        3,
        None,
        super::ClipboardRuntime::Headless,
        pool.clone(),
        database.clone(),
        settings.clone(),
    )
    .await;
    pool.lock().await.disconnect_all();
    let completed_batch_id = pump2.await.unwrap();

    assert!(
        !crate::sync::load_outgoing_batches()
            .iter()
            .any(|batch| batch.batch_id() == completed_batch_id),
        "durable outgoing manifest is removed only after full FileBatchComplete delivery"
    );

    drop(database);
    crate::db::configure_storage_dir(Some(&original)).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
