//! Peer Delivery: reliable frame delivery shared by both platforms.
//!
//! This module owns the delivery path end to end: frame construction and
//! validation (event envelopes, confirmable file/batch frames), the typed
//! acknowledgement machinery ([`DeliveryError`]), the actual delivery
//! execution over an authenticated connection (retries with exponential
//! backoff, timeouts, permanent-rejection classification), and the
//! connection race policy ([`race_connections`]). The platform connection
//! pool owns the channels, sockets, and the per-peer lifecycle loop;
//! everything else lives here so both platforms share one implementation
//! and one test suite.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::time::{Duration, Instant};

use crate::peer::types::DeliveryReceipt;
use crate::protocol::{
    Command, EventEnvelope, Frame, MessageId, TransferId, EVENT_ENVELOPE_HEADER_SIZE,
};
use crate::secure::{CapabilitySet, SecureConnection};

/// Keep interactive clipboard traffic responsive without allowing a
/// continuously readable priority queue to starve file-transfer traffic.
const PRIORITY_BURST_LIMIT: usize = 8;

/// Timing for one reliable delivery attempt. Defaults match the shared
/// platform constants (750 ms event ACK window, 10 s file ACK window).
/// Fields are private: construct via
/// [`DeliveryConfig::try_new`] so neither acknowledgement timeout can be zero.
#[derive(Debug, Clone, Copy)]
pub struct DeliveryConfig {
    event_ack_timeout: Duration,
    file_ack_timeout: Duration,
}

impl DeliveryConfig {
    /// The shared delivery timing used by both platforms.
    pub const DEFAULT: Self = Self {
        event_ack_timeout: Duration::from_millis(750),
        file_ack_timeout: Duration::from_secs(10),
    };

    /// Build a config with validated acknowledgement timeouts. A timeout ends
    /// the connection; the worker retries queued frames on a fresh session.
    pub fn try_new(
        event_ack_timeout: Duration,
        file_ack_timeout: Duration,
    ) -> Result<Self, String> {
        if event_ack_timeout.is_zero() || file_ack_timeout.is_zero() {
            return Err("acknowledgement timeouts must be positive".into());
        }
        Ok(Self {
            event_ack_timeout,
            file_ack_timeout,
        })
    }
}

impl Default for DeliveryConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A connection that can exchange protocol frames. Implemented by the
/// real [`SecureConnection`] and by in-memory pairs in tests, so the whole
/// delivery path (and the connection worker) is testable without sockets.
pub trait DeliveryConnection: Send {
    fn write_frame(
        &mut self,
        frame: &Frame,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
    fn read_frame(&mut self) -> impl std::future::Future<Output = Result<Frame, String>> + Send;

    /// A completed secure connection exposes a transcript-derived correlation
    /// ID. In-memory test connections and other adapters may omit it.
    fn session_id(&self) -> Option<&str> {
        None
    }

    /// Extensions negotiated for this connection. Test adapters and legacy
    /// transports fail closed unless they explicitly override this method.
    fn negotiated_capabilities(&self) -> CapabilitySet {
        CapabilitySet::disabled()
    }

    fn authenticated_peer_digest(&self) -> Option<[u8; 32]> {
        None
    }
}

impl DeliveryConnection for SecureConnection {
    async fn write_frame(&mut self, frame: &Frame) -> Result<(), String> {
        SecureConnection::write_frame(self, frame)
            .await
            .map_err(|error| error.to_string())
    }

    async fn read_frame(&mut self) -> Result<Frame, String> {
        SecureConnection::read_frame(self)
            .await
            .map_err(|error| error.to_string())
    }

    fn session_id(&self) -> Option<&str> {
        Some(SecureConnection::session_id(self))
    }

    fn negotiated_capabilities(&self) -> CapabilitySet {
        SecureConnection::negotiated_capabilities(self)
    }

    fn authenticated_peer_digest(&self) -> Option<[u8; 32]> {
        Some(*blake3::hash(self.remote_public_key()).as_bytes())
    }
}

/// What a queued frame expects from the peer before it counts as delivered.
#[derive(Debug, Clone, Copy)]
pub enum AckExpectation {
    None,
    Event(MessageId),
    LazyOffer(MessageId),
    File(TransferId),
    Batch(TransferId),
}

/// In-memory file/control frames and encrypted references for clipboard events.
#[derive(Clone)]
enum Payload {
    Owned(Vec<u8>),
    Disk(outbox::DiskPayload),
}

/// An admitted plaintext view. Dropping it releases the active outgoing budget.
pub struct PayloadRead<'a> {
    bytes: std::borrow::Cow<'a, [u8]>,
    memory: Option<crate::composite::budgets::PipelineLease>,
}
impl std::ops::Deref for PayloadRead<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}
impl PayloadRead<'_> {
    fn into_parts(self) -> (Vec<u8>, Option<crate::composite::budgets::PipelineLease>) {
        (self.bytes.into_owned(), self.memory)
    }
}
impl Payload {
    fn read(&self) -> Result<PayloadRead<'_>, String> {
        match self {
            Self::Owned(bytes) => Ok(PayloadRead {
                bytes: std::borrow::Cow::Borrowed(bytes),
                memory: None,
            }),
            Self::Disk(payload) => {
                let loaded = payload.read()?;
                Ok(PayloadRead {
                    bytes: std::borrow::Cow::Owned(loaded.bytes),
                    memory: Some(loaded.memory),
                })
            }
        }
    }
    async fn read_async(&self) -> Result<PayloadRead<'_>, String> {
        match self {
            Self::Owned(_) => self.read(),
            Self::Disk(payload) => {
                let loaded = payload.read_async().await?;
                Ok(PayloadRead {
                    bytes: std::borrow::Cow::Owned(loaded.bytes),
                    memory: Some(loaded.memory),
                })
            }
        }
    }
}

/// A frame queued for one peer, with its expected acknowledgement and an
/// optional completion callback for the caller that enqueued it. Fields are
/// private: frames can only be built through the constructors, which keep
/// command, payload, and acknowledgement internally consistent.
type CompositeFallbackBody = (Command, outbox::DiskPayload);
type CompositeFallback = Arc<std::sync::Mutex<Option<Result<CompositeFallbackBody, String>>>>;

/// Retry compression is computed once, then retained as encrypted chunk files.
/// No plaintext chunk cache survives a delivery attempt or a disconnect.
struct CachedChunks {
    chunks: Vec<outbox::DiskPayload>,
}
impl CachedChunks {
    fn owner_bytes() -> usize {
        std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>()
    }
    fn memory_bound(content_bytes: usize) -> u64 {
        let count = content_bytes.div_ceil(crate::composite::CHUNK_DATA_LIMIT);
        (content_bytes
            + count * (crate::composite::CHUNK_HEADER_SIZE + std::mem::size_of::<Vec<u8>>())
            + Self::owner_bytes()) as u64
    }
    fn allocated_bytes(chunks: &[Vec<u8>], outer_capacity: usize) -> u64 {
        (chunks.iter().map(Vec::capacity).sum::<usize>()
            + outer_capacity * std::mem::size_of::<Vec<u8>>()
            + Self::owner_bytes()) as u64
    }
}
type CompositeChunks = Arc<std::sync::Mutex<Option<Result<Arc<CachedChunks>, String>>>>;

fn is_event(command: Command) -> bool {
    matches!(
        command,
        Command::TextPayload
            | Command::ImagePayload
            | Command::CompositePayload
            | Command::ArchiveUpdatePayload
    )
}

enum CompositeSelection {
    Portable,
    Legacy {
        command: Command,
        message_id: MessageId,
        timestamp_ms: i64,
        content: outbox::DiskPayload,
    },
}

/// Bound lazy offer paired with its sender-side [`LazyOfferStore`], so the
/// delivery executor only transmits a `ClipboardOffer` when the backing entry
/// is still live in the store with sufficient remaining TTL; otherwise it
/// seamlessly falls back to eager delivery of the encrypted outbox payload.
#[derive(Clone)]
pub(crate) struct LazyOfferBinding {
    pub(crate) offer: Arc<crate::protocol::lazy::ClipboardOffer>,
    pub(crate) store: crate::sync::lazy::LazyOfferStore,
}

pub struct QueuedFrame {
    command: Command,
    payload: Payload,
    acknowledgement: AckExpectation,
    completion: Option<oneshot::Sender<Result<DeliveryReceipt, DeliveryError>>>,
    enqueued_at: Instant,
    file_window: Option<Vec<Vec<u8>>>,
    composite_fallback: CompositeFallback,
    composite_chunks: CompositeChunks,
    archive_authorization: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    lazy_offer: Option<LazyOfferBinding>,
}

impl QueuedFrame {
    pub fn with_archive_authorization(
        mut self,
        authorized: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<Self, String> {
        if self.command != Command::ArchiveUpdatePayload {
            return Err("Only archive updates accept this authorization guard".into());
        }
        self.archive_authorization = Some(authorized);
        Ok(self)
    }

    pub fn sequence_span(&self) -> u32 {
        if matches!(
            self.command,
            Command::ImagePayload | Command::CompositePayload | Command::ArchiveUpdatePayload
        ) {
            64
        } else {
            self.file_window
                .as_ref()
                .map_or(1, |chunks| chunks.len() as u32)
        }
    }

    pub fn command(&self) -> Command {
        self.command
    }

    /// Synchronous diagnostics/test view; delivery uses the blocking-I/O worker.
    pub fn payload(&self) -> Result<PayloadRead<'_>, String> {
        self.payload.read()
    }

    pub fn acknowledgement(&self) -> AckExpectation {
        self.acknowledgement
    }
}

impl QueuedFrame {
    /// Build a frame for a command that is either acknowledged implicitly
    /// (control frames) or wrapped in an event envelope with a message ID
    /// (text and image payloads). Payloads are validated against the command
    /// limit at enqueue time so oversized frames never reach the wire.
    pub fn new(command: Command, content: Vec<u8>) -> Result<Self, String> {
        if is_event(command) {
            return SharedEvent::encode(command, content).map(|event| event.queued());
        }
        if content.len() > command.payload_limit() {
            return Err(format!(
                "{command:?} payload exceeds the {} byte limit",
                command.payload_limit()
            ));
        }
        Ok(Self {
            command,
            payload: Payload::Owned(content),
            acknowledgement: AckExpectation::None,
            completion: None,
            enqueued_at: Instant::now(),
            file_window: None,
            composite_fallback: Arc::new(std::sync::Mutex::new(None)),
            composite_chunks: Arc::new(std::sync::Mutex::new(None)),
            archive_authorization: None,
            lazy_offer: None,
        })
    }

    pub async fn new_async(command: Command, content: Vec<u8>) -> Result<Self, String> {
        if !is_event(command) {
            return Self::new(command, content);
        }
        tokio::task::spawn_blocking(move || Self::new(command, content))
            .await
            .map_err(|_| "Outbox enqueue worker failed")?
    }

    /// Preserve the original event identity and timestamp when queuing a retry.
    pub fn new_with_envelope(command: Command, envelope: EventEnvelope) -> Result<Self, String> {
        SharedEvent::from_content(
            command,
            envelope.message_id,
            envelope.timestamp_ms,
            &envelope.content,
        )
        .map(|event| event.queued())
    }

    /// Build a file-control frame whose delivery is confirmed with a file
    /// offset receipt from the peer.
    pub fn confirmed_file(
        command: Command,
        payload: Vec<u8>,
        transfer_id: TransferId,
        completion: oneshot::Sender<Result<DeliveryReceipt, DeliveryError>>,
    ) -> Result<Self, String> {
        if !matches!(
            command,
            Command::FileMeta | Command::FileChunk | Command::FileComplete
        ) {
            return Err(format!("{:?} is not a confirmable file command", command));
        }
        if payload.len() > command.payload_limit() {
            return Err(format!(
                "{:?} payload exceeds the {} byte limit",
                command,
                command.payload_limit()
            ));
        }
        Ok(Self {
            command,
            payload: Payload::Owned(payload),
            acknowledgement: AckExpectation::File(transfer_id),
            completion: Some(completion),
            enqueued_at: Instant::now(),
            file_window: None,
            composite_fallback: Arc::new(std::sync::Mutex::new(None)),
            composite_chunks: Arc::new(std::sync::Mutex::new(None)),
            archive_authorization: None,
            lazy_offer: None,
        })
    }

    /// A bounded four MiB file window. The worker sends these chunks on one
    /// authenticated connection and consumes one cumulative ACK per chunk.
    pub fn confirmed_file_window(
        chunks: Vec<Vec<u8>>,
        transfer_id: TransferId,
        completion: oneshot::Sender<Result<DeliveryReceipt, DeliveryError>>,
    ) -> Result<Self, String> {
        if chunks.is_empty() || chunks.len() > 4 {
            return Err("file window must contain one to four chunks".into());
        }
        let mut expected_offset = None;
        for payload in &chunks {
            if payload.len() > Command::FileChunk.payload_limit() {
                return Err("file window chunk exceeds payload limit".into());
            }
            let chunk = crate::protocol::FileChunkPayload::decode(payload)
                .map_err(|error| error.to_string())?;
            if chunk.transfer_id != transfer_id {
                return Err("file window contains another transfer".into());
            }
            if expected_offset.is_some_and(|offset| chunk.offset != offset) {
                return Err("file window chunks must be contiguous".into());
            }
            expected_offset = chunk.offset.checked_add(chunk.data.len() as u64);
            if expected_offset.is_none() {
                return Err("file window offset overflow".into());
            }
        }
        Ok(Self {
            command: Command::FileChunk,
            payload: Payload::Owned(Vec::new()),
            acknowledgement: AckExpectation::File(transfer_id),
            completion: Some(completion),
            enqueued_at: Instant::now(),
            file_window: Some(chunks),
            composite_fallback: Arc::new(std::sync::Mutex::new(None)),
            composite_chunks: Arc::new(std::sync::Mutex::new(None)),
            archive_authorization: None,
            lazy_offer: None,
        })
    }

    /// Build a file-batch frame whose delivery is confirmed with a batch
    /// receipt from the peer.
    pub fn confirmed_batch(
        command: Command,
        payload: Vec<u8>,
        batch_id: TransferId,
        completion: oneshot::Sender<Result<DeliveryReceipt, DeliveryError>>,
    ) -> Result<Self, String> {
        if !matches!(
            command,
            Command::FileBatchStart | Command::FileBatchComplete
        ) {
            return Err(format!("{:?} is not a confirmable batch command", command));
        }
        if payload.len() > command.payload_limit() {
            return Err(format!("{:?} payload exceeds the limit", command));
        }
        Ok(Self {
            command,
            payload: Payload::Owned(payload),
            acknowledgement: AckExpectation::Batch(batch_id),
            completion: Some(completion),
            enqueued_at: Instant::now(),
            file_window: None,
            composite_fallback: Arc::new(std::sync::Mutex::new(None)),
            composite_chunks: Arc::new(std::sync::Mutex::new(None)),
            archive_authorization: None,
            lazy_offer: None,
        })
    }

    /// Build a standalone lazy clipboard offer frame (used for file batches).
    /// Returns [`DeliveryError::LazyUnsupported`] when the peer did not
    /// negotiate `lazy_clipboard` or explicitly declined lazy offers so the
    /// caller can seamlessly fall back to eager delivery.
    pub fn confirmed_lazy_offer(
        offer: crate::protocol::lazy::ClipboardOffer,
        store: crate::sync::lazy::LazyOfferStore,
        completion: oneshot::Sender<Result<DeliveryReceipt, DeliveryError>>,
    ) -> Result<Self, String> {
        let offer_id = offer.offer_id;
        let payload = offer.encode().map_err(|e| e.to_string())?;
        Ok(Self {
            command: Command::ClipboardOffer,
            payload: Payload::Owned(payload),
            acknowledgement: AckExpectation::LazyOffer(offer_id),
            completion: Some(completion),
            enqueued_at: Instant::now(),
            file_window: None,
            composite_fallback: Arc::new(std::sync::Mutex::new(None)),
            composite_chunks: Arc::new(std::sync::Mutex::new(None)),
            archive_authorization: None,
            lazy_offer: Some(LazyOfferBinding {
                offer: Arc::new(offer),
                store,
            }),
        })
    }
}

/// An immutable encrypted event shared by every peer queue. Body bytes are
/// loaded only for active delivery; fan-out and reconnect retain file handles.
#[derive(Clone)]
pub struct SharedEvent {
    composite_fallback: CompositeFallback,
    composite_chunks: CompositeChunks,
    command: Command,
    payload: outbox::DiskPayload,
    message_id: MessageId,
    timestamp_ms: i64,
    content_digest: [u8; 32],
    created_at: Instant,
    lazy_offer: Option<LazyOfferBinding>,
}

impl SharedEvent {
    pub fn envelope_identity(&self) -> (MessageId, i64) {
        (self.message_id, self.timestamp_ms)
    }

    pub fn matches_content(&self, command: Command, content: &[u8]) -> bool {
        self.command == command
            && self.payload.len() == EVENT_ENVELOPE_HEADER_SIZE + content.len()
            && self.content_digest == *blake3::hash(content).as_bytes()
    }

    fn from_content(
        command: Command,
        message_id: MessageId,
        timestamp_ms: i64,
        content: &[u8],
    ) -> Result<Self, String> {
        if !is_event(command) {
            return Err(format!("{command:?} is not an envelope-wrapped command"));
        }
        if EVENT_ENVELOPE_HEADER_SIZE + content.len() > command.payload_limit() {
            return Err(format!(
                "{command:?} reliable payload exceeds the {} byte limit",
                command.payload_limit()
            ));
        }
        let header = EventEnvelope::encode_content(message_id, timestamp_ms, &[]);
        let payload = outbox::DiskPayload::store(&[&header, content])?;
        Ok(Self {
            composite_fallback: Arc::new(std::sync::Mutex::new(None)),
            composite_chunks: Arc::new(std::sync::Mutex::new(None)),
            command,
            payload,
            message_id,
            timestamp_ms,
            content_digest: *blake3::hash(content).as_bytes(),
            created_at: Instant::now(),
            lazy_offer: None,
        })
    }

    pub fn encode(command: Command, content: Vec<u8>) -> Result<Self, String> {
        Self::from_content(
            command,
            MessageId::random(),
            crate::protocol::unix_timestamp_ms(),
            &content,
        )
    }

    pub fn encode_shared(command: Command, content: Arc<[u8]>) -> Result<Self, String> {
        Self::from_content(
            command,
            MessageId::random(),
            crate::protocol::unix_timestamp_ms(),
            &content,
        )
    }

    pub async fn encode_shared_async(command: Command, content: Arc<[u8]>) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || Self::encode_shared(command, content))
            .await
            .map_err(|_| "Outbox enqueue worker failed")?
    }

    /// Encode an event and, when `lazy_enabled` is true, a backing
    /// `offer_store` is present, and the payload qualifies, attach a
    /// store-bound [`ClipboardOffer`] backed by the encrypted outbox handle.
    ///
    /// If offer generation fails or the 64-entry store is saturated with
    /// pinned in-flight/committed offers, this degrades cleanly to eager
    /// delivery (`lazy_offer = None`) rather than dropping the clipboard copy.
    pub async fn encode_shared_with_lazy_async(
        command: Command,
        content: Arc<[u8]>,
        lazy_enabled: bool,
        offer_store: Option<crate::sync::lazy::LazyOfferStore>,
    ) -> Result<Self, String> {
        tokio::task::spawn_blocking(move || {
            let mut event = Self::encode_shared(command, content.clone())?;
            if lazy_enabled {
                if let Some(store) = offer_store {
                    match crate::sync::lazy::build_offer_for_event(
                        true,
                        command,
                        event.message_id,
                        event.timestamp_ms,
                        &content,
                    ) {
                        Ok(Some(offer)) => {
                            if store.register_disk_offer(
                                offer.clone(),
                                command,
                                event.payload.clone(),
                            ) {
                                event.lazy_offer = Some(LazyOfferBinding {
                                    offer: Arc::new(offer),
                                    store,
                                });
                            } else {
                                tracing::debug!(
                                    offer_id = %offer.offer_id.as_hex(),
                                    "Lazy offer store saturated by pinned offers; routing event eagerly"
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            tracing::warn!(
                                message_id = %event.message_id.as_hex(),
                                "Lazy offer generation failed ({error}); falling back to eager delivery"
                            );
                        }
                    }
                }
            }
            Ok(event)
        })
        .await
        .map_err(|_| "Outbox enqueue worker failed")?
    }

    pub fn with_lazy_offer(
        mut self,
        offer: crate::protocol::lazy::ClipboardOffer,
        store: Option<&crate::sync::lazy::LazyOfferStore>,
    ) -> Self {
        if let Some(store) = store {
            if store.register_disk_offer(offer.clone(), self.command, self.payload.clone()) {
                self.lazy_offer = Some(LazyOfferBinding {
                    offer: Arc::new(offer),
                    store: store.clone(),
                });
            }
        }
        self
    }

    pub fn lazy_offer(&self) -> Option<&crate::protocol::lazy::ClipboardOffer> {
        self.lazy_offer
            .as_ref()
            .map(|binding| binding.offer.as_ref())
    }

    pub fn command(&self) -> Command {
        self.command
    }

    pub fn queued(&self) -> QueuedFrame {
        QueuedFrame {
            command: self.command,
            payload: Payload::Disk(self.payload.clone()),
            acknowledgement: AckExpectation::Event(self.message_id),
            completion: None,
            enqueued_at: self.created_at,
            file_window: None,
            composite_fallback: self.composite_fallback.clone(),
            composite_chunks: self.composite_chunks.clone(),
            archive_authorization: None,
            lazy_offer: self.lazy_offer.clone(),
        }
    }
}

/// A queued frame paired with its send sequence number.
pub struct PendingFrame {
    queued: QueuedFrame,
    sequence: u32,
    undelivered_peer: Option<String>,
    selected_composite: std::sync::OnceLock<CompositeSelection>,
    composite_offer_may_have_effect: AtomicBool,
}

impl PendingFrame {
    pub fn new(queued: QueuedFrame, sequence: u32) -> Self {
        Self {
            queued,
            sequence,
            undelivered_peer: None,
            selected_composite: std::sync::OnceLock::new(),
            composite_offer_may_have_effect: AtomicBool::new(false),
        }
    }

    fn new_for_peer(queued: QueuedFrame, sequence: u32, hostname: &str) -> Self {
        let mut pending = Self::new(queued, sequence);
        pending.undelivered_peer = Some(hostname.to_string());
        pending
    }

    pub fn sequence(&self) -> u32 {
        self.sequence
    }

    fn is_expired(&self, ttl: Duration) -> bool {
        self.queued.enqueued_at.elapsed() >= ttl
    }

    /// Report the delivery result to the enqueuer, if one is waiting.
    pub fn complete(mut self, result: Result<DeliveryReceipt, DeliveryError>) {
        self.undelivered_peer = None;
        if let Some(completion) = self.queued.completion.take() {
            let _ = completion.send(result);
        }
    }
}

/// Whether a queued frame carries clipboard content. Only these map to the
/// user-facing "clipboard delivery was stopped" warning; file transfers report
/// through their own progress/failure surface.
/// Whether a peer's error text describes temporary pressure rather than a rejection
/// of the content.
///
/// R4-03: a full assembly budget, a per-peer assembly already in flight, or an
/// exhausted raw/decode/pipeline budget are all *temporary*. Classifying them as a
/// permanent `Rejected` silently dropped the clipboard content for good; they are
/// transport failures that the existing retry path already handles.
pub fn peer_error_is_temporary(message: &str) -> bool {
    message.contains(crate::protocol::TEMPORARY_PRESSURE_MARKER)
}

fn carries_clipboard_content(command: Command) -> bool {
    matches!(
        command,
        Command::TextPayload
            | Command::ImagePayload
            | Command::ImageChunk
            | Command::CompositePayload
            | Command::CompositeChunk
    )
}

impl Drop for PendingFrame {
    fn drop(&mut self) {
        let Some(hostname) = self.undelivered_peer.take() else {
            return;
        };
        if let Some(completion) = self.queued.completion.take() {
            let _ = completion.send(Err(DeliveryError::Transport(
                "Connection task closed".to_string(),
            )));
        }
        // The warning is user-facing and names clipboard content, so it is
        // raised only when a clipboard frame is abandoned during a real
        // shutdown. A forced reconnect also abandons the frame, but the
        // durable retry resends it; an abandoned file/batch frame belongs to
        // the file-transfer failure surface instead.
        if carries_clipboard_content(self.queued.command())
            && crate::sync_warning::record_delivery_shutdown(&hostname)
        {
            log::warn!(
                "Clipboard delivery to {hostname} was abandoned while TailSync was shutting down"
            );
        } else {
            log::debug!(
                "Delivery to {hostname} was abandoned before completion; the durable retry or the file-transfer surface handles it"
            );
        }
    }
}

/// Record a platform warning for permanent delivery failures that carry
/// domain meaning (currently: expired event timestamps).
pub fn record_permanent_delivery_warning(hostname: &str, command: Command, error: &DeliveryError) {
    if let DeliveryError::CompositeResult(result) = error {
        crate::sync_warning::record_composite_result(hostname, *result);
    }
    if matches!(error, DeliveryError::Expired(_)) {
        crate::sync_warning::record_expired_event(hostname);
    }
    // R4-04 / D-5: a permanent rejection is only worth a user-visible warning when
    // it actually dropped clipboard content. A rejected file frame belongs to the
    // file-transfer surface instead.
    if matches!(error, DeliveryError::Rejected(_)) && carries_clipboard_content(command) {
        crate::sync_warning::record_delivery_rejected(hostname);
    }
}

fn complete_expired_frame(frame: PendingFrame, hostname: &str) {
    crate::sync_warning::record_delivery_expired(hostname);
    frame.complete(Err(DeliveryError::Timeout(
        "queued frame expired before delivery".to_string(),
    )));
}

/// Typed outcome of a delivery attempt. Retry policy is expressed through
/// [`DeliveryError::is_retryable`] instead of string matching, so wording
/// changes can never alter delivery behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryError {
    /// The peer rejected the payload outright (permanent, do not retry).
    Rejected(String),
    CompositeResult(crate::protocol::composite::AckResult),
    /// The peer does not support or declined lazy clipboard offers; caller may
    /// fall back to eager delivery without raising an error warning.
    LazyUnsupported(String),
    /// The event was validly signed but outside the protocol's freshness
    /// window (permanent, do not retry).
    Expired(String),
    /// The acknowledgement window expired (retry with backoff).
    Timeout(String),
    /// The transport failed while writing or reading (reconnect and retry).
    Transport(String),
    /// The peer answered with an unexpected or mismatched frame.
    Protocol(String),
}

impl std::fmt::Display for DeliveryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CompositeResult(result) => {
                write!(formatter, "composite clipboard result: {result:?}")
            }
            Self::LazyUnsupported(message) => {
                write!(formatter, "lazy clipboard unsupported: {message}")
            }
            Self::Rejected(message) => write!(formatter, "peer rejected: {message}"),
            Self::Expired(message) => write!(formatter, "event expired: {message}"),
            Self::Timeout(message) => write!(formatter, "delivery timed out: {message}"),
            Self::Transport(message) => write!(formatter, "transport failed: {message}"),
            Self::Protocol(message) => write!(formatter, "protocol mismatch: {message}"),
        }
    }
}

impl DeliveryError {
    /// Whether a retry (after backoff or reconnect) can plausibly succeed.
    /// Peer rejections and expired events are permanent; transport, timeout,
    /// and protocol failures are retried while the frame remains fresh.
    pub fn is_retryable(&self) -> bool {
        !matches!(
            self,
            Self::Rejected(_)
                | Self::Expired(_)
                | Self::CompositeResult(_)
                | Self::LazyUnsupported(_)
        )
    }

    fn rejected(message: impl Into<String>) -> Self {
        Self::Rejected(message.into())
    }

    fn lazy_unsupported(message: impl Into<String>) -> Self {
        Self::LazyUnsupported(message.into())
    }

    fn expired(message: impl Into<String>) -> Self {
        Self::Expired(message.into())
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol(message.into())
    }

    fn transport(message: impl Into<String>) -> Self {
        Self::Transport(message.into())
    }
}

mod executor;
pub(crate) mod outbox;
mod race;
mod worker;

pub use executor::deliver_pending_frame;
pub use race::{
    candidate_delay, measured_candidate_delay, race_connections, race_connections_classified,
};
pub use worker::{run_connection_worker, ConnectionAdapter, WorkerConfig};

#[cfg(test)]
pub(crate) use executor::{validate_event_ack, validate_file_ack};
#[cfg(test)]
use worker::receive_scheduled_frame;

#[cfg(test)]
mod tests;
