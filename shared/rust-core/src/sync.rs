use crate::protocol::{FileChunkPayload, MessageId, TransferId, FILE_CHUNK_SIZE};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::future::Future;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use thiserror::Error;

mod port;
pub use port::{
    publication_permit, run_cancellable_write, AdmissionHold, BlockingPlatformPort, ClipboardPort,
    PortFuture, WriteEffect, WriteFailure, WriteOutcome,
};
pub mod lazy;
mod resume;
pub use resume::cleanup_expired_transfers;
use resume::{
    flush_and_persist_transfer_state, persist_incoming_batch, persist_transfer_state,
    persist_transfer_state_if_due, persisted_transfer_offset, restore_persisted_received_file,
    PersistedIncomingBatch, PersistedTransfer,
};
mod shadow;
use shadow::ShadowFilter;
mod prepare;
use prepare::hash_source_file;
#[cfg(any(test, feature = "test-support"))]
pub use prepare::source_hash_reads_for_test;
pub use prepare::{
    clipboard_files_are_readable, normalize_transferred_file_name, prepare_file_batch,
    revalidate_prepared_file, validate_incoming_file_meta, FileBatchEntry, FileBatchManifest,
    FileBatchRef, FileMeta, FileSelectionRejection, PreparedFile, PreparedFileBatch, MAX_FILE_SIZE,
};
mod outgoing;
pub use outgoing::{
    enroll_outgoing_batch_peers, load_outgoing_batches, load_outgoing_selections,
    mark_outgoing_history_saved, mark_outgoing_peer_completed,
    mark_outgoing_peer_completed_with_identity, outgoing_retry_due, persist_outgoing_batch,
    persist_outgoing_batch_for_selection, persist_outgoing_batch_for_selection_with_identities,
    persist_outgoing_batch_with_identities, persist_outgoing_selection,
    rebind_outgoing_batch_peers, remove_outgoing_batch, remove_outgoing_selection,
    retire_outgoing_batches_for_peer, schedule_outgoing_batch_retry,
    schedule_outgoing_selection_retry, try_claim_outgoing_batch, try_claim_outgoing_selection,
    OutgoingTransferClaim, PersistedOutgoingBatch, PersistedOutgoingFile,
    PersistedOutgoingSelection,
};

const SEEN_MESSAGE_RETENTION_SECONDS: i64 = 10 * 60;
const SEEN_MESSAGE_MAX_ENTRIES: usize = 1024;
/// Inbound reliable events whose clipboard effect has been applied but whose
/// history persistence has not yet committed. Retention is bounded like the
/// committed-event set: a retry after this window is treated as a fresh event
/// rather than risking an unbounded map.
const APPLIED_EVENT_RETENTION_SECONDS: i64 = 10 * 60;
const APPLIED_EVENT_MAX_ENTRIES: usize = 1024;
pub const INCOMPLETE_TRANSFER_RETENTION_SECONDS: u64 = 24 * 60 * 60;
const CANCELLED_BATCH_RETENTION_SECONDS: i64 = 24 * 60 * 60;
const CANCELLED_BATCH_MAX_ENTRIES: usize = 1024;
pub const MAX_FILE_BATCH_COUNT: usize = 20;
pub const MAX_FILE_BATCH_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ACTIVE_BATCHES_PER_PEER: usize = 2;
const MAX_ACTIVE_BATCHES_GLOBAL: usize = 8;
const MAX_ACTIVE_RECEIVES_PER_PEER: usize = 2;
const MAX_ACTIVE_RECEIVES_GLOBAL: usize = 8;
const OPERATION_LOCK_MAX_ENTRIES: usize = 2048;
/// Resume metadata is advisory (the `.part` length is authoritative), so it
/// can be persisted at a bounded cadence instead of once per chunk. The
/// cadence keeps crash recovery loss bounded while avoiding one atomic JSON
/// rewrite and directory sync for every megabyte.
pub(crate) const RESUME_PERSIST_CHUNK_INTERVAL: u32 = 8;
pub(crate) const RESUME_PERSIST_INTERVAL: Duration = Duration::from_secs(1);

static FILE_BATCH_ADMISSION_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// Serializes the quota preflight and core batch admission across network
/// connections. Without this seam, two peers could both pass the active-batch
/// check before either one inserts its batch state.
pub fn file_batch_admission_lock() -> &'static tokio::sync::Mutex<()> {
    &FILE_BATCH_ADMISSION_LOCK
}

/// Return the last durable byte offset for a transfer whose in-memory receive
/// state disappeared. The sidecar is bound to the authenticated source and
/// transfer ID before its `.part` length is trusted.
pub fn persisted_file_resume_offset(
    source: &str,
    transfer_id: TransferId,
    incoming_dir: &Path,
) -> Option<u64> {
    persisted_transfer_offset(source, transfer_id, incoming_dir)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceivedFile {
    pub name: String,
    pub size: u64,
    pub hash: String,
    pub path: PathBuf,
}

/// Durable receive-side commit boundary for a completed file batch.
///
/// The state is stored in the existing batch sidecar, so schema v11 and the
/// device wire remain unchanged. Transitions are strictly forward-only and
/// are persisted before the next externally visible action begins.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceivedBatchCommitState {
    #[default]
    Receiving,
    HashVerified,
    ClipboardStaged,
    HistoryPersisted,
    ReceiptPersisted,
    Acked,
    Cleaned,
}

impl ReceivedBatchCommitState {
    fn next(self) -> Option<Self> {
        match self {
            Self::Receiving => Some(Self::HashVerified),
            Self::HashVerified => Some(Self::ClipboardStaged),
            Self::ClipboardStaged => Some(Self::HistoryPersisted),
            Self::HistoryPersisted => Some(Self::ReceiptPersisted),
            Self::ReceiptPersisted => Some(Self::Acked),
            Self::Acked => Some(Self::Cleaned),
            Self::Cleaned => None,
        }
    }

    #[cfg(feature = "acceptance-injection")]
    fn injection_name(self) -> &'static str {
        match self {
            Self::Receiving => "receiving",
            Self::HashVerified => "hash_verified",
            Self::ClipboardStaged => "clipboard_staged",
            Self::HistoryPersisted => "history_persisted",
            Self::ReceiptPersisted => "receipt_persisted",
            Self::Acked => "acked",
            Self::Cleaned => "cleaned",
        }
    }
}

/// Durable history work produced by the receive pipeline.
///
/// Keeping the batch identity, authenticated source, and post-commit UI
/// policy together prevents platform adapters from accidentally mixing the
/// values when a receive is retried after a process restart.
#[derive(Debug, Clone)]
pub struct FileReceiveCommit {
    pub batch_id: Option<TransferId>,
    pub files: Vec<ReceivedFile>,
    pub batch_total: usize,
    pub batch_complete: bool,
    pub activate_clipboard: bool,
    pub device: String,
    pub source_device_id: String,
    pub manifest_hash: Option<String>,
    /// Verified plaintext files prepared before durable history persistence.
    /// Batch commits set this to `Some`; legacy single-file and partial
    /// history paths use `None` and retain the adapter fallback.
    pub clipboard_paths: Option<Vec<PathBuf>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileBatchProgress {
    pub batch_id: String,
    pub direction: String,
    pub device: String,
    pub current_file: String,
    pub completed_files: usize,
    pub total_files: usize,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
}

/// Result future returned by platform receive adapters.
///
/// The receive path awaits this future before sending a batch acceptance. This
/// keeps the network acknowledgement coupled to durable history persistence
/// without forcing the core crate to know which platform database is used.
pub type PlatformResultFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;

pub trait SyncPlatform: Send + Sync {
    /// Optional presentation hook. Implementations only enqueue metadata; they
    /// must not perform native I/O or change the committed receive result.
    fn received_content(&self, _arrival: crate::notifications::ClipboardArrival) {}
    fn prepare_restore_plan(
        &self,
        plan: crate::composite::restore::RestorePlan,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<crate::composite::restore::RestorePlan, String> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err("Restore preparation cancelled".into());
        }
        Ok(plan)
    }
    /// Native format contract used during off-thread preparation; no OS I/O.
    fn restore_target(&self) -> crate::composite::restore::RestoreTarget {
        crate::composite::restore::RestoreTarget::Adapter
    }
    /// One already prepared output set. Native adapters override this to pass
    /// the expected revision to the same helper/journal path as other writes.
    fn write_restore_plan(
        &self,
        plan: &crate::composite::restore::RestorePlan,
        expected: Option<i64>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<crate::composite::NativePublish, String> {
        if let Some(expected) = expected {
            let Some(observed) = self.clipboard_revision() else {
                return Ok(crate::composite::NativePublish::NoEffect {
                    detail: "Clipboard revision unavailable before publication".into(),
                });
            };
            if observed != expected {
                return Ok(crate::composite::NativePublish::Superseded(
                    crate::protocol::native_clipboard::PublishReceipt {
                        state: crate::protocol::native_clipboard::PublishState::Superseded,
                        revision: observed,
                        token: [0; 16],
                    },
                ));
            }
        }
        if let Some(snapshot) = plan.native() {
            self.write_native_cancellable(snapshot, cancelled)
        } else {
            self.write_composite_cancellable(
                plan.portable().ok_or("Restore plan has no output")?,
                expected,
                cancelled,
            )
        }
    }
    fn supports_native_snapshot(
        &self,
        _snapshot: &crate::protocol::native_clipboard::NativeSnapshot,
    ) -> bool {
        false
    }
    /// Publish a native snapshot. Returns a typed outcome rather than a bare error:
    /// the caller must distinguish "nothing happened" from "the platform may have
    /// changed and the receipt was lost" (ADR-004 K2).
    fn write_native_snapshot(
        &self,
        _snapshot: &crate::protocol::native_clipboard::NativeSnapshot,
    ) -> Result<crate::composite::NativePublish, String> {
        Err("Native restoration unavailable".into())
    }
    fn write_text_cancellable(
        &self,
        text: &str,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), String> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(format!(
                "{}cancelled before write",
                crate::protocol::NO_EFFECT_MARKER
            ));
        }
        self.write_text(text)
    }
    fn write_image_cancellable(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), String> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Err(format!(
                "{}cancelled before write",
                crate::protocol::NO_EFFECT_MARKER
            ));
        }
        self.write_image(width, height, rgba)
    }
    /// Typed form of [`Self::write_text_cancellable`], and the shape the
    /// claim/receipt rules need.
    ///
    /// Pre-write cancellation is provably no-effect and is decided here, not by any
    /// message text. A platform that can prove more (the composite helper reporting
    /// `NoEffect`, for example) overrides this method; whatever the legacy string
    /// seam reports is classified conservatively, because a string cannot prove that
    /// the platform was untouched.
    fn write_text_cancellable_typed(
        &self,
        text: &str,
        expected_revision: Option<i64>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), crate::sync::WriteFailure> {
        run_cancellable_write(cancelled, |cancelled| {
            if expected_revision.is_some() {
                return Err(WriteFailure::no_effect("Clipboard CAS is unavailable"));
            }
            self.write_text_cancellable(text, cancelled)
                .map_err(crate::sync::WriteFailure::from)
        })
    }
    /// Typed form of [`Self::write_image_cancellable`]. See
    /// [`Self::write_text_cancellable_typed`].
    fn write_image_cancellable_typed(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
        expected_revision: Option<i64>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), crate::sync::WriteFailure> {
        run_cancellable_write(cancelled, |cancelled| {
            if expected_revision.is_some() {
                return Err(WriteFailure::no_effect("Clipboard CAS is unavailable"));
            }
            self.write_image_cancellable(width, height, rgba, cancelled)
                .map_err(crate::sync::WriteFailure::from)
        })
    }
    /// Typed form of [`Self::write_text`] for the synchronous restore path.
    fn write_text_typed(&self, text: &str) -> Result<(), crate::sync::WriteFailure> {
        self.write_text(text)
            .map_err(crate::sync::WriteFailure::from)
    }
    /// Typed form of [`Self::write_image`] for the synchronous restore path.
    fn write_image_typed(
        &self,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), crate::sync::WriteFailure> {
        self.write_image(width, height, rgba)
            .map_err(crate::sync::WriteFailure::from)
    }
    fn write_native_cancellable(
        &self,
        snapshot: &crate::protocol::native_clipboard::NativeSnapshot,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<crate::composite::NativePublish, String> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(crate::composite::NativePublish::NoEffect {
                detail: "Cancelled before write".into(),
            });
        }
        self.write_native_snapshot(snapshot)
    }
    fn write_text(&self, text: &str) -> Result<(), String>;
    fn write_image(&self, width: u32, height: u32, rgba: &[u8]) -> Result<(), String>;
    /// Publish a composite bundle. Typed for the same reason as
    /// [`Self::write_native_snapshot`].
    fn write_composite_cancellable(
        &self,
        bundle: &crate::composite::PortableBundle,
        expected: Option<i64>,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<crate::composite::NativePublish, String> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(crate::composite::NativePublish::NoEffect {
                detail: "Clipboard operation cancelled".into(),
            });
        }
        self.write_composite(bundle, expected)
    }
    fn write_composite(
        &self,
        _bundle: &crate::composite::PortableBundle,
        _expected_revision: Option<i64>,
    ) -> Result<crate::composite::NativePublish, String> {
        Err("Composite clipboard is unavailable on this adapter".into())
    }
    fn clipboard_revision(&self) -> Option<i64> {
        None
    }
    /// Consume a platform-native receipt for a programmatic text write. The
    /// receipt is keyed by the OS clipboard sequence/change counter, so a
    /// user copying identical text later is not mistaken for a TailSync echo.
    /// Platforms without a native receipt return `false` and the core shadow
    /// filter remains the conservative fallback.
    fn consume_text_write_receipt(&self, _hash: &str) -> bool {
        false
    }
    /// Consume a platform-native receipt for a programmatic image write.
    fn consume_image_write_receipt(&self, _hash: &str) -> bool {
        false
    }
    fn set_file_progress(&self, name: &str, received: u64, total: u64);
    fn clear_file_progress(&self, batch_id: Option<TransferId>, device: Option<&str>);
    fn set_file_batch_progress(&self, progress: FileBatchProgress);
    /// Persist a completed receive before the network layer acknowledges it.
    ///
    /// Implementations may perform the database/file work on a blocking
    /// thread, but the future must not resolve successfully until the history
    /// record is durable. Clipboard activation and notifications may happen
    /// afterwards and must not turn a durable receive into a failed transfer.
    fn files_received(&self, commit: FileReceiveCommit) -> PlatformResultFuture;
    fn file_batch_failed(&self, batch_id: Option<TransferId>, message: &str);
}

/// State for an in-progress file receive — streamed to disk.
struct FileReceiveState {
    meta: FileMeta,
    session_epoch: u64,
    /// Temp file path; renamed to final on success.
    tmp_path: PathBuf,
    final_path: PathBuf,
    state_path: Option<PathBuf>,
    writer: BufWriter<File>,
    hasher: blake3::Hasher,
    received: u64,
    requires_full_hash: bool,
    chunks_since_persist: u32,
    last_persist_at: Instant,
}

#[derive(Debug, Clone)]
pub struct PendingReceivedFile {
    transfer_id: TransferId,
    meta: FileMeta,
    file: ReceivedFile,
    hash_verified: bool,
}

impl PendingReceivedFile {
    pub fn transfer_id(&self) -> TransferId {
        self.transfer_id
    }

    pub fn batch_id(&self) -> Option<TransferId> {
        self.meta.batch.map(|batch| batch.batch_id)
    }

    pub fn path(&self) -> &Path {
        &self.file.path
    }

    pub fn verify_hash(mut self) -> Result<Self, String> {
        if self.hash_verified {
            return Ok(self);
        }
        let computed = hash_source_file(&self.file.path).map_err(|error| error.to_string())?;
        if computed != self.meta.hash {
            return Err(format!(
                "whole-file checksum mismatch for {}",
                self.meta.name
            ));
        }
        self.file.hash = computed;
        self.hash_verified = true;
        Ok(self)
    }
}

#[derive(Debug)]
pub struct FileReceiveProgress {
    pub transfer_id: TransferId,
    pub next_offset: u64,
    pub completed: Option<PendingReceivedFile>,
}

/// A resumable receive can lose its in-memory metadata when the authenticated
/// connection or daemon goes away. The sender must distinguish that recoverable
/// condition from a permanent validation or I/O failure so it can replay the
/// batch and file metadata instead of cancelling the transfer.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum FileReceiveError {
    #[error("file transfer metadata is not available")]
    MetadataUnavailable { transfer_id: TransferId },
    #[error("{0}")]
    Failed(String),
}

impl FileReceiveError {
    pub fn is_metadata_unavailable(&self) -> bool {
        matches!(self, Self::MetadataUnavailable { .. })
    }
}

impl From<String> for FileReceiveError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

#[derive(Debug, Clone)]
struct CompletedTransfer {
    size: u64,
    hash: String,
    completed_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ReceiveKey {
    Resumable(TransferId),
    Legacy,
}

impl From<Option<TransferId>> for ReceiveKey {
    fn from(transfer_id: Option<TransferId>) -> Self {
        transfer_id.map_or(Self::Legacy, Self::Resumable)
    }
}

#[derive(Debug, Clone)]
struct IncomingBatch {
    manifest: FileBatchManifest,
    source: String,
    source_device_id: String,
    session_epoch: u64,
    local_generation: u64,
    files: Vec<Option<ReceivedFile>>,
    manifest_path: PathBuf,
    commit_state: ReceivedBatchCommitState,
    clipboard_paths: Vec<PathBuf>,
}

type ReceiveOperationKey = (String, ReceiveKey);
type BatchOperationKey = (String, TransferId);

pub struct SyncEngine {
    /// Reliable event IDs retained across reconnects so ACK loss cannot apply
    /// the same clipboard event twice.
    seen_messages: HashMap<Arc<str>, HashMap<MessageId, i64>>,
    seen_message_order: VecDeque<(Arc<str>, MessageId, i64)>,
    /// Events whose clipboard effect already happened but whose history write
    /// has not committed. Retries of these must not re-apply the clipboard,
    /// because newer local or remote intent may have superseded them.
    applied_events: HashMap<Arc<str>, HashMap<MessageId, i64>>,
    applied_event_order: VecDeque<(Arc<str>, MessageId, i64)>,
    /// Active file receives: authenticated peer + transfer ID → receive state.
    active_receives: HashMap<(String, ReceiveKey), FileReceiveState>,
    /// Per-transfer and per-batch locks are kept outside the state mutex's
    /// critical sections. Network handlers can therefore serialize one
    /// transfer while unrelated peers continue to inspect engine state.
    receive_operation_locks: HashMap<ReceiveOperationKey, Arc<tokio::sync::Mutex<()>>>,
    batch_operation_locks: HashMap<BatchOperationKey, Arc<tokio::sync::Mutex<()>>>,
    /// A FileMeta operation reserves its key before doing off-lock file I/O.
    /// This closes the race between two frames opening the same transfer.
    pending_receives: HashMap<ReceiveOperationKey, u64>,
    /// A chunk temporarily owns a receive state while it performs disk I/O.
    /// Cancellation includes these keys before waiting on their transfer lock.
    inflight_receives: HashSet<ReceiveOperationKey>,
    completed_transfers: HashMap<(String, ReceiveKey), CompletedTransfer>,
    incoming_batches: HashMap<(String, TransferId), IncomingBatch>,
    cancelled_batches: HashMap<(String, TransferId), i64>,
    completed_batches: HashMap<(String, TransferId), i64>,
    completed_batch_manifests: HashMap<(String, TransferId), FileBatchManifest>,
    peer_device_ids: HashMap<String, String>,
    receive_epochs: HashMap<String, u64>,
    clipboard_generation: u64,
    legacy_arrivals: HashMap<(String, MessageId), (u64, Option<i64>)>,
    /// Shadow-packet filter for text (echo suppression)
    shadow_filter: ShadowFilter,
    /// Shadow-packet filter for images
    image_shadow_filter: ShadowFilter,
    lazy_offers: lazy::LazyOfferStore,
    lazy_clipboard: lazy::LazyClipboardManager,
    platform: Option<Arc<dyn SyncPlatform>>,
}

impl Default for SyncEngine {
    fn default() -> Self {
        Self::new()
    }
}

mod batches;
mod clipboard;
pub use clipboard::{CompositePublishGate, PreparedComposite, PreparedImage, PreparedText};
mod engine_state;
mod receive_engine;

impl SyncEngine {
    fn prune_receive_operation_locks(&mut self) {
        if self.receive_operation_locks.len() <= OPERATION_LOCK_MAX_ENTRIES {
            return;
        }
        let remove_count = self
            .receive_operation_locks
            .len()
            .saturating_sub(OPERATION_LOCK_MAX_ENTRIES);
        let keys = self
            .receive_operation_locks
            .iter()
            .filter(|(key, lock)| {
                Arc::strong_count(lock) == 1
                    && !self.active_receives.contains_key(*key)
                    && !self.pending_receives.contains_key(*key)
                    && !self.inflight_receives.contains(*key)
                    && !self.completed_transfers.contains_key(*key)
            })
            .map(|(key, _)| key.clone())
            .take(remove_count)
            .collect::<Vec<_>>();
        for key in keys {
            self.receive_operation_locks.remove(&key);
        }
    }

    fn prune_batch_operation_locks(&mut self) {
        if self.batch_operation_locks.len() <= OPERATION_LOCK_MAX_ENTRIES {
            return;
        }
        let remove_count = self
            .batch_operation_locks
            .len()
            .saturating_sub(OPERATION_LOCK_MAX_ENTRIES);
        let keys = self
            .batch_operation_locks
            .iter()
            .filter(|(key, lock)| {
                Arc::strong_count(lock) == 1
                    && !self.incoming_batches.contains_key(*key)
                    && !self.cancelled_batches.contains_key(*key)
                    && !self.completed_batches.contains_key(*key)
            })
            .map(|(key, _)| key.clone())
            .take(remove_count)
            .collect::<Vec<_>>();
        for key in keys {
            self.batch_operation_locks.remove(&key);
        }
    }

    fn receive_operation_lock(&mut self, key: &ReceiveOperationKey) -> Arc<tokio::sync::Mutex<()>> {
        self.prune_receive_operation_locks();
        self.receive_operation_locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn batch_operation_lock(&mut self, key: &BatchOperationKey) -> Arc<tokio::sync::Mutex<()>> {
        self.prune_batch_operation_locks();
        self.batch_operation_locks
            .entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

/// Verifies a completed inbound file off the async path and commits it
/// (T108 migration). On verification failure the completed file is removed;
/// a commit failure preserves verified bytes so a later reconnect can recover
/// from the durable batch manifest.
pub async fn verify_and_commit_received_file(
    sync_engine: &Arc<tokio::sync::Mutex<SyncEngine>>,
    source: &str,
    pending: PendingReceivedFile,
) -> Result<(), String> {
    let path = pending.path().to_path_buf();
    let batch_id = pending.batch_id();
    let verification = tokio::task::spawn_blocking(move || pending.verify_hash())
        .await
        .map_err(|error| format!("File verification task failed: {error}"))?;
    match verification {
        Ok(verified) => {
            SyncEngine::commit_received_file_shared(sync_engine, source, verified).await
        }
        Err(error) => {
            let _ = std::fs::remove_file(&path);
            SyncEngine::discard_received_file_shared(sync_engine, source, batch_id).await;
            Err(error)
        }
    }
}

/// RAII guard that suspends all active receives from a peer on drop
/// (T109 migration). Used while a pairing session is being installed so a
/// later disconnect releases receive state asynchronously.
pub struct ReceiveSuspendGuard {
    sync_engine: Arc<tokio::sync::Mutex<SyncEngine>>,
    source: String,
    epoch: u64,
}

impl ReceiveSuspendGuard {
    pub fn new(
        sync_engine: Arc<tokio::sync::Mutex<SyncEngine>>,
        source: String,
        epoch: u64,
    ) -> Self {
        Self {
            sync_engine,
            source,
            epoch,
        }
    }
}

impl Drop for ReceiveSuspendGuard {
    fn drop(&mut self) {
        let sync_engine = self.sync_engine.clone();
        let source = self.source.clone();
        let epoch = self.epoch;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                SyncEngine::suspend_receive_epoch_shared(&sync_engine, &source, epoch).await;
            });
        } else if let Ok(mut sync) = sync_engine.try_lock() {
            sync.suspend_receive_epoch(&source, epoch);
        }
    }
}

#[cfg(test)]
mod tests;
