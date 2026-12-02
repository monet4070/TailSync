//! Lazy clipboard core state machine: sender-side offer registry backed by the
//! encrypted ADR-009 outbox (or validated file selections), receiver-side
//! single-flight materialization coordinator, and canonical OS format renderers.
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::composite::budgets::{BudgetLedger, PipelineLease};
use crate::composite::{self, Mime, PortableBundle};
use crate::peer::delivery::outbox::DiskPayload;
use crate::protocol::lazy::{
    ClipboardOffer, LazyFetchRejectReason, LazyFormatMask, LazyOfferAckStatus, LazyOfferKind,
    LazyOfferedFile, LAZY_FILE_OFFER_TTL_MS, LAZY_OFFER_TTL_MS, LAZY_TEXT_EAGER_THRESHOLD,
};
use crate::protocol::native_clipboard::NativeSnapshot;
use crate::protocol::{
    bitmap, unix_timestamp_ms, Command, MessageId, PackedImage, ProtocolError,
    EVENT_ENVELOPE_HEADER_SIZE,
};
use crate::sync::{PreparedFile, PreparedFileBatch, ReceivedFile};

/// Maximum number of sender-side lazy offers retained simultaneously.
pub const MAX_ACTIVE_LAZY_OFFERS: usize = 64;
const MAX_LAZY_OFFER_RECIPIENTS: usize = 128;
/// Minimum remaining source TTL required before sending a `ClipboardOffer`
/// over the wire. If an offer waited too long in the outbound queue, the
/// sender falls back to eager delivery rather than replacing the receiver's
/// clipboard with a nearly-expired promise.
pub const MIN_OFFER_SEND_REMAINING_TTL: Duration = Duration::from_secs(15);
/// Unified end-to-end deadline for fetching and verifying a lazy clipboard
/// offer during a paste callback. Strictly shorter than the OS helper's 18s
/// wait ceiling so the daemon always times out, cancels network I/O, and
/// replies cleanly before the OS helper gives up.
pub const LAZY_PASTE_FETCH_DEADLINE: Duration = Duration::from_secs(15);
/// Short failure cooldown so an app querying multiple formats on one paste
/// against an offline peer does not trigger repeated reconnect storms.
const DEFAULT_FAILED_FETCH_COOLDOWN: Duration = Duration::from_secs(2);
/// Bounded wait ceiling when a concurrent retry observes an in-flight lazy/eager
/// transition for the same `(source_device_id, message_id)`.
pub const LAZY_INFLIGHT_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const SEEN_OFFER_RETENTION: Duration = Duration::from_secs(10 * 60);
const SEEN_OFFER_MAX_ENTRIES: usize = 1024;

/// Compute the effective remaining TTL (in milliseconds) of a received
/// [`ClipboardOffer`] without resetting source-side elapsed time.
///
/// Combines the sender's monotonic remaining `offer.ttl_ms` with the wall-clock
/// bound from `offer.timestamp_ms + offer.kind.max_ttl_ms()`. Returns `None`
/// when the offer is already expired.
pub fn effective_remaining_ttl_ms(offer: &ClipboardOffer, now_ms: i64) -> Option<u64> {
    let elapsed_ms = now_ms.saturating_sub(offer.timestamp_ms).max(0) as u64;
    let wall_remaining = offer.kind.max_ttl_ms().checked_sub(elapsed_ms)?;
    let remaining = offer.ttl_ms.min(wall_remaining);
    (remaining > 0).then_some(remaining)
}

/// Decide whether a clipboard event should be offered lazily instead of pushed
/// eagerly when both peers negotiate `lazy_clipboard`.
///
/// File batches intentionally stay on TailSync's durable 24-hour resumable
/// transfer path until lazy file offers have persistent snapshots and explicit
/// download-completion acknowledgements.
pub const fn should_use_lazy_offer(
    lazy_enabled: bool,
    kind: LazyOfferKind,
    payload_bytes: usize,
) -> bool {
    if !lazy_enabled {
        return false;
    }
    match kind {
        LazyOfferKind::Text => payload_bytes > LAZY_TEXT_EAGER_THRESHOLD,
        LazyOfferKind::Image | LazyOfferKind::Composite => true,
        LazyOfferKind::FileBatch => false,
    }
}

/// Return the raw UTF-8 text bytes when a `PortableBundle` represents complete
/// plain text only (no HTML/RTF/PNG representations, no resources or bindings,
/// and no incomplete/missing formats).
fn plain_text_only_bytes(bundle: &PortableBundle) -> Option<&[u8]> {
    if bundle.completeness != composite::Completeness::Complete
        || !bundle.resources.is_empty()
        || !bundle.bindings.is_empty()
        || bundle.representations.len() != 1
    {
        return None;
    }
    let rep = &bundle.representations[0];
    (rep.mime == Mime::Text).then_some(rep.bytes.as_slice())
}

fn reserve_composite_render(
    bundle: &PortableBundle,
    ledger: &Arc<BudgetLedger>,
) -> Result<PipelineLease, ProtocolError> {
    let metrics = bundle.validate_with_metrics()?;
    let html_workspace = if bundle.representation(Mime::Html).is_some() {
        4 * Mime::Html.limit() as u64
    } else {
        0
    };
    ledger.reserve_pipeline(
        2 * metrics.wire_bytes as u64
            + 4 * metrics.rgba_bytes as u64
            + html_workspace
            + 1024 * 1024,
    )
}

/// Build a [`ClipboardOffer`] for an outbound clipboard event payload when it
/// qualifies for lazy delivery. Small plain text (`<= 64 KiB`, whether captured
/// as `TextPayload` or as a plain-text-only `CompositePayload`) and archive
/// updates return `Ok(None)` so they stay on their eager paths.
/// HTML that needs native document preparation or archive follow-up stays eager,
/// as does HTML paired with RTF: the wire mask cannot distinguish a competing
/// RTF representation from one that should be preserved.
pub fn build_offer_for_event(
    lazy_enabled: bool,
    command: Command,
    message_id: MessageId,
    timestamp_ms: i64,
    content: &[u8],
) -> Result<Option<ClipboardOffer>, String> {
    if !lazy_enabled {
        return Ok(None);
    }
    match command {
        Command::TextPayload => {
            if !should_use_lazy_offer(true, LazyOfferKind::Text, content.len()) {
                return Ok(None);
            }
            let offer = ClipboardOffer {
                offer_id: message_id,
                timestamp_ms,
                ttl_ms: LAZY_OFFER_TTL_MS,
                kind: LazyOfferKind::Text,
                formats: LazyFormatMask::text(),
                total_bytes: content.len() as u64,
                content_digest: *blake3::hash(content).as_bytes(),
                image_dimensions: None,
                files: vec![],
            };
            offer.validate().map_err(|e| e.to_string())?;
            Ok(Some(offer))
        }
        Command::ImagePayload => {
            let packed = PackedImage::try_from(content).map_err(|e| e.to_string())?;
            let offer = ClipboardOffer {
                offer_id: message_id,
                timestamp_ms,
                ttl_ms: LAZY_OFFER_TTL_MS,
                kind: LazyOfferKind::Image,
                formats: LazyFormatMask::image(),
                total_bytes: content.len() as u64,
                content_digest: *blake3::hash(content).as_bytes(),
                image_dimensions: Some((packed.width, packed.height)),
                files: vec![],
            };
            offer.validate().map_err(|e| e.to_string())?;
            Ok(Some(offer))
        }
        Command::CompositePayload => {
            let bundle = PortableBundle::decode(content).map_err(|e| e.to_string())?;
            if bundle.completeness != composite::Completeness::Complete {
                return Ok(None);
            }
            // ADR-010 plain-text threshold applies semantically even when
            // composite clipboard capture wraps plain text inside a
            // `PortableBundle`: compare raw UTF-8 text byte length (excluding
            // container framing) against `LAZY_TEXT_EAGER_THRESHOLD` while
            // keeping rich content (HTML/RTF/PNG) and incomplete projections
            // on their full composite path.
            if let Some(text_bytes) = plain_text_only_bytes(&bundle) {
                if !should_use_lazy_offer(true, LazyOfferKind::Text, text_bytes.len()) {
                    return Ok(None);
                }
            }
            let has_html = bundle.representation(Mime::Html).is_some();
            if has_html && bundle.representation(Mime::Rtf).is_some() {
                return Ok(None);
            }
            let Ok(_lease) = reserve_composite_render(&bundle, &composite::budgets::outbound())
            else {
                return Ok(None);
            };
            if has_html
                && (!matches!(composite::restore::dependencies_complete(&bundle), Ok(true))
                    || !matches!(
                        composite::restore::prefers_document_compatibility(&bundle),
                        Ok(false)
                    ))
            {
                return Ok(None);
            }
            if composite::to_windows_snapshot(&bundle).is_err() {
                return Ok(None);
            }
            let mut bits = 0u8;
            for rep in &bundle.representations {
                match rep.mime {
                    Mime::Text => bits |= LazyFormatMask::PLAIN_TEXT,
                    Mime::Html => bits |= LazyFormatMask::HTML,
                    Mime::Rtf => bits |= LazyFormatMask::RTF,
                    Mime::Png => bits |= LazyFormatMask::PNG | LazyFormatMask::IMAGE_BITMAP,
                }
            }
            let formats = LazyFormatMask::from_bits(bits).map_err(|e| e.to_string())?;
            let offer = ClipboardOffer {
                offer_id: message_id,
                timestamp_ms,
                ttl_ms: LAZY_OFFER_TTL_MS,
                kind: LazyOfferKind::Composite,
                formats,
                total_bytes: content.len() as u64,
                content_digest: *blake3::hash(content).as_bytes(),
                image_dimensions: None,
                files: vec![],
            };
            offer.validate().map_err(|e| e.to_string())?;
            Ok(Some(offer))
        }
        _ => Ok(None),
    }
}

/// Compute a deterministic BLAKE3 manifest digest across a lazy file-batch's
/// file entries (name, size, file hash) so the receiver can verify the entire
/// fetched batch against the original offer.
pub fn file_batch_offer_digest(files: &[LazyOfferedFile]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"tailsync-lazy-files-v1\0");
    hasher.update(&(files.len() as u32).to_be_bytes());
    for file in files {
        hasher.update(&(file.name.len() as u32).to_be_bytes());
        hasher.update(file.name.as_bytes());
        hasher.update(&file.size.to_be_bytes());
        hasher.update(&(file.hash.len() as u32).to_be_bytes());
        hasher.update(file.hash.as_bytes());
    }
    *hasher.finalize().as_bytes()
}

/// Build a [`ClipboardOffer`] for a prepared local file selection.
pub fn build_offer_for_file_batch(batch: &PreparedFileBatch) -> Result<ClipboardOffer, String> {
    let files: Vec<LazyOfferedFile> = batch
        .files
        .iter()
        .map(|file| LazyOfferedFile {
            name: file.entry.name.clone(),
            size: file.entry.size,
            hash: file.entry.hash.clone(),
        })
        .collect();
    let content_digest = file_batch_offer_digest(&files);
    let offer = ClipboardOffer {
        offer_id: MessageId::random(),
        timestamp_ms: crate::protocol::unix_timestamp_ms(),
        ttl_ms: LAZY_FILE_OFFER_TTL_MS,
        kind: LazyOfferKind::FileBatch,
        formats: LazyFormatMask::files(),
        total_bytes: batch.manifest.total_bytes,
        content_digest,
        image_dimensions: None,
        files,
    };
    offer.validate().map_err(|e| e.to_string())?;
    Ok(offer)
}

/// Opaque reference-counted handle to an encrypted ADR-009 outbox payload.
#[derive(Clone)]
pub struct LazyDiskHandle(pub(crate) DiskPayload);

/// Sender-side backing source for an active lazy offer.
#[derive(Clone)]
pub enum LazyOfferSource {
    /// Encrypted ADR-009 outbox handle storing `[EventEnvelope header || body]`.
    DiskEvent {
        command: Command,
        payload: LazyDiskHandle,
    },
    /// Validated local file paths with source identity snapshots.
    Files(Vec<PreparedFile>),
}

impl LazyOfferSource {
    /// Read and strip the 28-byte `EventEnvelope` prefix from an encrypted
    /// outbox handle, returning the raw content bytes and outbound memory lease.
    pub async fn read_disk_content(
        payload: LazyDiskHandle,
    ) -> Result<(Vec<u8>, crate::composite::budgets::PipelineLease), String> {
        let mut loaded = payload.0.read_async().await?;
        if loaded.bytes.len() <= EVENT_ENVELOPE_HEADER_SIZE {
            return Err("Outbox event payload is truncated".into());
        }
        loaded.bytes.drain(..EVENT_ENVELOPE_HEADER_SIZE);
        Ok((loaded.bytes, loaded.memory))
    }
}

struct StoredOffer {
    offer: ClipboardOffer,
    source: LazyOfferSource,
    expires_at: Instant,
    /// Set once `prepare_wire_offer` prepares this offer for wire transmission.
    /// Pinned offers cannot be evicted by capacity pressure before `expires_at`
    /// so an in-flight or already-accepted promise stays fetchable for its
    /// advertised TTL without holding a lock across `.await`.
    pinned_until_expiry: bool,
    recipients: BTreeSet<[u8; 32]>,
}

#[derive(Default)]
struct OfferStoreState {
    entries: HashMap<MessageId, StoredOffer>,
    order: VecDeque<MessageId>,
    expired_ids: VecDeque<(MessageId, Instant)>,
}

impl OfferStoreState {
    fn prune(&mut self, now: Instant) {
        while let Some(&id) = self.order.front() {
            let remove = self
                .entries
                .get(&id)
                .is_none_or(|entry| entry.expires_at <= now);
            if remove {
                self.order.pop_front();
                if let Some(removed) = self.entries.remove(&id) {
                    if removed.expires_at <= now {
                        self.remember_expired(id, now);
                    }
                }
            } else {
                break;
            }
        }
        // Also prune any out-of-order shorter-TTL entries (e.g. 5m clipboard
        // offers behind a 24h file offer).
        let expired: Vec<MessageId> = self
            .entries
            .iter()
            .filter_map(|(id, entry)| (entry.expires_at <= now).then_some(*id))
            .collect();
        for id in expired {
            self.entries.remove(&id);
            self.remember_expired(id, now);
        }
        self.order.retain(|id| self.entries.contains_key(id));
        while self
            .expired_ids
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) > Duration::from_secs(60 * 60))
        {
            self.expired_ids.pop_front();
        }
    }

    fn remember_expired(&mut self, id: MessageId, now: Instant) {
        if self.expired_ids.len() >= MAX_ACTIVE_LAZY_OFFERS * 2 {
            self.expired_ids.pop_front();
        }
        self.expired_ids.push_back((id, now));
    }

    fn insert(&mut self, offer: ClipboardOffer, source: LazyOfferSource, now: Instant) -> bool {
        self.prune(now);
        let id = offer.offer_id;
        let expires_at = now + Duration::from_millis(offer.ttl_ms);
        if let Some(existing) = self.entries.get(&id) {
            let pinned = existing.pinned_until_expiry;
            let recipients = existing.recipients.clone();
            self.order.retain(|existing_id| *existing_id != id);
            self.order.push_back(id);
            self.entries.insert(
                id,
                StoredOffer {
                    offer,
                    source,
                    expires_at,
                    pinned_until_expiry: pinned,
                    recipients,
                },
            );
            return true;
        }
        while self.entries.len() >= MAX_ACTIVE_LAZY_OFFERS {
            let Some(pos) = self.order.iter().position(|existing_id| {
                self.entries
                    .get(existing_id)
                    .is_none_or(|entry| !entry.pinned_until_expiry)
            }) else {
                // All 64 slots are pinned by committed/in-flight offers whose
                // advertised TTL has not expired yet; reject this new offer so
                // the caller routes the unsent event via eager delivery instead
                // of evicting a live promise or expanding the 64-entry cap.
                return false;
            };
            if let Some(evicted) = self.order.remove(pos) {
                self.entries.remove(&evicted);
            }
        }
        self.order.push_back(id);
        self.entries.insert(
            id,
            StoredOffer {
                offer,
                source,
                expires_at,
                pinned_until_expiry: false,
                recipients: BTreeSet::new(),
            },
        );
        true
    }
}

/// Process-wide (or per-instance in tests) sender-side store of active lazy
/// offers waiting to be fetched on demand by authorized peers.
#[derive(Clone, Default)]
pub struct LazyOfferStore {
    inner: Arc<StdMutex<OfferStoreState>>,
}

impl LazyOfferStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn register_disk_offer(
        &self,
        offer: ClipboardOffer,
        command: Command,
        payload: DiskPayload,
    ) -> bool {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.insert(
            offer,
            LazyOfferSource::DiskEvent {
                command,
                payload: LazyDiskHandle(payload),
            },
            Instant::now(),
        )
    }

    pub fn register_file_offer(&self, offer: ClipboardOffer, files: Vec<PreparedFile>) -> bool {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.insert(offer, LazyOfferSource::Files(files), Instant::now())
    }

    pub fn lookup(
        &self,
        offer_id: MessageId,
    ) -> Result<(ClipboardOffer, LazyOfferSource), LazyFetchRejectReason> {
        self.lookup_inner(offer_id, None)
    }

    pub fn lookup_for_peer(
        &self,
        offer_id: MessageId,
        recipient: [u8; 32],
    ) -> Result<(ClipboardOffer, LazyOfferSource), LazyFetchRejectReason> {
        self.lookup_inner(offer_id, Some(recipient))
    }

    fn lookup_inner(
        &self,
        offer_id: MessageId,
        recipient: Option<[u8; 32]>,
    ) -> Result<(ClipboardOffer, LazyOfferSource), LazyFetchRejectReason> {
        let now = Instant::now();
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.prune(now);
        if let Some(entry) = state.entries.get(&offer_id) {
            if entry.expires_at <= now {
                return Err(LazyFetchRejectReason::Expired);
            }
            if recipient.is_some_and(|identity| !entry.recipients.contains(&identity)) {
                return Err(LazyFetchRejectReason::NotFound);
            }
            return Ok((entry.offer.clone(), entry.source.clone()));
        }
        if state.expired_ids.iter().any(|(id, _)| *id == offer_id) {
            return Err(LazyFetchRejectReason::Expired);
        }
        Err(LazyFetchRejectReason::NotFound)
    }

    /// Check whether `offer_id` is still actively backed by this store with at
    /// least `min_remaining` source TTL left, pin it against 64-entry capacity
    /// eviction until its advertised TTL expires, and return a wire
    /// [`ClipboardOffer`] whose `ttl_ms` reflects the actual remaining
    /// monotonic source TTL.
    ///
    /// Returns `None` if the offer was evicted by the 64-entry cap, revoked,
    /// expired, or has less than `min_remaining` TTL left so callers fall back
    /// to eager delivery instead of sending an unfulfillable promise.
    pub fn prepare_wire_offer(
        &self,
        offer_id: MessageId,
        min_remaining: Duration,
    ) -> Option<ClipboardOffer> {
        self.prepare_wire_offer_inner(offer_id, min_remaining, None)
    }

    pub fn prepare_wire_offer_for_peer(
        &self,
        offer_id: MessageId,
        min_remaining: Duration,
        recipient: [u8; 32],
    ) -> Option<ClipboardOffer> {
        self.prepare_wire_offer_inner(offer_id, min_remaining, Some(recipient))
    }

    fn prepare_wire_offer_inner(
        &self,
        offer_id: MessageId,
        min_remaining: Duration,
        recipient: Option<[u8; 32]>,
    ) -> Option<ClipboardOffer> {
        let now = Instant::now();
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.prune(now);
        let entry = state.entries.get_mut(&offer_id)?;
        let remaining = entry.expires_at.checked_duration_since(now)?;
        if remaining < min_remaining {
            return None;
        }
        if let Some(identity) = recipient {
            if entry.recipients.len() >= MAX_LAZY_OFFER_RECIPIENTS
                && !entry.recipients.contains(&identity)
            {
                return None;
            }
            entry.recipients.insert(identity);
        }
        entry.pinned_until_expiry = true;
        let mut wire_offer = entry.offer.clone();
        let remaining_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .min(entry.offer.ttl_ms)
            .max(1);
        wire_offer.ttl_ms = remaining_ms;
        Some(wire_offer)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn set_entry_remaining_ttl_for_test(&self, offer_id: MessageId, remaining: Duration) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = state.entries.get_mut(&offer_id) {
            entry.expires_at = Instant::now() + remaining;
        }
    }

    pub fn revoke_all(&self) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.entries.clear();
        state.order.clear();
    }

    pub fn active_count(&self) -> usize {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.prune(Instant::now());
        state.entries.len()
    }
}

/// Verified, fully materialized remote payload held on the receiver once the
/// user pastes a lazy clipboard offer.
#[derive(Debug, Clone)]
pub enum MaterializedPayload {
    Text(String),
    Image(MaterializedImage),
    Composite(Arc<MaterializedComposite>),
    Files(Vec<ReceivedFile>),
}

impl MaterializedPayload {
    pub fn image(bytes: &[u8], expected_dimensions: Option<(u32, u32)>) -> Result<Self, String> {
        let packed = PackedImage::try_from(bytes).map_err(|error| error.to_string())?;
        if Some((packed.width, packed.height)) != expected_dimensions {
            return Err("Lazy fetched image dimensions do not match offer".into());
        }
        DiskPayload::store_lazy_image(bytes).map(|handle| Self::Image(MaterializedImage(handle)))
    }

    pub fn composite(bundle: PortableBundle) -> Self {
        Self::Composite(Arc::new(MaterializedComposite {
            bundle,
            macos_snapshot: StdMutex::new(None),
            windows_snapshot: StdMutex::new(None),
        }))
    }
}

#[derive(Clone)]
pub struct MaterializedImage(DiskPayload);

impl std::fmt::Debug for MaterializedImage {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MaterializedImage")
            .field("bytes", &self.0.len())
            .finish()
    }
}

impl MaterializedImage {
    pub fn with_packed_bytes<T>(
        &self,
        use_bytes: impl FnOnce(&[u8]) -> Result<T, String>,
    ) -> Result<T, String> {
        let loaded = self.0.read_in(&composite::budgets::lazy_paste())?;
        use_bytes(&loaded.bytes)
    }
}

#[derive(Debug)]
pub struct MaterializedComposite {
    bundle: PortableBundle,
    macos_snapshot: StdMutex<Option<CachedSnapshot>>,
    windows_snapshot: StdMutex<Option<CachedSnapshot>>,
}

#[derive(Debug)]
struct CachedSnapshot {
    snapshot: NativeSnapshot,
    _lease: PipelineLease,
}

impl MaterializedComposite {
    pub fn bundle(&self) -> &PortableBundle {
        &self.bundle
    }

    fn render_format(
        &self,
        cache: &StdMutex<Option<CachedSnapshot>>,
        build: impl FnOnce(&PortableBundle) -> Result<NativeSnapshot, ProtocolError>,
        format: &str,
    ) -> Result<Vec<u8>, String> {
        let mut cached = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cached.is_none() {
            let publish_doc = composite::restore::portable_default_document(&self.bundle)
                .map_err(|e| e.to_string())?;
            let mut lease =
                reserve_composite_render(&publish_doc, &composite::budgets::lazy_paste())
                    .map_err(|e| e.to_string())?;
            let snapshot = build(&publish_doc).map_err(|e| e.to_string())?;
            lease.shrink_to(
                snapshot
                    .formats
                    .iter()
                    .map(|format| format.bytes.capacity() as u64)
                    .sum(),
            );
            *cached = Some(CachedSnapshot {
                snapshot,
                _lease: lease,
            });
        }
        cached
            .as_ref()
            .and_then(|ready| ready.snapshot.formats.iter().find(|f| f.name == format))
            .map(|f| f.bytes.clone())
            .ok_or_else(|| format!("Format {format} not present in composite bundle"))
    }
}

type FetchResult = Result<Arc<MaterializedPayload>, String>;

enum MaterializationState {
    Pending,
    Fetching(watch::Receiver<Option<FetchResult>>),
    Materialized(Arc<MaterializedPayload>),
    Failed { message: String, failed_at: Instant },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HistoryPersistState {
    NotStarted,
    InProgress,
    Committed,
}

/// Distinguishes an in-flight eager upgrade (which has NOT yet obtained a
/// native or durable DB effect) from an in-flight async history write after a
/// native OS paste ALREADY succeeded (`Provided { ok: true }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InFlightKind {
    /// Session A claimed an active unpasted lazy promise for eager upgrade,
    /// but has not yet completed native/DB effects. If A aborts with no effect,
    /// another retry may safely claim and deliver the event once.
    EagerUpgrade,
    /// Native OS paste ALREADY succeeded on the local clipboard; only the
    /// asynchronous `HistoryDB` write is still running. Concurrent eager retries
    /// must NEVER re-write the OS clipboard, and must wait for DB settlement
    /// (or return retryable pressure) before acknowledging.
    PasteHistoryPersist,
}

/// Terminal notification delivered to waiters when an in-flight lazy/eager
/// transition finishes or aborts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InFlightResolution {
    Committed,
    Superseded,
    Aborted,
}

struct InFlightEntry {
    kind: InFlightKind,
    tx: watch::Sender<Option<InFlightResolution>>,
}

#[derive(Clone, Copy)]
pub struct NativeRegistrationBinding {
    pub session_id: u64,
    pub expected_revision: Option<i64>,
}

struct OfferEntry {
    registration_id: u64,
    offer: ClipboardOffer,
    source_peer: String,
    source_device_id: String,
    local_token: [u8; 16],
    registered_revision: Option<i64>,
    native_binding: Option<NativeRegistrationBinding>,
    expires_at: Instant,
    history_state: HistoryPersistState,
    /// Set once the OS helper confirmed timely native rendering (`Provided { ok: true }`)
    /// so an eager retry never re-writes the native clipboard even if async DB
    /// persistence transiently fails and releases the history claim for retry.
    native_pasted: bool,
    /// Set once the write-ahead durable claim was committed to `effect-journal-v1.db`
    /// before sending `ProvideResult { ok: true }` to the OS helper.
    durable_claimed: bool,
    state: MaterializationState,
}

const MAX_PENDING_HISTORY_RECOVERY: usize = 16;

struct LazyManagerState {
    next_registration_id: u64,
    /// Minimum registration id eligible to commit into `active`.
    /// Advanced whenever a registration commits or when `supersede_local()`
    /// runs, so a late or locally-superseded pending registration can never
    /// resurrect an old offer or overwrite a newer one.
    min_commit_registration_id: u64,
    failed_cooldown: Duration,
    active: Option<OfferEntry>,
    /// In-flight registrations awaiting OS confirmation, keyed by monotonic
    /// `registration_id`. Keeping pending registrations separate from `active`
    /// ensures:
    /// 1. An existing active offer A stays pasteable while B is registering
    ///    and remains intact if B fails or is superseded.
    /// 2. A rapid paste of B (firing right after OS writeObjects, before the
    ///    helper's `Registered` frame arrives back) can still resolve B.
    pending: HashMap<u64, OfferEntry>,
    /// Bounded idempotency table of `(source_device_id, offer_id)` pairs that
    /// already reached a terminal ACK (`Accepted` or `Superseded`) via EITHER
    /// lazy or eager delivery, so a transport-level retry after reconnect never
    /// overwrites a subsequent local user copy.
    seen_terminal: HashMap<(String, MessageId), (LazyOfferAckStatus, Instant)>,
    seen_terminal_order: VecDeque<(String, MessageId)>,
    /// Bounded table of `(source_device_id, offer_id)` pairs whose local
    /// History row has ALREADY been durably committed, preventing duplicate
    /// history rows across retries or multi-format callbacks.
    persisted_history: HashMap<(String, MessageId), Instant>,
    persisted_history_order: VecDeque<(String, MessageId)>,
    /// `(source_device_id, offer_id)` pairs currently executing either an
    /// in-flight eager upgrade (no effect yet) or an async post-paste DB write.
    /// Waiters subscribe to `tx` rather than falsely treating in-flight work as
    /// already settled.
    in_progress: HashMap<(String, MessageId), InFlightEntry>,
    /// Already-pasted items whose immediate `HistoryDB` persistence failed (e.g.
    /// storage temporarily unavailable or SQLite busy). Retried asynchronously
    /// without depending on another OS `WM_RENDERFORMAT` / `provideDataForType`
    /// callback (critical on Windows once a single format is materialized).
    pending_history_recovery: VecDeque<HistoryPersistenceClaim>,
}

impl Default for LazyManagerState {
    fn default() -> Self {
        Self {
            next_registration_id: 0,
            min_commit_registration_id: 1,
            failed_cooldown: DEFAULT_FAILED_FETCH_COOLDOWN,
            active: None,
            pending: HashMap::new(),
            seen_terminal: HashMap::new(),
            seen_terminal_order: VecDeque::new(),
            persisted_history: HashMap::new(),
            persisted_history_order: VecDeque::new(),
            in_progress: HashMap::new(),
            pending_history_recovery: VecDeque::new(),
        }
    }
}

impl LazyManagerState {
    fn prune_seen(&mut self, now: Instant) {
        while let Some(key) = self.seen_terminal_order.front() {
            let expired = self
                .seen_terminal
                .get(key)
                .is_none_or(|(_, at)| now.duration_since(*at) >= SEEN_OFFER_RETENTION);
            if expired {
                if let Some(removed) = self.seen_terminal_order.pop_front() {
                    self.seen_terminal.remove(&removed);
                }
            } else {
                break;
            }
        }
        while let Some(key) = self.persisted_history_order.front() {
            let expired = self
                .persisted_history
                .get(key)
                .is_none_or(|at| now.duration_since(*at) >= SEEN_OFFER_RETENTION);
            if expired {
                if let Some(removed) = self.persisted_history_order.pop_front() {
                    self.persisted_history.remove(&removed);
                }
            } else {
                break;
            }
        }
    }

    fn remember_terminal(
        &mut self,
        source_device_id: String,
        offer_id: MessageId,
        status: LazyOfferAckStatus,
        now: Instant,
    ) {
        self.prune_seen(now);
        let key = (source_device_id, offer_id);
        if self.seen_terminal.contains_key(&key) {
            self.seen_terminal_order.retain(|existing| existing != &key);
        }
        while self.seen_terminal.len() >= SEEN_OFFER_MAX_ENTRIES {
            if let Some(evicted) = self.seen_terminal_order.pop_front() {
                self.seen_terminal.remove(&evicted);
            } else {
                break;
            }
        }
        self.seen_terminal_order.push_back(key.clone());
        self.seen_terminal.insert(key, (status, now));
    }

    fn remember_persisted(&mut self, source_device_id: String, offer_id: MessageId, now: Instant) {
        self.prune_seen(now);
        let key = (source_device_id, offer_id);
        if self.persisted_history.contains_key(&key) {
            self.persisted_history_order
                .retain(|existing| existing != &key);
        }
        while self.persisted_history.len() >= SEEN_OFFER_MAX_ENTRIES {
            if let Some(evicted) = self.persisted_history_order.pop_front() {
                self.persisted_history.remove(&evicted);
            } else {
                break;
            }
        }
        self.persisted_history_order.push_back(key.clone());
        self.persisted_history.insert(key, now);
    }

    fn find_entry_mut(
        &mut self,
        registration_id: u64,
        offer_id: MessageId,
    ) -> Option<&mut OfferEntry> {
        if let Some(active) = self.active.as_mut() {
            if active.registration_id == registration_id && active.offer.offer_id == offer_id {
                return Some(active);
            }
        }
        self.pending
            .get_mut(&registration_id)
            .filter(|entry| entry.offer.offer_id == offer_id)
    }

    fn find_for_fetch_mut(&mut self, offer_id: MessageId) -> Option<&mut OfferEntry> {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.offer.offer_id == offer_id)
        {
            return self.active.as_mut();
        }
        let min_commit = self.min_commit_registration_id;
        let matching_reg_id = self
            .pending
            .values()
            .filter(|entry| entry.offer.offer_id == offer_id && entry.registration_id >= min_commit)
            .map(|entry| entry.registration_id)
            .max()?;
        self.pending.get_mut(&matching_reg_id)
    }

    fn find_instance_for_fetch_mut(
        &mut self,
        registration_id: u64,
        offer_id: MessageId,
    ) -> Option<&mut OfferEntry> {
        if let Some(active) = self.active.as_mut() {
            if active.registration_id == registration_id && active.offer.offer_id == offer_id {
                return Some(active);
            }
        }
        let min_commit = self.min_commit_registration_id;
        self.pending
            .get_mut(&registration_id)
            .filter(|entry| entry.offer.offer_id == offer_id && entry.registration_id >= min_commit)
    }
}

/// Outcome of requesting materialization for a remote lazy offer.
pub enum FetchClaim {
    /// Already fetched and verified; return immediately without network I/O.
    Cached(Arc<MaterializedPayload>),
    /// Another format callback is already fetching this exact offer; await it.
    Wait(watch::Receiver<Option<FetchResult>>),
    /// Caller won the single-flight slot and must perform the network fetch,
    /// then call [`LazyClipboardManager::finish_fetch`].
    Leader {
        registration_id: u64,
        offer: ClipboardOffer,
        source_peer: String,
        source_device_id: String,
        notifier: watch::Sender<Option<FetchResult>>,
    },
    /// Offer is no longer active, expired, or in short failure cooldown.
    Unavailable(String),
}

/// One-shot history commit ticket returned by
/// [`LazyClipboardManager::claim_history_persistence`] after native OS paste
/// rendering succeeds. The caller MUST call either
/// [`LazyClipboardManager::complete_history_persistence`] on DB `Ok(())` or
/// [`LazyClipboardManager::release_history_persistence`] on failure/drop.
#[derive(Clone)]
pub struct HistoryPersistenceClaim {
    pub registration_id: u64,
    pub offer: ClipboardOffer,
    pub payload: Arc<MaterializedPayload>,
    pub source_peer: String,
    pub source_device_id: String,
}

/// Unified settlement decision when an eager clipboard event (`TextPayload`,
/// `ImagePayload`, or `CompositePayload`) arrives for `(source_device_id, message_id)`
/// that may have previously been offered over the lazy clipboard path.
#[derive(Debug, Clone)]
pub enum LazyEagerRetryDisposition {
    /// Never reached a terminal lazy outcome (`Accepted` or `Superseded`):
    /// process normally on the eager path.
    NormalEager,
    /// Previously `Accepted` as a lazy offer, still active, unexpired, unpasted,
    /// AND verified to still match the OS clipboard revision `registered_revision`:
    /// safe to upgrade in-place via eager delivery using `Some(registered_revision)`
    /// as the final native CAS expectation.
    UpgradeActiveUnpastedPromise {
        registration_id: u64,
        offer_id: MessageId,
        registered_revision: i64,
    },
    /// Another attempt for `(source_device_id, message_id)` is currently in
    /// flight (`EagerUpgrade` or `PasteHistoryPersist`). Callers MUST NOT ACK
    /// success prematurely; wait boundedly on `watcher` and re-evaluate or
    /// return a retryable temporary-pressure error.
    InFlight {
        kind: InFlightKind,
        watcher: watch::Receiver<Option<InFlightResolution>>,
    },
    /// Already settled via lazy clipboard (paste history durably committed,
    /// native paste already performed, superseded by newer local copy/OS
    /// revision/unknown revision/another offer, or expired): treat as an
    /// idempotent duplicate without overwriting the clipboard or duplicating
    /// history.
    AlreadySettledDuplicate { was_superseded: bool },
}

/// Atomic outcome of attempting to claim an active unpasted lazy promise for
/// eager upgrade under a single manager lock (no TOCTOU window between inspect
/// and claim).
#[derive(Debug, Clone)]
pub enum BeginEagerUpgradeOutcome {
    /// Caller owns the upgrade and MUST pass `Some(registered_revision)` through
    /// to native compare-and-swap, then call `complete_eager_upgrade` or
    /// `abort_eager_upgrade`.
    Acquired {
        registration_id: u64,
        offer_id: MessageId,
        registered_revision: i64,
    },
    /// Another attempt is currently in flight (`EagerUpgrade` or `PasteHistoryPersist`).
    InFlight {
        kind: InFlightKind,
        watcher: watch::Receiver<Option<InFlightResolution>>,
    },
    /// Already settled (committed or superseded); safe to ACK as duplicate
    /// without touching the OS clipboard.
    AlreadySettled { was_superseded: bool },
    /// Event never reached a terminal lazy outcome; proceed on the normal eager path.
    NormalEager,
}

/// Unified arrival decision for an incoming `ClipboardOffer`, combining
/// in-memory lazy/eager state with the authoritative durable `EffectJournal`.
#[derive(Debug, Clone)]
pub enum LazyOfferArrivalDisposition {
    /// Event has not settled on either path; proceed with `lazy_enabled` / TTL /
    /// OS registration checks.
    Proceed,
    /// Already reached a terminal state on either lazy or eager paths (in-memory
    /// or durable `EffectJournal`); reply with `LazyOfferAckStatus` idempotently
    /// without touching the OS clipboard.
    AlreadySettled(LazyOfferAckStatus),
    /// An in-flight eager upgrade is running for this exact `(source_device_id, offer_id)`;
    /// wait boundedly on `watcher` and re-evaluate before replying.
    InFlight {
        kind: InFlightKind,
        watcher: watch::Receiver<Option<InFlightResolution>>,
    },
    /// A durable eager claim exists in `EffectJournal` without completion yet;
    /// reject lazy installation so the eager claim finishes without risking overwrite.
    DurableInFlightOrUnresolved,
}

/// Wait boundedly for an in-flight lazy/eager transition to resolve.
/// Returns `Some(resolution)` once resolved, or `None` if `max_wait` expires
/// while the transition is still running.
pub async fn wait_for_inflight(
    mut watcher: watch::Receiver<Option<InFlightResolution>>,
    max_wait: Duration,
) -> Option<InFlightResolution> {
    if let Some(resolution) = *watcher.borrow() {
        return Some(resolution);
    }
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        if let Some(resolution) = *watcher.borrow() {
            return Some(resolution);
        }
        match tokio::time::timeout_at(deadline, watcher.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Some(InFlightResolution::Aborted),
            Err(_) => return None,
        }
    }
}

/// Receiver-side state machine coordinating pending and active lazy offers
/// installed on the local OS clipboard.
#[derive(Clone, Default)]
pub struct LazyClipboardManager {
    inner: Arc<StdMutex<LazyManagerState>>,
}

impl LazyClipboardManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a manager with a custom failure cooldown (used by tests to
    /// exercise retry behavior without wall-clock sleeps).
    pub fn with_failed_cooldown(failed_cooldown: Duration) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(LazyManagerState {
                failed_cooldown,
                ..LazyManagerState::default()
            })),
        }
    }

    /// Check whether `(source_device_id, offer_id)` already completed with a
    /// terminal `Accepted` or `Superseded` outcome on EITHER lazy or eager paths
    /// so transport retries stay idempotent without overwriting newer local copies.
    pub fn prior_terminal_status(
        &self,
        source_device_id: &str,
        offer_id: MessageId,
    ) -> Option<LazyOfferAckStatus> {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.prune_seen(now);
        let key = (source_device_id.to_string(), offer_id);
        if let Some((status, _)) = guard.seen_terminal.get(&key) {
            return Some(*status);
        }
        if guard.persisted_history.contains_key(&key) {
            return Some(LazyOfferAckStatus::Accepted);
        }
        None
    }

    /// Evaluate an incoming `ClipboardOffer` against both in-memory state and
    /// the authoritative durable `EffectJournal` receipt status.
    pub fn evaluate_offer_arrival(
        &self,
        source_device_id: &str,
        offer_id: MessageId,
        engine_seen: bool,
        durable_receipt: crate::peer::effect_journal::DurableReceiptStatus,
    ) -> LazyOfferArrivalDisposition {
        use crate::peer::effect_journal::DurableReceiptStatus;
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.prune_seen(now);
        let key = (source_device_id.to_string(), offer_id);

        if let Some(inflight) = guard.in_progress.get(&key) {
            return LazyOfferArrivalDisposition::InFlight {
                kind: inflight.kind,
                watcher: inflight.tx.subscribe(),
            };
        }
        if guard.pending_history_recovery.iter().any(|claim| {
            claim.source_device_id == source_device_id && claim.offer.offer_id == offer_id
        }) {
            return LazyOfferArrivalDisposition::DurableInFlightOrUnresolved;
        }
        match durable_receipt {
            DurableReceiptStatus::Settled { was_superseded } => {
                let status = if was_superseded {
                    LazyOfferAckStatus::Superseded
                } else {
                    LazyOfferAckStatus::Accepted
                };
                return LazyOfferArrivalDisposition::AlreadySettled(status);
            }
            DurableReceiptStatus::InFlightOrUnresolved => {
                return LazyOfferArrivalDisposition::DurableInFlightOrUnresolved;
            }
            DurableReceiptStatus::None | DurableReceiptStatus::RegistrationMayHavePublished => {}
        }
        if let Some((status, _)) = guard.seen_terminal.get(&key) {
            return LazyOfferArrivalDisposition::AlreadySettled(*status);
        }
        if guard.persisted_history.contains_key(&key) || engine_seen {
            return LazyOfferArrivalDisposition::AlreadySettled(LazyOfferAckStatus::Accepted);
        }
        if durable_receipt == DurableReceiptStatus::RegistrationMayHavePublished {
            return LazyOfferArrivalDisposition::AlreadySettled(LazyOfferAckStatus::Superseded);
        }
        LazyOfferArrivalDisposition::Proceed
    }

    /// Record a terminal `Superseded` outcome for `(source_device_id, offer_id)`
    /// so a lost-ACK retry does not later overwrite the user's local copy.
    pub fn record_superseded(&self, source_device_id: &str, offer_id: MessageId) {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remember_terminal(
            source_device_id.to_string(),
            offer_id,
            LazyOfferAckStatus::Superseded,
            now,
        );
    }

    fn classify_eager_locked(
        guard: &mut LazyManagerState,
        source_device_id: &str,
        message_id: MessageId,
        current_revision: Option<i64>,
        now: Instant,
    ) -> LazyEagerRetryDisposition {
        guard.prune_seen(now);
        let key = (source_device_id.to_string(), message_id);
        if let Some(inflight) = guard.in_progress.get(&key) {
            return LazyEagerRetryDisposition::InFlight {
                kind: inflight.kind,
                watcher: inflight.tx.subscribe(),
            };
        }
        let terminal = guard.seen_terminal.get(&key).copied().map(|(s, _)| s);
        if terminal == Some(LazyOfferAckStatus::Superseded) {
            return LazyEagerRetryDisposition::AlreadySettledDuplicate {
                was_superseded: true,
            };
        }
        if guard.persisted_history.contains_key(&key) {
            return LazyEagerRetryDisposition::AlreadySettledDuplicate {
                was_superseded: false,
            };
        }
        if guard.pending_history_recovery.iter().any(|claim| {
            claim.source_device_id == source_device_id && claim.offer.offer_id == message_id
        }) {
            // Native paste already happened and its write-ahead durable claim is
            // on disk, but durable HistoryDB persistence has not succeeded yet.
            // Let the eager receiver path check storage availability and recover
            // history using the existing durable claim without touching the OS clipboard.
            return LazyEagerRetryDisposition::NormalEager;
        }
        let Some(status) = terminal else {
            return LazyEagerRetryDisposition::NormalEager;
        };
        match status {
            LazyOfferAckStatus::Superseded => LazyEagerRetryDisposition::AlreadySettledDuplicate {
                was_superseded: true,
            },
            LazyOfferAckStatus::Rejected => LazyEagerRetryDisposition::NormalEager,
            LazyOfferAckStatus::Accepted => {
                if let Some(active) = guard.active.as_ref() {
                    if active.source_device_id == source_device_id
                        && active.offer.offer_id == message_id
                        && active.expires_at > now
                    {
                        if active.native_pasted {
                            // Native OS paste already happened; never overwrite
                            // the OS clipboard from an eager retry.
                            return LazyEagerRetryDisposition::AlreadySettledDuplicate {
                                was_superseded: false,
                            };
                        }
                        if active.history_state == HistoryPersistState::NotStarted {
                            // Only upgrade in-place when we can PROVE the OS
                            // clipboard still holds this exact promise revision.
                            // Unknown revision (`None`) or any changed OS
                            // revision (e.g. user copied B while `Finished` IPC
                            // is still delayed) MUST be treated as superseded!
                            if let (Some(reg_rev), Some(cur_rev)) =
                                (active.registered_revision, current_revision)
                            {
                                if reg_rev == cur_rev {
                                    return LazyEagerRetryDisposition::UpgradeActiveUnpastedPromise {
                                        registration_id: active.registration_id,
                                        offer_id: message_id,
                                        registered_revision: reg_rev,
                                    };
                                }
                            }
                        }
                    }
                }
                LazyEagerRetryDisposition::AlreadySettledDuplicate {
                    was_superseded: true,
                }
            }
        }
    }

    /// Determine how an incoming eager event (`TextPayload`, `ImagePayload`,
    /// or `CompositePayload`) should settle relative to prior lazy offers for
    /// the same `(source_device_id, message_id)` given the current OS clipboard
    /// revision `current_revision`.
    pub fn eager_retry_disposition(
        &self,
        source_device_id: &str,
        message_id: MessageId,
        current_revision: Option<i64>,
    ) -> LazyEagerRetryDisposition {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::classify_eager_locked(
            &mut guard,
            source_device_id,
            message_id,
            current_revision,
            now,
        )
    }

    /// Atomically evaluate and claim an active unpasted lazy promise for eager
    /// upgrade under a single lock, eliminating TOCTOU races between inspection
    /// and claiming.
    pub fn acquire_eager_upgrade(
        &self,
        source_device_id: &str,
        message_id: MessageId,
        current_revision: Option<i64>,
    ) -> BeginEagerUpgradeOutcome {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match Self::classify_eager_locked(
            &mut guard,
            source_device_id,
            message_id,
            current_revision,
            now,
        ) {
            LazyEagerRetryDisposition::NormalEager => BeginEagerUpgradeOutcome::NormalEager,
            LazyEagerRetryDisposition::AlreadySettledDuplicate { was_superseded } => {
                BeginEagerUpgradeOutcome::AlreadySettled { was_superseded }
            }
            LazyEagerRetryDisposition::InFlight { kind, watcher } => {
                BeginEagerUpgradeOutcome::InFlight { kind, watcher }
            }
            LazyEagerRetryDisposition::UpgradeActiveUnpastedPromise {
                registration_id,
                offer_id,
                registered_revision,
            } => {
                if let Some(active) = guard.active.as_mut() {
                    active.history_state = HistoryPersistState::InProgress;
                }
                let (tx, _rx) = watch::channel(None);
                guard.in_progress.insert(
                    (source_device_id.to_string(), offer_id),
                    InFlightEntry {
                        kind: InFlightKind::EagerUpgrade,
                        tx,
                    },
                );
                BeginEagerUpgradeOutcome::Acquired {
                    registration_id,
                    offer_id,
                    registered_revision,
                }
            }
        }
    }

    /// Commit an eager upgrade of an active unpasted lazy promise: wakes all
    /// waiters, records terminal state (`Accepted` or `Superseded`) and durable
    /// history marker (unless superseded without writing), and clears the
    /// matching active lazy entry so late paste callbacks cannot duplicate work.
    pub fn complete_eager_upgrade(
        &self,
        source_device_id: &str,
        registration_id: u64,
        offer_id: MessageId,
        was_superseded: bool,
    ) {
        let now = Instant::now();
        let inflight = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (source_device_id.to_string(), offer_id);
            let removed = guard.in_progress.remove(&key);
            if was_superseded {
                guard.remember_terminal(
                    source_device_id.to_string(),
                    offer_id,
                    LazyOfferAckStatus::Superseded,
                    now,
                );
            } else {
                guard.remember_terminal(
                    source_device_id.to_string(),
                    offer_id,
                    LazyOfferAckStatus::Accepted,
                    now,
                );
                guard.remember_persisted(source_device_id.to_string(), offer_id, now);
            }
            let should_clear = guard.active.as_ref().is_some_and(|active| {
                active.registration_id == registration_id && active.offer.offer_id == offer_id
            });
            if should_clear {
                guard.active = None;
            }
            removed
        };
        if let Some(entry) = inflight {
            let _ = entry.tx.send(Some(if was_superseded {
                InFlightResolution::Superseded
            } else {
                InFlightResolution::Committed
            }));
        }
    }

    /// Release an in-progress eager upgrade after a retryable no-effect failure
    /// so the active unpasted lazy promise stays intact and any waiting retry
    /// wakes immediately to attempt delivery.
    pub fn abort_eager_upgrade(
        &self,
        source_device_id: &str,
        registration_id: u64,
        offer_id: MessageId,
    ) {
        let inflight = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (source_device_id.to_string(), offer_id);
            let removed = guard.in_progress.remove(&key);
            if let Some(active) = guard.active.as_mut() {
                if active.registration_id == registration_id
                    && active.offer.offer_id == offer_id
                    && active.history_state == HistoryPersistState::InProgress
                {
                    active.history_state = HistoryPersistState::NotStarted;
                }
            }
            removed
        };
        if let Some(entry) = inflight {
            let _ = entry.tx.send(Some(InFlightResolution::Aborted));
        }
    }

    /// Record that an eager receive path (`TextPayload`, `ImagePayload`, or
    /// `CompositePayload`) reached a durable terminal state for
    /// `(source_device_id, offer_id)` so subsequent retries in EITHER direction
    /// (including a later `ClipboardOffer` after re-enabling lazy mode) stay
    /// idempotent without overwriting newer local copies.
    pub fn record_eager_settled(
        &self,
        source_device_id: &str,
        offer_id: MessageId,
        was_superseded: bool,
    ) {
        let now = Instant::now();
        let inflight = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (source_device_id.to_string(), offer_id);
            let removed = guard.in_progress.remove(&key);
            let status = if was_superseded {
                LazyOfferAckStatus::Superseded
            } else {
                LazyOfferAckStatus::Accepted
            };
            guard.remember_terminal(source_device_id.to_string(), offer_id, status, now);
            guard.remember_persisted(source_device_id.to_string(), offer_id, now);
            guard.pending_history_recovery.retain(|claim| {
                !(claim.source_device_id == source_device_id && claim.offer.offer_id == offer_id)
            });
            let should_clear = guard.active.as_ref().is_some_and(|active| {
                active.source_device_id == source_device_id && active.offer.offer_id == offer_id
            });
            if should_clear {
                guard.active = None;
            }
            removed
        };
        if let Some(entry) = inflight {
            let _ = entry.tx.send(Some(if was_superseded {
                InFlightResolution::Superseded
            } else {
                InFlightResolution::Committed
            }));
        }
    }

    /// Convenience alias for recording a committed eager receive.
    pub fn mark_history_persisted_external(&self, source_device_id: &str, offer_id: MessageId) {
        self.record_eager_settled(source_device_id, offer_id, false);
    }

    /// Stage a remote offer in `pending` before asking the OS helper to
    /// register delayed formats. Uses the effective remaining TTL (never
    /// resetting elapsed source-side TTL) and does NOT disturb the currently
    /// active offer.
    pub fn begin_registration(
        &self,
        offer: ClipboardOffer,
        source_peer: String,
        source_device_id: String,
        local_token: [u8; 16],
    ) -> u64 {
        self.begin_registration_with_binding(
            offer,
            source_peer,
            source_device_id,
            local_token,
            None,
        )
    }

    pub fn begin_registration_with_binding(
        &self,
        offer: ClipboardOffer,
        source_peer: String,
        source_device_id: String,
        local_token: [u8; 16],
        native_binding: Option<NativeRegistrationBinding>,
    ) -> u64 {
        let now = Instant::now();
        let remaining_ms = effective_remaining_ttl_ms(&offer, unix_timestamp_ms()).unwrap_or(0);
        let expires_at = now + Duration::from_millis(remaining_ms);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.next_registration_id = guard.next_registration_id.saturating_add(1);
        let registration_id = guard.next_registration_id;
        guard.pending.insert(
            registration_id,
            OfferEntry {
                registration_id,
                offer,
                source_peer,
                source_device_id,
                local_token,
                registered_revision: None,
                native_binding,
                expires_at,
                history_state: HistoryPersistState::NotStarted,
                native_pasted: false,
                durable_claimed: false,
                state: MaterializationState::Pending,
            },
        );
        registration_id
    }

    /// Promote a previously staged pending registration into the active slot
    /// once the OS helper confirms `LazyRegisterStatus::Ok`.
    ///
    /// Returns `false` if this registration was already aborted, timed out, or
    /// superseded by a newer committed registration or local copy.
    pub fn commit_registration(&self, registration_id: u64, revision: Option<i64>) -> bool {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(mut entry) = guard.pending.remove(&registration_id) else {
            return false;
        };
        if registration_id < guard.min_commit_registration_id || entry.expires_at <= now {
            return false;
        }
        entry.registered_revision = revision;
        let source_device_id = entry.source_device_id.clone();
        let offer_id = entry.offer.offer_id;
        guard.min_commit_registration_id = registration_id.saturating_add(1);
        guard.pending.retain(|&id, _| id > registration_id);
        guard.active = Some(entry);
        guard.remember_terminal(
            source_device_id,
            offer_id,
            LazyOfferAckStatus::Accepted,
            now,
        );
        true
    }

    /// Abort a pending registration that failed, timed out, or was superseded
    /// on the OS clipboard. Leaves any existing `active` offer untouched.
    pub fn abort_registration(&self, registration_id: u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending.remove(&registration_id);
    }

    /// Convenience helper for direct registration (stages + immediately commits).
    pub fn install_offer(
        &self,
        offer: ClipboardOffer,
        source_peer: String,
        source_device_id: String,
        local_token: [u8; 16],
        registered_revision: Option<i64>,
    ) -> u64 {
        let reg_id = self.begin_registration(offer, source_peer, source_device_id, local_token);
        let committed = self.commit_registration(reg_id, registered_revision);
        debug_assert!(committed);
        reg_id
    }

    /// True when the observed OS clipboard revision is our own active lazy
    /// pasteboard registration, so the monitor must NOT read promised formats.
    pub fn is_own_lazy_revision(&self, revision: Option<i64>) -> bool {
        let Some(revision) = revision else {
            return false;
        };
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .active
            .as_ref()
            .is_some_and(|active| active.registered_revision == Some(revision))
    }

    /// True when an eager `org.tailsync.lazy-offer` token matches the active
    /// or a pending lazy offer.
    pub fn matches_offer_token(&self, token: &[u8]) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .active
            .as_ref()
            .is_some_and(|active| active.local_token.as_slice() == token)
            || guard
                .pending
                .values()
                .any(|pending| pending.local_token.as_slice() == token)
    }

    /// Return the currently active offer metadata while it can still be pasted.
    pub fn active_offer(&self) -> Option<(ClipboardOffer, String)> {
        self.active_instance()
            .map(|(_, offer, source)| (offer, source))
    }

    /// Return the active instance if it can still fetch or holds a verified local payload.
    pub fn active_instance(&self) -> Option<(u64, ClipboardOffer, String)> {
        let now = Instant::now();
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .active
            .as_ref()
            .filter(|active| {
                active.expires_at > now
                    || matches!(active.state, MaterializationState::Materialized(_))
            })
            .map(|active| {
                (
                    active.registration_id,
                    active.offer.clone(),
                    active.source_peer.clone(),
                )
            })
    }

    pub fn owns_native_promise(&self, registration_id: u64, offer_id: MessageId) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .find_instance_for_fetch_mut(registration_id, offer_id)
            .is_some()
    }

    /// Claim single-flight materialization for an exact `(registration_id, offer_id)`
    /// instance, isolating same-`offer_id` retries from stale helper callbacks.
    pub fn begin_fetch_or_wait_for_instance(
        &self,
        registration_id: u64,
        offer_id: MessageId,
    ) -> FetchClaim {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failed_cooldown = guard.failed_cooldown;
        if guard
            .find_instance_for_fetch_mut(registration_id, offer_id)
            .is_none()
        {
            return FetchClaim::Unavailable(
                "Lazy clipboard offer instance is no longer active".into(),
            );
        }
        Self::claim_from_entry(&mut guard, registration_id, failed_cooldown, now)
    }

    /// Claim single-flight materialization for `offer_id` (convenience lookup
    /// preferring `active`, then newest eligible `pending`).
    pub fn begin_fetch_or_wait(&self, offer_id: MessageId) -> FetchClaim {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let failed_cooldown = guard.failed_cooldown;
        let Some(registration_id) = guard
            .find_for_fetch_mut(offer_id)
            .map(|entry| entry.registration_id)
        else {
            return FetchClaim::Unavailable("Lazy clipboard offer is no longer active".into());
        };
        Self::claim_from_entry(&mut guard, registration_id, failed_cooldown, now)
    }

    fn claim_from_entry(
        guard: &mut LazyManagerState,
        registration_id: u64,
        failed_cooldown: Duration,
        now: Instant,
    ) -> FetchClaim {
        let entry = if guard
            .active
            .as_ref()
            .is_some_and(|a| a.registration_id == registration_id)
        {
            guard.active.as_mut().expect("active checked")
        } else if let Some(pending) = guard.pending.get_mut(&registration_id) {
            pending
        } else {
            return FetchClaim::Unavailable("Lazy clipboard offer is no longer active".into());
        };
        if entry.expires_at <= now && !matches!(entry.state, MaterializationState::Materialized(_))
        {
            if guard
                .active
                .as_ref()
                .is_some_and(|a| a.registration_id == registration_id)
            {
                guard.active = None;
            } else {
                guard.pending.remove(&registration_id);
            }
            return FetchClaim::Unavailable("Lazy clipboard offer expired".into());
        }
        match &entry.state {
            MaterializationState::Materialized(payload) => FetchClaim::Cached(payload.clone()),
            MaterializationState::Fetching(rx) => FetchClaim::Wait(rx.clone()),
            MaterializationState::Failed { message, failed_at }
                if now.duration_since(*failed_at) < failed_cooldown =>
            {
                FetchClaim::Unavailable(message.clone())
            }
            MaterializationState::Pending | MaterializationState::Failed { .. } => {
                let (tx, rx) = watch::channel(None);
                entry.state = MaterializationState::Fetching(rx);
                FetchClaim::Leader {
                    registration_id: entry.registration_id,
                    offer: entry.offer.clone(),
                    source_peer: entry.source_peer.clone(),
                    source_device_id: entry.source_device_id.clone(),
                    notifier: tx,
                }
            }
        }
    }

    /// Complete an in-flight fetch for a specific registration instance,
    /// caching a verified payload or recording a brief failure cooldown, and
    /// waking all waiting format callbacks.
    ///
    /// Returns `true` only when `result` is `Ok` AND the registration is still
    /// live and unexpired.
    pub fn finish_fetch(
        &self,
        registration_id: u64,
        offer_id: MessageId,
        result: FetchResult,
        notifier: watch::Sender<Option<FetchResult>>,
    ) -> bool {
        let now = Instant::now();
        let (committed, wire_result) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = guard.find_entry_mut(registration_id, offer_id) {
                if entry.expires_at <= now {
                    let msg = "Lazy clipboard offer expired".to_string();
                    entry.state = MaterializationState::Failed {
                        message: msg.clone(),
                        failed_at: now,
                    };
                    (false, Err(msg))
                } else {
                    match &result {
                        Ok(payload) => {
                            entry.state = MaterializationState::Materialized(payload.clone());
                            (true, result)
                        }
                        Err(message) => {
                            entry.state = MaterializationState::Failed {
                                message: message.clone(),
                                failed_at: now,
                            };
                            (false, result)
                        }
                    }
                }
            } else {
                // Offer was superseded/cleared while fetching: never resurrect
                // or report success for a dead registration.
                let err = match result {
                    Ok(_) => Err("Lazy clipboard offer was superseded".to_string()),
                    Err(e) => Err(e),
                };
                (false, err)
            }
        };
        let _ = notifier.send(Some(wire_result));
        committed
    }

    /// Atomically claim local History persistence (`NotStarted -> InProgress`)
    /// for a materialized offer bound to `registration_id` AFTER the OS helper
    /// confirms timely native clipboard rendering.
    ///
    /// Does NOT mark the entry `Committed` until the caller invokes
    /// [`Self::complete_history_persistence`] after `HistoryDB` returns `Ok(())`.
    /// On DB failure or task cancellation, the caller invokes
    /// [`Self::release_history_persistence`] so the claim returns to `NotStarted`
    /// and a bounded retry or subsequent timely paste can recover without
    /// duplicating rows.
    /// Return `(offer, source_device_id, source_peer, already_durable_claimed)` for a live
    /// registration so the daemon can commit a write-ahead durable journal claim
    /// before sending `ProvideResult { ok: true }` to the OS helper.
    pub fn provide_claim_metadata(
        &self,
        registration_id: u64,
        offer_id: MessageId,
    ) -> Option<(ClipboardOffer, String, String, bool)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.find_instance_for_fetch_mut(registration_id, offer_id)?;
        Some((
            entry.offer.clone(),
            entry.source_device_id.clone(),
            entry.source_peer.clone(),
            entry.durable_claimed,
        ))
    }

    pub fn mark_durable_claimed(&self, registration_id: u64, offer_id: MessageId) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.find_entry_mut(registration_id, offer_id) {
            entry.durable_claimed = true;
        }
    }

    /// Enqueue an already-pasted item whose immediate `HistoryDB` persistence
    /// failed so a background recovery pass can persist it once storage/DB is
    /// writable, without relying on another OS renderer callback.
    pub fn defer_history_persistence(&self, claim: HistoryPersistenceClaim) {
        let now = Instant::now();
        let inflight = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.prune_seen(now);
            let key = (claim.source_device_id.clone(), claim.offer.offer_id);
            let removed = guard.in_progress.remove(&key);
            if let Some(entry) = guard.find_entry_mut(claim.registration_id, claim.offer.offer_id) {
                if entry.history_state == HistoryPersistState::InProgress {
                    entry.history_state = HistoryPersistState::NotStarted;
                }
            }
            if !guard.persisted_history.contains_key(&key)
                && !guard.pending_history_recovery.iter().any(|existing| {
                    existing.source_device_id == claim.source_device_id
                        && existing.offer.offer_id == claim.offer.offer_id
                })
            {
                while guard.pending_history_recovery.len() >= MAX_PENDING_HISTORY_RECOVERY {
                    guard.pending_history_recovery.pop_front();
                }
                guard.pending_history_recovery.push_back(claim);
            }
            removed
        };
        if let Some(entry) = inflight {
            let _ = entry.tx.send(Some(InFlightResolution::Aborted));
        }
    }

    pub fn has_pending_history_recovery(&self) -> bool {
        !self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending_history_recovery
            .is_empty()
    }

    /// Pop the next deferred history persistence claim and mark it in-progress
    /// (`InFlightKind::PasteHistoryPersist`) so concurrent retries wait cleanly.
    pub fn claim_next_pending_history_recovery(&self) -> Option<HistoryPersistenceClaim> {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.prune_seen(now);
        while let Some(claim) = guard.pending_history_recovery.pop_front() {
            let key = (claim.source_device_id.clone(), claim.offer.offer_id);
            if guard.persisted_history.contains_key(&key) {
                continue;
            }
            if guard.in_progress.contains_key(&key) {
                guard.pending_history_recovery.push_back(claim);
                return None;
            }
            if let Some(entry) = guard.find_entry_mut(claim.registration_id, claim.offer.offer_id) {
                entry.history_state = HistoryPersistState::InProgress;
            }
            let (tx, _rx) = watch::channel(None);
            guard.in_progress.insert(
                key,
                InFlightEntry {
                    kind: InFlightKind::PasteHistoryPersist,
                    tx,
                },
            );
            return Some(claim);
        }
        None
    }

    pub fn claim_history_persistence(
        &self,
        registration_id: u64,
        offer_id: MessageId,
    ) -> Option<HistoryPersistenceClaim> {
        let now = Instant::now();
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.prune_seen(now);
        let (offer, payload, source_peer, source_device_id) = {
            let entry = guard.find_entry_mut(registration_id, offer_id)?;
            if entry.history_state != HistoryPersistState::NotStarted {
                return None;
            }
            let MaterializationState::Materialized(ref payload) = entry.state else {
                return None;
            };
            (
                entry.offer.clone(),
                payload.clone(),
                entry.source_peer.clone(),
                entry.source_device_id.clone(),
            )
        };
        let key = (source_device_id.clone(), offer_id);
        if guard.persisted_history.contains_key(&key)
            || guard.in_progress.contains_key(&key)
            || guard.pending_history_recovery.iter().any(|existing| {
                existing.source_device_id == source_device_id && existing.offer.offer_id == offer_id
            })
        {
            return None;
        }
        if let Some(entry) = guard.find_entry_mut(registration_id, offer_id) {
            entry.history_state = HistoryPersistState::InProgress;
            entry.native_pasted = true;
        }
        let (tx, _rx) = watch::channel(None);
        guard.in_progress.insert(
            key,
            InFlightEntry {
                kind: InFlightKind::PasteHistoryPersist,
                tx,
            },
        );
        Some(HistoryPersistenceClaim {
            registration_id,
            offer,
            payload,
            source_peer,
            source_device_id,
        })
    }

    /// Finalize an in-progress history claim (`InProgress -> Committed`) ONLY
    /// after `HistoryDB` returns `Ok(())`.
    pub fn complete_history_persistence(
        &self,
        registration_id: u64,
        offer_id: MessageId,
        source_device_id: &str,
    ) {
        let now = Instant::now();
        let inflight = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (source_device_id.to_string(), offer_id);
            let removed = guard.in_progress.remove(&key);
            guard.pending_history_recovery.retain(|claim| {
                !(claim.source_device_id == source_device_id && claim.offer.offer_id == offer_id)
            });
            guard.remember_terminal(
                source_device_id.to_string(),
                offer_id,
                LazyOfferAckStatus::Accepted,
                now,
            );
            guard.remember_persisted(source_device_id.to_string(), offer_id, now);
            if let Some(entry) = guard.find_entry_mut(registration_id, offer_id) {
                entry.history_state = HistoryPersistState::Committed;
            }
            removed
        };
        if let Some(entry) = inflight {
            let _ = entry.tx.send(Some(InFlightResolution::Committed));
        }
    }

    /// Release an in-progress history claim (`InProgress -> NotStarted`) after
    /// a `HistoryDB` failure or task drop so a retry or subsequent timely paste
    /// can persist the row without double-writing.
    pub fn release_history_persistence(
        &self,
        registration_id: u64,
        offer_id: MessageId,
        source_device_id: &str,
    ) {
        let inflight = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (source_device_id.to_string(), offer_id);
            let removed = guard.in_progress.remove(&key);
            if let Some(entry) = guard.find_entry_mut(registration_id, offer_id) {
                if entry.history_state == HistoryPersistState::InProgress {
                    entry.history_state = HistoryPersistState::NotStarted;
                }
            }
            removed
        };
        if let Some(entry) = inflight {
            let _ = entry.tx.send(Some(InFlightResolution::Aborted));
        }
    }

    /// Clear the active lazy offer when the OS helper reports `Finished` for an
    /// exact `(registration_id, offer_id)` instance. Never clobbers a newer
    /// active instance even when it shares the same `offer_id` (e.g. retry).
    pub fn clear_if_matching_instance(&self, registration_id: u64, offer_id: MessageId) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let should_clear = guard.active.as_ref().is_some_and(|active| {
            active.registration_id == registration_id && active.offer.offer_id == offer_id
        });
        if should_clear {
            guard.active = None;
        }
        if guard
            .pending
            .get(&registration_id)
            .is_some_and(|pending| pending.offer.offer_id == offer_id)
        {
            guard.pending.remove(&registration_id);
        }
    }

    pub fn clear_helper_session(&self, session_id: u64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let belongs_to_session = |entry: &OfferEntry| {
            entry
                .native_binding
                .is_some_and(|binding| binding.session_id == session_id)
        };
        if guard.active.as_ref().is_some_and(belongs_to_session) {
            guard.active = None;
        }
        guard.pending.retain(|_, entry| !belongs_to_session(entry));
    }

    /// Supersede only registrations older than a confirmed local clipboard copy.
    pub fn supersede_local_revision(
        &self,
        revision: i64,
        current_revision: impl FnOnce() -> Option<i64>,
    ) -> Vec<(u64, MessageId)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if current_revision() != Some(revision) {
            return Vec::new();
        }
        let now = Instant::now();
        let mut cleared = Vec::new();
        if guard
            .active
            .as_ref()
            .is_some_and(|entry| entry.registered_revision != Some(revision))
        {
            if let Some(active) = guard.active.take() {
                cleared.push((active.registration_id, active.offer.offer_id));
            }
        }
        let mut superseded = Vec::new();
        guard.pending.retain(|&id, entry| {
            if entry
                .native_binding
                .and_then(|binding| binding.expected_revision)
                == Some(revision)
            {
                return true;
            }
            cleared.push((id, entry.offer.offer_id));
            superseded.push((entry.source_device_id.clone(), entry.offer.offer_id));
            false
        });
        for (source, offer_id) in superseded {
            guard.remember_terminal(source, offer_id, LazyOfferAckStatus::Superseded, now);
        }
        cleared
    }

    /// Supersede all active and in-flight lazy registrations because a local
    /// clipboard copy occurred. Advances `min_commit_registration_id` so no
    /// already-started registration can commit afterward, and returns the exact
    /// `(registration_id, offer_id)` instances that were superseded so callers
    /// can send targeted `Clear` commands to the OS helper without risking
    /// wiping a future registration (even for the same `offer_id`).
    pub fn supersede_local(&self) -> Vec<(u64, MessageId)> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut cleared = Vec::new();
        if let Some(active) = guard.active.take() {
            cleared.push((active.registration_id, active.offer.offer_id));
        }
        for (_, pending) in guard.pending.drain() {
            cleared.push((pending.registration_id, pending.offer.offer_id));
        }
        guard.min_commit_registration_id = guard.next_registration_id.saturating_add(1);
        cleared
    }
}

/// Map a [`ClipboardOffer`]'s canonical format mask into macOS Pasteboard UTIs
/// to promise via `NSPasteboardItemDataProvider`. RTFD requires native preflight
/// and is not implied by HTML. An empty map rejects an ambiguous legacy offer.
pub fn macos_formats_for_offer(offer: &ClipboardOffer) -> Vec<&'static str> {
    if offer
        .formats
        .contains(LazyFormatMask::HTML | LazyFormatMask::RTF)
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    if offer.formats.contains(LazyFormatMask::FILE_PATHS) {
        out.push("public.file-url");
        return out;
    }
    if offer.formats.contains(LazyFormatMask::HTML) {
        out.push("public.html");
    }
    if offer.formats.contains(LazyFormatMask::RTF) {
        out.push("public.rtf");
    }
    if offer.formats.contains(LazyFormatMask::PNG)
        || offer.formats.contains(LazyFormatMask::IMAGE_BITMAP)
    {
        out.push("public.png");
    }
    if offer.formats.contains(LazyFormatMask::PLAIN_TEXT) {
        out.push("public.utf8-plain-text");
    }
    out
}

/// Map a [`ClipboardOffer`]'s canonical format mask into Windows clipboard
/// format names to promise via `SetClipboardData(fmt, NULL)`. An empty map
/// rejects an ambiguous legacy offer whose RTF could be dropped during rendering.
pub fn windows_formats_for_offer(offer: &ClipboardOffer) -> Vec<&'static str> {
    if offer
        .formats
        .contains(LazyFormatMask::HTML | LazyFormatMask::RTF)
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    if offer.formats.contains(LazyFormatMask::FILE_PATHS) {
        out.push("CF_HDROP");
        return out;
    }
    if offer.formats.contains(LazyFormatMask::HTML) {
        out.push("HTML Format");
    }
    if offer.formats.contains(LazyFormatMask::RTF) {
        out.push("Rich Text Format");
    }
    if offer.formats.contains(LazyFormatMask::PNG) {
        out.push("PNG");
    }
    if offer.formats.contains(LazyFormatMask::IMAGE_BITMAP) {
        out.push("CF_DIBV5");
    }
    if offer.formats.contains(LazyFormatMask::PLAIN_TEXT) {
        out.push("CF_UNICODETEXT");
    }
    out
}

/// Render one macOS pasteboard UTI's bytes from a materialized remote payload.
/// For `public.file-url`, returns the UTF-8 path for `item_index` so the Swift
/// helper can convert it into `URL(fileURLWithPath:).absoluteString`.
pub fn render_macos_format(
    payload: &MaterializedPayload,
    format_name: &str,
    item_index: usize,
) -> Result<Vec<u8>, String> {
    match payload {
        MaterializedPayload::Text(text) => {
            if format_name == "public.utf8-plain-text" {
                Ok(text.as_bytes().to_vec())
            } else {
                Err(format!("Unsupported macOS text format: {format_name}"))
            }
        }
        MaterializedPayload::Image(image) => {
            if format_name == "public.png" {
                image.with_packed_bytes(|bytes| {
                    let packed = PackedImage::try_from(bytes).map_err(|e| e.to_string())?;
                    let _lease = reserve_image_render(packed.rgba.len())?;
                    composite::packed_to_png(packed.width, packed.height, packed.rgba)
                        .map_err(|e| e.to_string())
                })
            } else {
                Err(format!("Unsupported macOS image format: {format_name}"))
            }
        }
        MaterializedPayload::Composite(composite) => composite.render_format(
            &composite.macos_snapshot,
            composite::to_macos_snapshot,
            format_name,
        ),
        MaterializedPayload::Files(files) => {
            if format_name != "public.file-url" {
                return Err(format!("Unsupported macOS file format: {format_name}"));
            }
            let file = files
                .get(item_index)
                .ok_or_else(|| format!("File item index {item_index} out of range"))?;
            Ok(file.path.to_string_lossy().as_bytes().to_vec())
        }
    }
}

fn reserve_image_render(rgba_bytes: usize) -> Result<PipelineLease, String> {
    composite::budgets::lazy_paste()
        .reserve_pipeline(4 * rgba_bytes as u64 + 1024 * 1024)
        .map_err(|e| e.to_string())
}

/// Render one Windows clipboard format's bytes from a materialized remote
/// payload. For `CF_HDROP`, returns UTF-8 newline-delimited local file paths
/// for the Windows helper to pack into a `DROPFILES` `HGLOBAL`.
pub fn render_windows_format(
    payload: &MaterializedPayload,
    format_name: &str,
) -> Result<Vec<u8>, String> {
    match payload {
        MaterializedPayload::Text(text) => {
            if format_name == "CF_UNICODETEXT" {
                let mut bytes = Vec::with_capacity((text.len() + 1) * 2);
                for unit in text.encode_utf16().chain(std::iter::once(0u16)) {
                    bytes.extend_from_slice(&unit.to_le_bytes());
                }
                Ok(bytes)
            } else {
                Err(format!("Unsupported Windows text format: {format_name}"))
            }
        }
        MaterializedPayload::Image(image) => image.with_packed_bytes(|bytes| {
            let packed = PackedImage::try_from(bytes).map_err(|e| e.to_string())?;
            let _lease = reserve_image_render(packed.rgba.len())?;
            match format_name {
                "PNG" => composite::packed_to_png(packed.width, packed.height, packed.rgba)
                    .map_err(|e| e.to_string()),
                "CF_DIBV5" => bitmap::encode_dib_v5(packed).map_err(|e| e.to_string()),
                _ => Err(format!("Unsupported Windows image format: {format_name}")),
            }
        }),
        MaterializedPayload::Composite(composite) => {
            if format_name == "CF_DIBV5" {
                let png = composite
                    .bundle()
                    .representation(Mime::Png)
                    .ok_or_else(|| "Format CF_DIBV5 not present in composite bundle".to_string())?;
                let rgba_bytes = composite::png_rgba_size(png).map_err(|e| e.to_string())?;
                let _lease = reserve_image_render(rgba_bytes)?;
                let packed_bytes = composite::png_to_packed(png).map_err(|e| e.to_string())?;
                let packed =
                    PackedImage::try_from(packed_bytes.as_slice()).map_err(|e| e.to_string())?;
                return bitmap::encode_dib_v5(packed).map_err(|e| e.to_string());
            }
            composite.render_format(
                &composite.windows_snapshot,
                composite::to_windows_snapshot,
                format_name,
            )
        }
        MaterializedPayload::Files(files) => {
            if format_name != "CF_HDROP" {
                return Err(format!("Unsupported Windows file format: {format_name}"));
            }
            let joined = files
                .iter()
                .map(|file| file.path.to_string_lossy())
                .collect::<Vec<_>>()
                .join("\n");
            Ok(joined.into_bytes())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composite::{Completeness, Representation};
    use crate::protocol::pack_rgba_image;

    #[test]
    fn local_copy_clears_only_active_and_pending_offers_for_older_revisions() {
        let manager = LazyClipboardManager::new();
        let packed = pack_rgba_image(1, 1, &[0; 4]).unwrap();
        let register = |byte, expected_revision| {
            let offer = build_offer_for_event(
                true,
                Command::ImagePayload,
                MessageId([byte; 16]),
                unix_timestamp_ms(),
                &packed,
            )
            .unwrap()
            .unwrap();
            manager.begin_registration_with_binding(
                offer,
                "peer".into(),
                "device".into(),
                [byte; 16],
                Some(NativeRegistrationBinding {
                    session_id: 1,
                    expected_revision,
                }),
            )
        };
        let active = register(1, Some(10));
        assert!(manager.commit_registration(active, Some(11)));
        let stale = register(2, Some(11));
        let fresh = register(3, Some(12));
        assert!(manager.supersede_local_revision(10, || Some(12)).is_empty());
        assert!(manager.is_own_lazy_revision(Some(11)));
        let mut cleared = manager.supersede_local_revision(12, || Some(12));
        cleared.sort_unstable_by_key(|(id, _)| *id);
        assert_eq!(
            cleared,
            vec![(active, MessageId([1; 16])), (stale, MessageId([2; 16]))]
        );
        assert!(!manager.commit_registration(stale, Some(12)));
        assert_eq!(
            manager.prior_terminal_status("device", MessageId([2; 16])),
            Some(LazyOfferAckStatus::Superseded)
        );
        assert!(manager.commit_registration(fresh, Some(13)));
        assert!(manager.supersede_local_revision(12, || Some(13)).is_empty());
        assert!(manager.supersede_local_revision(13, || Some(13)).is_empty());
        assert!(manager.is_own_lazy_revision(Some(13)));
    }

    #[test]
    fn hybrid_policy_pushes_small_text_eagerly_and_defers_heavy_payloads() {
        assert!(!should_use_lazy_offer(true, LazyOfferKind::Text, 1024));
        assert!(!should_use_lazy_offer(
            true,
            LazyOfferKind::Text,
            LAZY_TEXT_EAGER_THRESHOLD
        ));
        assert!(should_use_lazy_offer(
            true,
            LazyOfferKind::Text,
            LAZY_TEXT_EAGER_THRESHOLD + 1
        ));
        assert!(should_use_lazy_offer(true, LazyOfferKind::Image, 12));
        assert!(should_use_lazy_offer(true, LazyOfferKind::Composite, 12));
        // File batches remain on the durable 24-hour resumable transfer path.
        assert!(!should_use_lazy_offer(true, LazyOfferKind::FileBatch, 12));
        assert!(!should_use_lazy_offer(false, LazyOfferKind::Image, 1024));
    }

    #[test]
    fn build_offer_extracts_exact_formats_for_each_payload_kind() {
        let id = MessageId::random();
        let ts = 1_700_000_000_000;
        assert!(
            build_offer_for_event(true, Command::TextPayload, id, ts, b"123456")
                .unwrap()
                .is_none()
        );

        let big_text = vec![b'7'; LAZY_TEXT_EAGER_THRESHOLD + 10];
        let text_offer = build_offer_for_event(true, Command::TextPayload, id, ts, &big_text)
            .unwrap()
            .unwrap();
        assert_eq!(text_offer.kind, LazyOfferKind::Text);
        assert_eq!(
            macos_formats_for_offer(&text_offer),
            vec!["public.utf8-plain-text"]
        );
        assert_eq!(
            windows_formats_for_offer(&text_offer),
            vec!["CF_UNICODETEXT"]
        );

        let packed = pack_rgba_image(2, 2, &[255; 16]).unwrap();
        let img_offer = build_offer_for_event(true, Command::ImagePayload, id, ts, &packed)
            .unwrap()
            .unwrap();
        assert_eq!(img_offer.image_dimensions, Some((2, 2)));
        assert_eq!(macos_formats_for_offer(&img_offer), vec!["public.png"]);
        assert_eq!(
            windows_formats_for_offer(&img_offer),
            vec!["PNG", "CF_DIBV5"]
        );

        let bundle = PortableBundle {
            representations: vec![
                Representation {
                    mime: Mime::Text,
                    bytes: b"hello".to_vec(),
                },
                Representation {
                    mime: Mime::Html,
                    bytes: b"<b>hello</b>".to_vec(),
                },
            ],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        let encoded = bundle.encode().unwrap();
        let comp_offer = build_offer_for_event(true, Command::CompositePayload, id, ts, &encoded)
            .unwrap()
            .unwrap();
        assert_eq!(
            macos_formats_for_offer(&comp_offer),
            vec!["public.html", "public.utf8-plain-text"]
        );
        assert_eq!(
            windows_formats_for_offer(&comp_offer),
            vec!["HTML Format", "CF_UNICODETEXT"]
        );
    }

    #[test]
    fn ts_lazy_08_document_compatibility_stays_eager_and_legacy_mixed_offer_is_rejected() {
        let id = MessageId::random();
        let ts = 1_700_000_000_000;
        let png = composite::packed_to_png(2, 1, &[255, 0, 0, 255, 0, 255, 0, 255]).unwrap();
        let html = b"<p>Hello <img src=\"tailsync-resource:1\"></p>";
        let token = b"tailsync-resource:1";
        let start = html.windows(token.len()).position(|w| w == token).unwrap();

        let mut article = PortableBundle {
            representations: vec![
                Representation {
                    mime: Mime::Rtf,
                    bytes: br"{\rtf1 Hello without image}".to_vec(),
                },
                Representation {
                    mime: Mime::Html,
                    bytes: html.to_vec(),
                },
                Representation {
                    mime: Mime::Text,
                    bytes: b"Hello".to_vec(),
                },
            ],
            resources: vec![composite::Resource { id: 1, png }],
            bindings: vec![composite::ResourceBinding {
                representation: 1,
                offset: start as u32,
                length: token.len() as u32,
                resource: 1,
            }],
            completeness: Completeness::Complete,
        };
        let encoded = article.encode().unwrap();
        assert!(
            build_offer_for_event(true, Command::CompositePayload, id, ts, &encoded)
                .unwrap()
                .is_none()
        );
        let legacy_offer = ClipboardOffer {
            offer_id: id,
            timestamp_ms: ts,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Composite,
            formats: LazyFormatMask::from_bits(
                LazyFormatMask::HTML | LazyFormatMask::RTF | LazyFormatMask::PLAIN_TEXT,
            )
            .unwrap(),
            total_bytes: encoded.len() as u64,
            content_digest: *blake3::hash(&encoded).as_bytes(),
            image_dimensions: None,
            files: vec![],
        };
        assert!(legacy_offer.validate().is_ok());
        assert!(macos_formats_for_offer(&legacy_offer).is_empty());
        assert!(windows_formats_for_offer(&legacy_offer).is_empty());

        let materialized = MaterializedPayload::composite(article.clone());
        assert!(render_macos_format(&materialized, "public.rtf", 0).is_err());
        assert!(render_windows_format(&materialized, "Rich Text Format").is_err());
        let MaterializedPayload::Composite(materialized) = materialized else {
            unreachable!();
        };
        assert_eq!(materialized.bundle(), &article);

        article.representations.remove(0);
        article.bindings[0].representation = 0;
        assert!(composite::restore::dependencies_complete(&article).unwrap());
        assert!(composite::to_windows_snapshot(&article).is_ok());
        assert!(
            build_offer_for_event(
                true,
                Command::CompositePayload,
                id,
                ts,
                &article.encode().unwrap()
            )
            .unwrap()
            .is_none(),
            "self-contained image-and-text HTML still needs native RTFD preflight without RTF"
        );
    }

    #[test]
    fn ts_lazy_08_rtf_stays_lazy_on_its_own_and_is_preserved_on_eager_fallback() {
        use composite::restore::{RestoreInput, RestorePlan, RestoreTarget};

        let id = MessageId::random();
        let ts = 1_700_000_000_000;
        let rtf = br"{\rtf1 \b styled text}";
        let mut bundle = PortableBundle {
            representations: vec![
                Representation {
                    mime: Mime::Rtf,
                    bytes: rtf.to_vec(),
                },
                Representation {
                    mime: Mime::Text,
                    bytes: b"styled text".to_vec(),
                },
            ],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        let make_offer = |bundle: &PortableBundle| {
            build_offer_for_event(
                true,
                Command::CompositePayload,
                id,
                ts,
                &bundle.encode().unwrap(),
            )
            .unwrap()
        };
        let rtf_offer = make_offer(&bundle).unwrap();
        assert_eq!(
            macos_formats_for_offer(&rtf_offer),
            vec!["public.rtf", "public.utf8-plain-text"]
        );
        assert_eq!(
            windows_formats_for_offer(&rtf_offer),
            vec!["Rich Text Format", "CF_UNICODETEXT"]
        );
        let materialized = MaterializedPayload::composite(bundle.clone());
        assert_eq!(
            render_macos_format(&materialized, "public.rtf", 0).unwrap(),
            rtf
        );
        let windows_rtf = render_windows_format(&materialized, "Rich Text Format").unwrap();
        assert_eq!(windows_rtf.strip_suffix(&[0]).unwrap(), rtf);

        bundle.representations.push(Representation {
            mime: Mime::Html,
            bytes: b"<b>styled text</b>".to_vec(),
        });
        assert!(make_offer(&bundle).is_none());
        for (target, rtf_name, html_name) in [
            (RestoreTarget::Macos, "public.rtf", "public.html"),
            (RestoreTarget::Windows, "Rich Text Format", "HTML Format"),
        ] {
            let plan = RestorePlan::portable_default(
                &bundle,
                RestoreInput {
                    source_platform: None,
                    requested_format: None,
                },
                target,
            )
            .unwrap();
            let formats = &plan.native().unwrap().formats;
            assert!(formats.iter().any(|format| format.name == html_name));
            let restored_rtf = &formats
                .iter()
                .find(|format| format.name == rtf_name)
                .unwrap()
                .bytes;
            assert_eq!(restored_rtf.strip_suffix(&[0]).unwrap_or(restored_rtf), rtf);
        }
    }

    #[tokio::test]
    async fn single_flight_manager_deduplicates_concurrent_pastes_and_persists_history_once() {
        let manager = LazyClipboardManager::new();
        let offer = ClipboardOffer {
            offer_id: MessageId([0x42; 16]),
            timestamp_ms: unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: 100_000,
            content_digest: [0x11; 32],
            image_dimensions: None,
            files: vec![],
        };
        let reg_id = manager.install_offer(
            offer.clone(),
            "macbook".into(),
            "dev-1".into(),
            [0x99; 16],
            Some(77),
        );
        assert!(manager.is_own_lazy_revision(Some(77)));
        assert!(!manager.is_own_lazy_revision(Some(78)));
        assert!(manager.matches_offer_token(&[0x99; 16]));

        let (claim_reg_id, notifier, mut waiter) = match manager
            .begin_fetch_or_wait_for_instance(reg_id, offer.offer_id)
        {
            FetchClaim::Leader {
                registration_id,
                notifier,
                ..
            } => {
                let wait = match manager.begin_fetch_or_wait_for_instance(reg_id, offer.offer_id) {
                    FetchClaim::Wait(rx) => rx,
                    _ => panic!("second concurrent paste must wait on leader"),
                };
                (registration_id, notifier, wait)
            }
            _ => panic!("first paste must become single-flight leader"),
        };
        assert_eq!(claim_reg_id, reg_id);

        let payload = Arc::new(MaterializedPayload::Text("materialized".into()));
        assert!(manager.finish_fetch(claim_reg_id, offer.offer_id, Ok(payload.clone()), notifier));
        waiter.changed().await.unwrap();
        assert!(waiter.borrow().as_ref().unwrap().is_ok());

        assert!(matches!(
            manager.begin_fetch_or_wait_for_instance(reg_id, offer.offer_id),
            FetchClaim::Cached(_)
        ));
        assert!(manager
            .claim_history_persistence(claim_reg_id, offer.offer_id)
            .is_some());
        assert!(manager
            .claim_history_persistence(claim_reg_id, offer.offer_id)
            .is_none());

        let cleared = manager.supersede_local();
        assert_eq!(cleared, vec![(reg_id, offer.offer_id)]);
        assert!(!manager.is_own_lazy_revision(Some(77)));
        assert!(matches!(
            manager.begin_fetch_or_wait_for_instance(reg_id, offer.offer_id),
            FetchClaim::Unavailable(_)
        ));
    }

    #[test]
    fn lazy_materialized_formats_remain_pastable_after_source_expiry() {
        let bundle = PortableBundle {
            representations: vec![
                Representation {
                    mime: Mime::Text,
                    bytes: b"clipboard text".to_vec(),
                },
                Representation {
                    mime: Mime::Html,
                    bytes: b"<b>clipboard text</b>".to_vec(),
                },
            ],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        let offer_id = MessageId::random();
        let offer = build_offer_for_event(
            true,
            Command::CompositePayload,
            offer_id,
            unix_timestamp_ms(),
            &bundle.encode().unwrap(),
        )
        .unwrap()
        .unwrap();
        let manager = LazyClipboardManager::new();
        let expire_active = || {
            manager
                .inner
                .lock()
                .unwrap()
                .active
                .as_mut()
                .unwrap()
                .expires_at = Instant::now();
        };
        let registration_id = manager.install_offer(
            offer.clone(),
            "peer".into(),
            "device".into(),
            [1; 16],
            Some(77),
        );
        let FetchClaim::Leader { notifier, .. } =
            manager.begin_fetch_or_wait_for_instance(registration_id, offer_id)
        else {
            panic!("first format must start materialization");
        };
        let payload = Arc::new(MaterializedPayload::composite(bundle));
        assert!(manager.finish_fetch(registration_id, offer_id, Ok(payload), notifier));
        expire_active();

        let FetchClaim::Cached(cached) =
            manager.begin_fetch_or_wait_for_instance(registration_id, offer_id)
        else {
            panic!("source expiry must not discard the already verified local payload");
        };
        assert_eq!(
            render_macos_format(&cached, "public.html", 0).unwrap(),
            b"<b>clipboard text</b>"
        );
        assert!(manager
            .claim_history_persistence(registration_id, offer_id)
            .is_some());
        manager.supersede_local();
        assert!(matches!(
            manager.begin_fetch_or_wait_for_instance(registration_id, offer_id),
            FetchClaim::Unavailable(_)
        ));

        let uncached_id =
            manager.install_offer(offer, "peer".into(), "device".into(), [2; 16], Some(78));
        expire_active();
        assert!(matches!(
            manager.begin_fetch_or_wait_for_instance(uncached_id, offer_id),
            FetchClaim::Unavailable(_)
        ));
    }

    #[tokio::test]
    async fn pending_registration_preserves_active_offer_on_failure_and_blocks_stale_commit() {
        let manager = LazyClipboardManager::new();
        let make_offer = |byte: u8| ClipboardOffer {
            offer_id: MessageId([byte; 16]),
            timestamp_ms: unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: 100_000,
            content_digest: [byte; 32],
            image_dimensions: None,
            files: vec![],
        };
        let offer_a = make_offer(0xaa);
        let offer_b = make_offer(0xbb);
        let offer_c = make_offer(0xcc);

        // Offer A commits at OS revision 10.
        let reg_a = manager.begin_registration(offer_a.clone(), "mac".into(), "d1".into(), [1; 16]);
        assert!(manager.commit_registration(reg_a, Some(10)));
        assert!(manager.is_own_lazy_revision(Some(10)));

        // Offer B starts registering; A MUST still be active & pasteable, AND rapid paste on B also works.
        let reg_b = manager.begin_registration(offer_b.clone(), "mac".into(), "d1".into(), [2; 16]);
        assert_eq!(manager.active_offer().unwrap().0.offer_id, offer_a.offer_id);
        assert!(manager.is_own_lazy_revision(Some(10)));
        assert!(manager.matches_offer_token(&[1; 16]));
        assert!(manager.matches_offer_token(&[2; 16]));

        // Offer B fails / is superseded -> abort_registration leaves A untouched and pasteable!
        manager.abort_registration(reg_b);
        assert!(!manager.commit_registration(reg_b, Some(11)));
        assert_eq!(manager.active_offer().unwrap().0.offer_id, offer_a.offer_id);
        assert!(manager.is_own_lazy_revision(Some(10)));
        match manager.begin_fetch_or_wait_for_instance(reg_a, offer_a.offer_id) {
            FetchClaim::Leader {
                registration_id,
                notifier,
                ..
            } => {
                assert_eq!(registration_id, reg_a);
                let payload = Arc::new(MaterializedPayload::Text("still-a".into()));
                assert!(manager.finish_fetch(
                    registration_id,
                    offer_a.offer_id,
                    Ok(payload),
                    notifier
                ));
            }
            _ => panic!("offer A must remain pasteable after offer B fails"),
        }

        // Concurrent registrations B2 and C: if C commits first, late commit of B2 MUST fail
        // and cannot resurrect B2 or overwrite C!
        let reg_b2 =
            manager.begin_registration(offer_b.clone(), "mac".into(), "d1".into(), [3; 16]);
        let reg_c = manager.begin_registration(offer_c.clone(), "mac".into(), "d1".into(), [4; 16]);
        assert!(manager.commit_registration(reg_c, Some(12)));
        assert!(!manager.commit_registration(reg_b2, Some(11)));
        assert_eq!(manager.active_offer().unwrap().0.offer_id, offer_c.offer_id);
        assert!(manager.is_own_lazy_revision(Some(12)));

        // Late Finished/Clear for older instances A or B must NOT clear active offer C!
        manager.clear_if_matching_instance(reg_a, offer_a.offer_id);
        manager.clear_if_matching_instance(reg_b2, offer_b.offer_id);
        assert_eq!(manager.active_offer().unwrap().0.offer_id, offer_c.offer_id);

        // Same-offer_id retry isolation: A1 aborts/times out, A2 commits with the
        // EXACT SAME offer_id; stale clear_if_matching_instance(reg_a1, offer_id)
        // or stale begin_fetch_or_wait_for_instance(reg_a1, offer_id) MUST NOT
        // affect A2!
        let offer_retry = make_offer(0xdd);
        let reg_a1 =
            manager.begin_registration(offer_retry.clone(), "mac".into(), "d1".into(), [6; 16]);
        manager.abort_registration(reg_a1);
        let reg_a2 =
            manager.begin_registration(offer_retry.clone(), "mac".into(), "d1".into(), [7; 16]);
        assert!(manager.commit_registration(reg_a2, Some(20)));
        manager.clear_if_matching_instance(reg_a1, offer_retry.offer_id);
        assert_eq!(manager.active_instance().unwrap().0, reg_a2);
        assert!(matches!(
            manager.begin_fetch_or_wait_for_instance(reg_a1, offer_retry.offer_id),
            FetchClaim::Unavailable(_)
        ));
        assert!(matches!(
            manager.begin_fetch_or_wait_for_instance(reg_a2, offer_retry.offer_id),
            FetchClaim::Leader {
                registration_id, ..
            } if registration_id == reg_a2
        ));
        assert_eq!(
            manager.prior_terminal_status("d1", offer_retry.offer_id),
            Some(LazyOfferAckStatus::Accepted)
        );

        // Local supersede while a new registration is pending prevents that pending
        // registration from committing afterward.
        let reg_late =
            manager.begin_registration(offer_a.clone(), "mac".into(), "d1".into(), [5; 16]);
        let superseded = manager.supersede_local();
        assert!(superseded.contains(&(reg_a2, offer_retry.offer_id)));
        assert!(superseded.contains(&(reg_late, offer_a.offer_id)));
        assert!(!manager.commit_registration(reg_late, Some(13)));
        assert!(manager.active_offer().is_none());
    }

    #[test]
    fn effective_remaining_ttl_never_resets_elapsed_source_time() {
        let now = 1_700_000_200_000_i64;
        // Offer created 200s ago with full 300s ttl_ms -> only 100s remain.
        let stale_ttl_offer = ClipboardOffer {
            offer_id: MessageId([0x51; 16]),
            timestamp_ms: now - 200_000,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: 100_000,
            content_digest: [0x51; 32],
            image_dimensions: None,
            files: vec![],
        };
        assert_eq!(
            effective_remaining_ttl_ms(&stale_ttl_offer, now),
            Some(100_000)
        );

        // Sender already shrank wire ttl_ms to 100s after 200s elapsed -> still 100s (no double-subtract!).
        let shrunk_offer = ClipboardOffer {
            ttl_ms: 100_000,
            ..stale_ttl_offer.clone()
        };
        assert_eq!(
            effective_remaining_ttl_ms(&shrunk_offer, now),
            Some(100_000)
        );

        // Offer created 305s ago -> already expired!
        let expired_offer = ClipboardOffer {
            timestamp_ms: now - 305_000,
            ..stale_ttl_offer
        };
        assert_eq!(effective_remaining_ttl_ms(&expired_offer, now), None);
    }

    #[test]
    fn renderers_produce_valid_macos_and_windows_payloads() {
        let text = MaterializedPayload::Text("Hi 你好".into());
        assert_eq!(
            render_macos_format(&text, "public.utf8-plain-text", 0).unwrap(),
            "Hi 你好".as_bytes()
        );
        let utf16 = render_windows_format(&text, "CF_UNICODETEXT").unwrap();
        assert!(utf16.ends_with(&[0, 0]));

        let packed = pack_rgba_image(1, 1, &[255, 0, 0, 255]).unwrap();
        let img = MaterializedPayload::image(&packed, Some((1, 1))).unwrap();
        let png = render_macos_format(&img, "public.png", 0).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let dib = render_windows_format(&img, "CF_DIBV5").unwrap();
        assert!(dib.len() > 40);
    }

    #[test]
    fn image_cache_is_encrypted_and_remains_pastable_after_source_expiry() {
        let packed = pack_rgba_image(4, 4, &[137; 64]).unwrap();
        let id = MessageId::random();
        let offer = build_offer_for_event(
            true,
            Command::ImagePayload,
            id,
            unix_timestamp_ms(),
            &packed,
        )
        .unwrap()
        .unwrap();
        let payload = MaterializedPayload::image(&packed, Some((4, 4))).unwrap();
        let MaterializedPayload::Image(image) = &payload else {
            unreachable!()
        };
        let cache = image.0.path().to_path_buf();
        assert!(!std::fs::read(&cache)
            .unwrap()
            .windows(packed.len())
            .any(|window| window == packed));

        let manager = LazyClipboardManager::new();
        let registration =
            manager.install_offer(offer, "peer".into(), "device".into(), [0; 16], Some(7));
        let FetchClaim::Leader { notifier, .. } =
            manager.begin_fetch_or_wait_for_instance(registration, id)
        else {
            panic!("image must fetch once");
        };
        assert!(manager.finish_fetch(registration, id, Ok(Arc::new(payload)), notifier));
        manager
            .inner
            .lock()
            .unwrap()
            .active
            .as_mut()
            .unwrap()
            .expires_at = Instant::now();
        let FetchClaim::Cached(payload) =
            manager.begin_fetch_or_wait_for_instance(registration, id)
        else {
            panic!("a materialized image must not depend on the expired source");
        };
        let dib = render_windows_format(&payload, "CF_DIBV5").unwrap();
        assert_eq!(bitmap::decode_dib(&dib).unwrap(), packed);
        drop(payload);
        manager.supersede_local();
        assert!(
            !cache.exists(),
            "the cache must be released when the clipboard changes"
        );
    }

    #[test]
    fn advertised_macos_and_windows_formats_all_render_successfully() {
        let id = MessageId::random();
        let ts = 1_700_000_000_000;

        // 1. Large text (> 64 KiB)
        let big_text = "Hello lazy 你好 ".repeat(6000);
        let text_offer =
            build_offer_for_event(true, Command::TextPayload, id, ts, big_text.as_bytes())
                .unwrap()
                .unwrap();
        let text_payload = MaterializedPayload::Text(big_text);
        for fmt in macos_formats_for_offer(&text_offer) {
            let rendered = render_macos_format(&text_payload, fmt, 0)
                .unwrap_or_else(|e| panic!("macOS text format {fmt} failed: {e}"));
            assert!(!rendered.is_empty());
        }
        for fmt in windows_formats_for_offer(&text_offer) {
            let rendered = render_windows_format(&text_payload, fmt)
                .unwrap_or_else(|e| panic!("Windows text format {fmt} failed: {e}"));
            assert!(!rendered.is_empty());
        }

        // 2. Image
        let rgba = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255,
        ];
        let packed = pack_rgba_image(2, 2, &rgba).unwrap();
        let img_offer = build_offer_for_event(true, Command::ImagePayload, id, ts, &packed)
            .unwrap()
            .unwrap();
        let img_payload = MaterializedPayload::image(&packed, Some((2, 2))).unwrap();
        for fmt in macos_formats_for_offer(&img_offer) {
            let rendered = render_macos_format(&img_payload, fmt, 0)
                .unwrap_or_else(|e| panic!("macOS image format {fmt} failed: {e}"));
            assert!(!rendered.is_empty());
        }
        for fmt in windows_formats_for_offer(&img_offer) {
            let rendered = render_windows_format(&img_payload, fmt)
                .unwrap_or_else(|e| panic!("Windows image format {fmt} failed: {e}"));
            assert!(!rendered.is_empty());
        }

        // 3. Composite with Text + HTML + 1x1 PNG (including Windows CF_DIBV5)
        let png_1x1 = composite::packed_to_png(1, 1, &[255, 0, 0, 255]).unwrap();
        let composite_bundles = vec![
            PortableBundle {
                representations: vec![
                    Representation {
                        mime: Mime::Text,
                        bytes: b"caption".to_vec(),
                    },
                    Representation {
                        mime: Mime::Png,
                        bytes: png_1x1.clone(),
                    },
                ],
                resources: vec![],
                bindings: vec![],
                completeness: Completeness::Complete,
            },
            PortableBundle {
                representations: vec![
                    Representation {
                        mime: Mime::Text,
                        bytes: b"hello".to_vec(),
                    },
                    Representation {
                        mime: Mime::Html,
                        bytes: b"<b>hello</b>".to_vec(),
                    },
                    Representation {
                        mime: Mime::Png,
                        bytes: png_1x1,
                    },
                ],
                resources: vec![],
                bindings: vec![],
                completeness: Completeness::Complete,
            },
        ];
        for bundle in composite_bundles {
            let encoded = bundle.encode().unwrap();
            let comp_offer =
                build_offer_for_event(true, Command::CompositePayload, id, ts, &encoded)
                    .unwrap()
                    .unwrap();
            let comp_payload = MaterializedPayload::composite(bundle);
            for fmt in macos_formats_for_offer(&comp_offer) {
                let rendered = render_macos_format(&comp_payload, fmt, 0)
                    .unwrap_or_else(|e| panic!("macOS composite format {fmt} failed: {e}"));
                assert!(!rendered.is_empty());
            }
            for fmt in windows_formats_for_offer(&comp_offer) {
                let rendered = render_windows_format(&comp_payload, fmt)
                    .unwrap_or_else(|e| panic!("Windows composite format {fmt} failed: {e}"));
                assert!(!rendered.is_empty());
            }
        }
    }

    #[test]
    fn composite_capture_plain_text_respects_64kib_eager_threshold_without_downgrading_rich_content(
    ) {
        use crate::composite::{budgets::BudgetLedger, capture::prepare_broadcast, from_native};
        use crate::protocol::native_clipboard::{
            FormatState, NativeFormat, NativeSnapshot, SnapshotState,
        };

        let make_text_snapshot = |text: &str| NativeSnapshot {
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

        let ledger = Arc::new(BudgetLedger::default());
        let id = MessageId::random();
        let ts = unix_timestamp_ms();

        // 1. 5-byte plain text via real from_native -> prepare_broadcast -> build_offer_for_event:
        //    MUST stay eager (Ok(None)), NOT become lazy!
        let snap_5 = make_text_snapshot("hello");
        let bundle_5 = from_native(&snap_5).unwrap();
        let lease_5 = Arc::new(ledger.reserve_pipeline(64 * 1024).unwrap());
        let captured_5 = prepare_broadcast(snap_5, bundle_5, lease_5).unwrap();
        assert!(
            build_offer_for_event(
                true,
                Command::CompositePayload,
                id,
                ts,
                captured_5.payload()
            )
            .unwrap()
            .is_none(),
            "5-byte plain text composite capture must stay eager"
        );

        // 2. Exactly 64 KiB plain text (container wire bytes > 64 KiB, but UTF-8 text == 64 KiB):
        //    MUST stay eager!
        let exact_64k = "a".repeat(LAZY_TEXT_EAGER_THRESHOLD);
        let snap_64k = make_text_snapshot(&exact_64k);
        let bundle_64k = from_native(&snap_64k).unwrap();
        assert!(bundle_64k.encode().unwrap().len() > LAZY_TEXT_EAGER_THRESHOLD);
        let lease_64k = Arc::new(ledger.reserve_pipeline(256 * 1024).unwrap());
        let captured_64k = prepare_broadcast(snap_64k, bundle_64k, lease_64k).unwrap();
        assert!(
            build_offer_for_event(
                true,
                Command::CompositePayload,
                id,
                ts,
                captured_64k.payload()
            )
            .unwrap()
            .is_none(),
            "exact 64 KiB plain text composite must compare UTF-8 text bytes, not container overhead"
        );

        // 3. 64 KiB + 1 byte plain text: MUST use lazy offer!
        let over_64k = "b".repeat(LAZY_TEXT_EAGER_THRESHOLD + 1);
        let snap_over = make_text_snapshot(&over_64k);
        let bundle_over = from_native(&snap_over).unwrap();
        let lease_over = Arc::new(ledger.reserve_pipeline(256 * 1024).unwrap());
        let captured_over = prepare_broadcast(snap_over, bundle_over, lease_over).unwrap();
        assert!(
            build_offer_for_event(
                true,
                Command::CompositePayload,
                id,
                ts,
                captured_over.payload()
            )
            .unwrap()
            .is_some(),
            "> 64 KiB plain text composite must produce a lazy offer"
        );

        // 4. Short rich text (5-byte text + HTML) MUST NOT be misclassified as plain text!
        let rich_snap = NativeSnapshot {
            before: 2,
            after: 2,
            items: 1,
            state: SnapshotState::Stable,
            formats: vec![
                NativeFormat {
                    item: 0,
                    name: "public.utf8-plain-text".into(),
                    state: FormatState::Captured,
                    bytes: b"hello".to_vec(),
                },
                NativeFormat {
                    item: 0,
                    name: "public.html".into(),
                    state: FormatState::Captured,
                    bytes: b"<b>hello</b>".to_vec(),
                },
            ],
        };
        let rich_bundle = from_native(&rich_snap).unwrap();
        let rich_lease = Arc::new(ledger.reserve_pipeline(64 * 1024).unwrap());
        let rich_captured = prepare_broadcast(rich_snap, rich_bundle, rich_lease).unwrap();
        assert!(
            build_offer_for_event(
                true,
                Command::CompositePayload,
                id,
                ts,
                rich_captured.payload()
            )
            .unwrap()
            .is_some(),
            "short rich composite (with HTML) must still use lazy offer"
        );
    }

    #[test]
    fn large_compressed_png_renders_under_capture_pressure() {
        let _pipeline = crate::composite::budgets::pipeline_budget_test_lock();
        // Build a 2048x2048 solid-color PNG: 16 MiB uncompressed RGBA, but
        // compresses to only a few KiB on the wire.
        let width = 2048u32;
        let height = 2048u32;
        let rgba = vec![0x42u8; (width as usize) * (height as usize) * 4];
        let png_bytes = composite::packed_to_png(width, height, &rgba).unwrap();
        assert!(
            png_bytes.len() < 64 * 1024,
            "test fixture should be a small compressed PNG, got {} bytes",
            png_bytes.len()
        );
        drop(rgba);

        let bundle = PortableBundle {
            representations: vec![Representation {
                mime: Mime::Png,
                bytes: png_bytes.clone(),
            }],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        let encoded = bundle.encode().unwrap();
        let id = MessageId::random();
        let ts = unix_timestamp_ms();

        let ledger = composite::budgets::global();
        let before = ledger.snapshot().pipeline_reserved;
        let pressure_bytes = composite::budgets::PIPELINE_BUDGET_BYTES.saturating_sub(before);
        let _pressure_lease = ledger.reserve_pipeline(pressure_bytes).unwrap();

        let offer = build_offer_for_event(true, Command::CompositePayload, id, ts, &encoded)
            .unwrap()
            .expect("PNG composite must produce a lazy offer");
        assert!(offer.formats.contains(LazyFormatMask::PNG));
        assert!(offer.formats.contains(LazyFormatMask::IMAGE_BITMAP));

        let materialized = MaterializedPayload::composite(bundle);
        let dib = render_windows_format(&materialized, "CF_DIBV5")
            .expect("advertised CF_DIBV5 must render cleanly on paste");
        assert!(dib.len() > 124);
        assert_eq!(
            render_windows_format(&materialized, "PNG").unwrap(),
            png_bytes
        );
    }

    #[test]
    fn incomplete_or_unpublishable_composites_stay_on_the_eager_path() {
        use crate::composite::{Resource, ResourceBinding, RESOURCE_REFERENCE_PREFIX};

        let png = composite::packed_to_png(1, 1, &[7, 8, 9, 255]).unwrap();
        let mut bundle = PortableBundle {
            representations: vec![Representation {
                mime: Mime::Text,
                bytes: b"keep this in history".to_vec(),
            }],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::MissingFormats,
        };
        let assert_eager = |bundle: &PortableBundle| {
            let encoded = bundle.encode().expect("payload remains wire-legal");
            assert!(build_offer_for_event(
                true,
                Command::CompositePayload,
                MessageId::random(),
                unix_timestamp_ms(),
                &encoded,
            )
            .unwrap()
            .is_none());
        };
        assert_eager(&bundle);

        bundle.completeness = Completeness::Complete;
        for html in [
            "<img src='https://example.com/missing.png'>",
            "<img src='data:image/png;base64,AAAA'>",
            "<p style='background:url(missing.png)'>text</p>",
        ] {
            bundle.representations.push(Representation {
                mime: Mime::Html,
                bytes: html.as_bytes().to_vec(),
            });
            assert_eager(&bundle);
            bundle.representations.pop();
        }
        bundle.representations.push(Representation {
            mime: Mime::Png,
            bytes: png[..33].to_vec(),
        });
        assert_eager(&bundle);

        bundle.representations.pop();
        let reference = format!(
            "{}1",
            std::str::from_utf8(RESOURCE_REFERENCE_PREFIX).unwrap()
        );
        let start = b"<img src=\"";
        let mut html = start.to_vec();
        html.extend_from_slice(reference.as_bytes());
        html.extend_from_slice(b"\">");
        html.resize(Mime::Html.limit(), b' ');
        bundle.representations.push(Representation {
            mime: Mime::Html,
            bytes: html,
        });
        bundle.resources.push(Resource { id: 1, png });
        bundle.bindings.push(ResourceBinding {
            representation: 1,
            resource: 1,
            offset: start.len() as u32,
            length: reference.len() as u32,
        });
        assert_eager(&bundle);
    }

    #[test]
    fn multiple_formats_share_one_native_snapshot_per_platform() {
        let MaterializedPayload::Composite(composite) =
            MaterializedPayload::composite(PortableBundle {
                representations: vec![
                    Representation {
                        mime: Mime::Text,
                        bytes: b"text".to_vec(),
                    },
                    Representation {
                        mime: Mime::Html,
                        bytes: b"<b>text</b>".to_vec(),
                    },
                ],
                resources: vec![],
                bindings: vec![],
                completeness: Completeness::Complete,
            })
        else {
            unreachable!();
        };
        assert_eq!(
            composite
                .render_format(
                    &composite.macos_snapshot,
                    composite::to_macos_snapshot,
                    "public.utf8-plain-text",
                )
                .unwrap(),
            b"text"
        );
        assert_eq!(
            composite
                .render_format(
                    &composite.macos_snapshot,
                    |_| panic!("the second format must not rebuild the snapshot"),
                    "public.html",
                )
                .unwrap(),
            b"<b>text</b>"
        );
        assert!(composite.windows_snapshot.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn lazy_eager_bidirectional_state_transition_table() {
        use crate::peer::effect_journal::DurableReceiptStatus;

        let make_offer = |byte: u8| ClipboardOffer {
            offer_id: MessageId([byte; 16]),
            timestamp_ms: unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: 80 * 1024,
            content_digest: [byte; 32],
            image_dimensions: None,
            files: vec![],
        };

        let mgr = LazyClipboardManager::new();
        let dev = "dev-table";

        // Row 1: Never seen -> Offer: Proceed, Eager: NormalEager
        let id1 = MessageId([0x01; 16]);
        assert!(matches!(
            mgr.evaluate_offer_arrival(dev, id1, false, DurableReceiptStatus::None),
            LazyOfferArrivalDisposition::Proceed
        ));
        assert!(matches!(
            mgr.acquire_eager_upgrade(dev, id1, Some(1)),
            BeginEagerUpgradeOutcome::NormalEager
        ));

        // Row 2: Eager committed -> Offer: AlreadySettled(Accepted), Eager: AlreadySettled(false)
        let id2 = MessageId([0x02; 16]);
        mgr.record_eager_settled(dev, id2, false);
        assert_eq!(
            mgr.prior_terminal_status(dev, id2),
            Some(LazyOfferAckStatus::Accepted)
        );
        assert!(matches!(
            mgr.evaluate_offer_arrival(dev, id2, false, DurableReceiptStatus::None),
            LazyOfferArrivalDisposition::AlreadySettled(LazyOfferAckStatus::Accepted)
        ));
        assert!(matches!(
            mgr.acquire_eager_upgrade(dev, id2, Some(1)),
            BeginEagerUpgradeOutcome::AlreadySettled {
                was_superseded: false
            }
        ));

        // Row 3: Eager superseded -> Offer: AlreadySettled(Superseded), Eager: AlreadySettled(true)
        let id3 = MessageId([0x03; 16]);
        mgr.record_eager_settled(dev, id3, true);
        assert!(matches!(
            mgr.evaluate_offer_arrival(dev, id3, false, DurableReceiptStatus::None),
            LazyOfferArrivalDisposition::AlreadySettled(LazyOfferAckStatus::Superseded)
        ));
        assert!(matches!(
            mgr.acquire_eager_upgrade(dev, id3, Some(1)),
            BeginEagerUpgradeOutcome::AlreadySettled {
                was_superseded: true
            }
        ));

        // Row 4: Durable receipt Settled / InFlightOrUnresolved with fresh manager (restart)
        let fresh = LazyClipboardManager::new();
        let id4 = MessageId([0x04; 16]);
        assert!(matches!(
            fresh.evaluate_offer_arrival(
                dev,
                id4,
                false,
                DurableReceiptStatus::Settled {
                    was_superseded: false
                }
            ),
            LazyOfferArrivalDisposition::AlreadySettled(LazyOfferAckStatus::Accepted)
        ));
        assert!(matches!(
            fresh.evaluate_offer_arrival(
                dev,
                id4,
                false,
                DurableReceiptStatus::Settled {
                    was_superseded: true
                }
            ),
            LazyOfferArrivalDisposition::AlreadySettled(LazyOfferAckStatus::Superseded)
        ));
        assert!(matches!(
            fresh.evaluate_offer_arrival(
                dev,
                id4,
                false,
                DurableReceiptStatus::InFlightOrUnresolved
            ),
            LazyOfferArrivalDisposition::DurableInFlightOrUnresolved
        ));

        // Row 5: Lazy Superseded at registration -> both directions report Superseded
        let id5 = MessageId([0x05; 16]);
        mgr.record_superseded(dev, id5);
        assert!(matches!(
            mgr.evaluate_offer_arrival(dev, id5, false, DurableReceiptStatus::None),
            LazyOfferArrivalDisposition::AlreadySettled(LazyOfferAckStatus::Superseded)
        ));
        assert!(matches!(
            mgr.eager_retry_disposition(dev, id5, Some(1)),
            LazyEagerRetryDisposition::AlreadySettledDuplicate {
                was_superseded: true
            }
        ));

        // Rows 6, 7, 8: Active unpasted promise revision checks
        let offer6 = make_offer(0x06);
        let reg6 = mgr.install_offer(offer6.clone(), "peer".into(), dev.into(), [6; 16], Some(42));
        // Row 7: OS revision moved to 43 while Finished IPC not yet processed -> superseded!
        assert!(matches!(
            mgr.eager_retry_disposition(dev, offer6.offer_id, Some(43)),
            LazyEagerRetryDisposition::AlreadySettledDuplicate {
                was_superseded: true
            }
        ));
        // Row 8a: Unknown current OS revision (`None`) -> cannot prove ownership -> superseded!
        assert!(matches!(
            mgr.eager_retry_disposition(dev, offer6.offer_id, None),
            LazyEagerRetryDisposition::AlreadySettledDuplicate {
                was_superseded: true
            }
        ));
        // Row 6: Exact matching OS revision 42 -> eligible for upgrade!
        assert!(matches!(
            mgr.eager_retry_disposition(dev, offer6.offer_id, Some(42)),
            LazyEagerRetryDisposition::UpgradeActiveUnpastedPromise {
                registration_id,
                registered_revision: 42,
                ..
            } if registration_id == reg6
        ));

        // Row 8b: Active promise with unknown `registered_revision: None` -> cannot prove ownership!
        let offer8 = make_offer(0x08);
        let _reg8 = mgr.install_offer(offer8.clone(), "peer".into(), dev.into(), [8; 16], None);
        assert!(matches!(
            mgr.eager_retry_disposition(dev, offer8.offer_id, Some(42)),
            LazyEagerRetryDisposition::AlreadySettledDuplicate {
                was_superseded: true
            }
        ));

        // Row 10: InFlight(EagerUpgrade) -> NOT premature AlreadySettled! Abort restores upgrade; Commit settles!
        let offer10 = make_offer(0x0a);
        let reg10 = mgr.install_offer(
            offer10.clone(),
            "peer".into(),
            dev.into(),
            [0x0a; 16],
            Some(50),
        );
        let acquired = mgr.acquire_eager_upgrade(dev, offer10.offer_id, Some(50));
        assert!(matches!(
            acquired,
            BeginEagerUpgradeOutcome::Acquired {
                registration_id,
                registered_revision: 50,
                ..
            } if registration_id == reg10
        ));
        let second = mgr.acquire_eager_upgrade(dev, offer10.offer_id, Some(50));
        let watcher = match second {
            BeginEagerUpgradeOutcome::InFlight {
                kind: InFlightKind::EagerUpgrade,
                watcher,
            } => watcher,
            other => panic!("expected InFlight(EagerUpgrade), got {other:?}"),
        };
        assert!(matches!(
            mgr.evaluate_offer_arrival(dev, offer10.offer_id, false, DurableReceiptStatus::None),
            LazyOfferArrivalDisposition::InFlight {
                kind: InFlightKind::EagerUpgrade,
                ..
            }
        ));
        // Abort with no effect -> wakes waiter & restores UpgradeActiveUnpastedPromise!
        mgr.abort_eager_upgrade(dev, reg10, offer10.offer_id);
        assert_eq!(
            wait_for_inflight(watcher, Duration::from_millis(200)).await,
            Some(InFlightResolution::Aborted)
        );
        assert!(matches!(
            mgr.acquire_eager_upgrade(dev, offer10.offer_id, Some(50)),
            BeginEagerUpgradeOutcome::Acquired {
                registered_revision: 50,
                ..
            }
        ));
        // Commit -> settles as AlreadySettled(false)
        mgr.complete_eager_upgrade(dev, reg10, offer10.offer_id, false);
        assert!(matches!(
            mgr.acquire_eager_upgrade(dev, offer10.offer_id, Some(50)),
            BeginEagerUpgradeOutcome::AlreadySettled {
                was_superseded: false
            }
        ));

        // Row 11 & 12: Native paste already succeeded (PasteHistoryPersist InFlight vs Committed)
        let offer11 = make_offer(0x0b);
        let reg11 = mgr.install_offer(
            offer11.clone(),
            "peer".into(),
            dev.into(),
            [0x0b; 16],
            Some(60),
        );
        match mgr.begin_fetch_or_wait_for_instance(reg11, offer11.offer_id) {
            FetchClaim::Leader { notifier, .. } => {
                assert!(mgr.finish_fetch(
                    reg11,
                    offer11.offer_id,
                    Ok(Arc::new(MaterializedPayload::Text("pasted".into()))),
                    notifier,
                ));
            }
            _ => panic!("expected leader fetch"),
        }
        let claim = mgr
            .claim_history_persistence(reg11, offer11.offer_id)
            .expect("claim paste history");
        // While async DB persist is in flight:
        // - Both Offer and Eager retries see InFlight(PasteHistoryPersist) and wait
        //   boundedly for durable settlement (never prematurely ACK Accepted).
        assert!(matches!(
            mgr.evaluate_offer_arrival(dev, offer11.offer_id, false, DurableReceiptStatus::None),
            LazyOfferArrivalDisposition::InFlight {
                kind: InFlightKind::PasteHistoryPersist,
                ..
            }
        ));
        let paste_watcher = match mgr.acquire_eager_upgrade(dev, offer11.offer_id, Some(60)) {
            BeginEagerUpgradeOutcome::InFlight {
                kind: InFlightKind::PasteHistoryPersist,
                watcher,
            } => watcher,
            other => panic!("expected InFlight(PasteHistoryPersist), got {other:?}"),
        };
        // Even if DB transiently fails and releases the history claim, `native_pasted == true`
        // prevents an eager retry from re-writing the OS clipboard!
        mgr.release_history_persistence(reg11, offer11.offer_id, &claim.source_device_id);
        assert_eq!(
            wait_for_inflight(paste_watcher, Duration::from_millis(200)).await,
            Some(InFlightResolution::Aborted)
        );
        assert!(matches!(
            mgr.acquire_eager_upgrade(dev, offer11.offer_id, Some(60)),
            BeginEagerUpgradeOutcome::AlreadySettled {
                was_superseded: false
            }
        ));
        // Subsequent timely paste retry can still reclaim & commit history!
        let claim2 = mgr
            .claim_history_persistence(reg11, offer11.offer_id)
            .expect("reclaim after DB failure");
        mgr.complete_history_persistence(reg11, offer11.offer_id, &claim2.source_device_id);
        assert!(matches!(
            mgr.acquire_eager_upgrade(dev, offer11.offer_id, Some(60)),
            BeginEagerUpgradeOutcome::AlreadySettled {
                was_superseded: false
            }
        ));
    }
}
