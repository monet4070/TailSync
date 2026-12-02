//! Lazy clipboard wire payloads: lightweight metadata offers and on-demand
//! streaming fetch frames. No clipboard text snippets or raw file paths are
//! ever carried in an offer; only verified content digests, sizes, canonical
//! format flags, and sanitized file names travel before paste.
use crate::{
    MessageId, ProtocolError, EVENT_TIMESTAMP_WINDOW_MS, MAX_IMAGE_PAYLOAD_SIZE,
    MAX_TEXT_PAYLOAD_SIZE,
};

/// Plain text up to this byte size is pushed eagerly for instant paste; larger
/// text, images, composite rich content, and file batches use lazy offers when
/// both peers negotiate `lazy_clipboard`.
pub const LAZY_TEXT_EAGER_THRESHOLD: usize = 64 * 1024;
/// Default retention window for clipboard text/image/composite offers (5 min).
pub const LAZY_OFFER_TTL_MS: u64 = 5 * 60 * 1000;
/// Maximum retention window for file-batch lazy offers (24 hours).
pub const LAZY_FILE_OFFER_TTL_MS: u64 = 24 * 60 * 60 * 1000;
/// Maximum raw chunk data size for an on-demand fetch stream frame (512 KiB).
pub const LAZY_FETCH_CHUNK_SIZE: usize = 512 * 1024;
/// Fixed header size of [`ClipboardFetchChunk`].
pub const LAZY_FETCH_CHUNK_HEADER_SIZE: usize = 68;
/// Maximum wire payload size of [`Command::ClipboardFetchChunk`].
pub const MAX_LAZY_FETCH_CHUNK_PAYLOAD_SIZE: usize =
    LAZY_FETCH_CHUNK_HEADER_SIZE + LAZY_FETCH_CHUNK_SIZE;
/// Maximum wire payload size of [`Command::ClipboardOffer`].
pub const MAX_LAZY_OFFER_PAYLOAD_SIZE: usize = 16 * 1024;
/// Maximum number of files advertised in a lazy file-batch offer.
pub const MAX_LAZY_FILE_COUNT: usize = 20;
/// Maximum aggregate byte size of a lazy file-batch offer (1 GiB).
pub const MAX_LAZY_FILE_BATCH_BYTES: u64 = 1024 * 1024 * 1024;
/// Eager control flavor/format marker placed on the OS clipboard alongside
/// promised formats so TailSync's monitor never self-triggers delayed rendering.
pub const LAZY_OFFER_CONTROL_FORMAT: &str = "org.tailsync.lazy-offer";

const OFFER_MAGIC: [u8; 4] = *b"LOF1";
const OFFER_ACK_MAGIC: [u8; 4] = *b"LOA1";
const FETCH_REQ_MAGIC: [u8; 4] = *b"LFR1";
const FETCH_CHUNK_MAGIC: [u8; 4] = *b"LFC1";
const FETCH_COMPLETE_MAGIC: [u8; 4] = *b"LFOK";
const FETCH_REJECT_MAGIC: [u8; 4] = *b"LFRJ";
const CODEC_VERSION: u8 = 1;
const MAX_REJECT_DETAIL_BYTES: usize = 256;

/// Canonical content kind advertised by a [`ClipboardOffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum LazyOfferKind {
    Text = 1,
    Image = 2,
    Composite = 3,
    FileBatch = 4,
}

impl LazyOfferKind {
    pub fn from_u8(value: u8) -> Result<Self, ProtocolError> {
        match value {
            1 => Ok(Self::Text),
            2 => Ok(Self::Image),
            3 => Ok(Self::Composite),
            4 => Ok(Self::FileBatch),
            _ => Err(ProtocolError::InvalidLazyClipboard),
        }
    }

    pub fn max_bytes(self) -> u64 {
        match self {
            Self::Text => MAX_TEXT_PAYLOAD_SIZE as u64,
            Self::Image | Self::Composite => MAX_IMAGE_PAYLOAD_SIZE as u64,
            Self::FileBatch => MAX_LAZY_FILE_BATCH_BYTES,
        }
    }

    pub fn max_ttl_ms(self) -> u64 {
        match self {
            Self::FileBatch => LAZY_FILE_OFFER_TTL_MS,
            Self::Text | Self::Image | Self::Composite => LAZY_OFFER_TTL_MS,
        }
    }
}

/// Platform-neutral clipboard format capability flags advertised in an offer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct LazyFormatMask(u8);

impl LazyFormatMask {
    pub const PLAIN_TEXT: u8 = 0x01;
    pub const HTML: u8 = 0x02;
    pub const RTF: u8 = 0x04;
    pub const PNG: u8 = 0x08;
    pub const IMAGE_BITMAP: u8 = 0x10;
    pub const FILE_PATHS: u8 = 0x20;
    const ALL_VALID: u8 = Self::PLAIN_TEXT
        | Self::HTML
        | Self::RTF
        | Self::PNG
        | Self::IMAGE_BITMAP
        | Self::FILE_PATHS;

    pub fn from_bits(bits: u8) -> Result<Self, ProtocolError> {
        if bits == 0 || (bits & !Self::ALL_VALID) != 0 {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        Ok(Self(bits))
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn contains(self, flag: u8) -> bool {
        (self.0 & flag) == flag
    }

    pub const fn text() -> Self {
        Self(Self::PLAIN_TEXT)
    }

    pub const fn image() -> Self {
        Self(Self::PNG | Self::IMAGE_BITMAP)
    }

    pub const fn files() -> Self {
        Self(Self::FILE_PATHS)
    }
}

/// One sanitized file entry inside a `FileBatch` lazy offer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LazyOfferedFile {
    pub name: String,
    pub size: u64,
    pub hash: String,
}

impl LazyOfferedFile {
    fn validate(&self) -> Result<(), ProtocolError> {
        if self.name.is_empty()
            || self.name.len() > 255
            || self.name == "."
            || self.name == ".."
            || self
                .name
                .bytes()
                .any(|b| b == 0 || b == b'/' || b == b'\\' || b < 0x20 || b == 0x7f)
        {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        if self.hash.is_empty()
            || self.hash.len() > 128
            || !self.hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        Ok(())
    }
}

/// Metadata announcement sent instead of full clipboard bytes when lazy
/// clipboard is negotiated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardOffer {
    pub offer_id: MessageId,
    pub timestamp_ms: i64,
    pub ttl_ms: u64,
    pub kind: LazyOfferKind,
    pub formats: LazyFormatMask,
    pub total_bytes: u64,
    pub content_digest: [u8; 32],
    pub image_dimensions: Option<(u32, u32)>,
    pub files: Vec<LazyOfferedFile>,
}

impl ClipboardOffer {
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.ttl_ms == 0 || self.ttl_ms > self.kind.max_ttl_ms() {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        if self.total_bytes == 0 || self.total_bytes > self.kind.max_bytes() {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        match self.kind {
            LazyOfferKind::Image => {
                let (w, h) = self
                    .image_dimensions
                    .ok_or(ProtocolError::InvalidLazyClipboard)?;
                if w == 0 || h == 0 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let expected = (w as u64)
                    .checked_mul(h as u64)
                    .and_then(|pixels| pixels.checked_mul(4))
                    .and_then(|bytes| bytes.checked_add(8))
                    .ok_or(ProtocolError::InvalidLazyClipboard)?;
                if expected != self.total_bytes || !self.files.is_empty() {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
            }
            LazyOfferKind::FileBatch => {
                if self.image_dimensions.is_some()
                    || self.files.is_empty()
                    || self.files.len() > MAX_LAZY_FILE_COUNT
                    || !self.formats.contains(LazyFormatMask::FILE_PATHS)
                {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let mut sum = 0u64;
                for file in &self.files {
                    file.validate()?;
                    sum = sum
                        .checked_add(file.size)
                        .ok_or(ProtocolError::InvalidLazyClipboard)?;
                }
                if sum != self.total_bytes {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
            }
            LazyOfferKind::Text | LazyOfferKind::Composite => {
                if self.image_dimensions.is_some() || !self.files.is_empty() {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
            }
        }
        Ok(())
    }

    pub fn validate_timestamp(&self, now_ms: i64) -> Result<(), ProtocolError> {
        if self.timestamp_ms.abs_diff(now_ms) > EVENT_TIMESTAMP_WINDOW_MS as u64 {
            return Err(ProtocolError::EventTimestampOutsideWindow);
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        self.validate()?;
        let mut out = Vec::with_capacity(96 + self.files.len() * 96);
        out.extend_from_slice(&OFFER_MAGIC);
        out.push(CODEC_VERSION);
        out.push(self.kind as u8);
        out.push(self.formats.bits());
        out.push(0);
        out.extend_from_slice(&self.offer_id.0);
        out.extend_from_slice(&self.timestamp_ms.to_be_bytes());
        out.extend_from_slice(&self.ttl_ms.to_be_bytes());
        out.extend_from_slice(&self.total_bytes.to_be_bytes());
        out.extend_from_slice(&self.content_digest);
        let (w, h) = self.image_dimensions.unwrap_or((0, 0));
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&(self.files.len() as u16).to_be_bytes());
        for file in &self.files {
            out.extend_from_slice(&(file.name.len() as u16).to_be_bytes());
            out.extend_from_slice(file.name.as_bytes());
            out.extend_from_slice(&file.size.to_be_bytes());
            out.extend_from_slice(&(file.hash.len() as u16).to_be_bytes());
            out.extend_from_slice(file.hash.as_bytes());
        }
        if out.len() > MAX_LAZY_OFFER_PAYLOAD_SIZE {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        Ok(out)
    }

    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() < 90
            || payload.len() > MAX_LAZY_OFFER_PAYLOAD_SIZE
            || payload[0..4] != OFFER_MAGIC
            || payload[4] != CODEC_VERSION
            || payload[7] != 0
        {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let kind = LazyOfferKind::from_u8(payload[5])?;
        let formats = LazyFormatMask::from_bits(payload[6])?;
        let mut offer_id = [0u8; 16];
        offer_id.copy_from_slice(&payload[8..24]);
        let timestamp_ms = i64::from_be_bytes(
            payload[24..32]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let ttl_ms = u64::from_be_bytes(
            payload[32..40]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let total_bytes = u64::from_be_bytes(
            payload[40..48]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let mut content_digest = [0u8; 32];
        content_digest.copy_from_slice(&payload[48..80]);
        let w = u32::from_be_bytes(
            payload[80..84]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let h = u32::from_be_bytes(
            payload[84..88]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let image_dimensions = match (w, h) {
            (0, 0) => None,
            (w, h) if w > 0 && h > 0 => Some((w, h)),
            _ => return Err(ProtocolError::InvalidLazyClipboard),
        };
        let file_count = u16::from_be_bytes(
            payload[88..90]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        ) as usize;
        if file_count > MAX_LAZY_FILE_COUNT {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let mut cursor = 90usize;
        let mut files = Vec::with_capacity(file_count);
        for _ in 0..file_count {
            let name_len = read_u16(payload, &mut cursor)? as usize;
            let name_bytes = read_slice(payload, &mut cursor, name_len)?;
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?
                .to_string();
            let size = read_u64(payload, &mut cursor)?;
            let hash_len = read_u16(payload, &mut cursor)? as usize;
            let hash_bytes = read_slice(payload, &mut cursor, hash_len)?;
            let hash = std::str::from_utf8(hash_bytes)
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?
                .to_string();
            files.push(LazyOfferedFile { name, size, hash });
        }
        if cursor != payload.len() {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let offer = Self {
            offer_id: MessageId(offer_id),
            timestamp_ms,
            ttl_ms,
            kind,
            formats,
            total_bytes,
            content_digest,
            image_dimensions,
            files,
        };
        offer.validate()?;
        Ok(offer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LazyOfferAckStatus {
    Accepted = 0,
    Superseded = 1,
    Rejected = 2,
}

impl LazyOfferAckStatus {
    pub fn from_u8(value: u8) -> Result<Self, ProtocolError> {
        match value {
            0 => Ok(Self::Accepted),
            1 => Ok(Self::Superseded),
            2 => Ok(Self::Rejected),
            _ => Err(ProtocolError::InvalidLazyClipboard),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardOfferAck {
    pub offer_id: MessageId,
    pub status: LazyOfferAckStatus,
}

impl ClipboardOfferAck {
    pub fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(22);
        out.extend_from_slice(&OFFER_ACK_MAGIC);
        out.push(CODEC_VERSION);
        out.push(self.status as u8);
        out.extend_from_slice(&self.offer_id.0);
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() != 22 || payload[0..4] != OFFER_ACK_MAGIC || payload[4] != CODEC_VERSION {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let status = LazyOfferAckStatus::from_u8(payload[5])?;
        let mut offer_id = [0u8; 16];
        offer_id.copy_from_slice(&payload[6..22]);
        Ok(Self {
            offer_id: MessageId(offer_id),
            status,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardFetchReq {
    pub offer_id: MessageId,
}

impl ClipboardFetchReq {
    pub fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(22);
        out.extend_from_slice(&FETCH_REQ_MAGIC);
        out.push(CODEC_VERSION);
        out.push(0);
        out.extend_from_slice(&self.offer_id.0);
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() != 22
            || payload[0..4] != FETCH_REQ_MAGIC
            || payload[4] != CODEC_VERSION
            || payload[5] != 0
        {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let mut offer_id = [0u8; 16];
        offer_id.copy_from_slice(&payload[6..22]);
        Ok(Self {
            offer_id: MessageId(offer_id),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFetchChunk {
    pub offer_id: MessageId,
    pub file_index: u32,
    pub offset: u64,
    pub data: Vec<u8>,
}

impl ClipboardFetchChunk {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        if self.data.is_empty() || self.data.len() > LAZY_FETCH_CHUNK_SIZE {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let mut out = Vec::with_capacity(LAZY_FETCH_CHUNK_HEADER_SIZE + self.data.len());
        out.extend_from_slice(&FETCH_CHUNK_MAGIC);
        out.extend_from_slice(&self.offer_id.0);
        out.extend_from_slice(&self.file_index.to_be_bytes());
        out.extend_from_slice(&self.offset.to_be_bytes());
        out.extend_from_slice(&(self.data.len() as u32).to_be_bytes());
        out.extend_from_slice(blake3::hash(&self.data).as_bytes());
        out.extend_from_slice(&self.data);
        Ok(out)
    }

    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() < LAZY_FETCH_CHUNK_HEADER_SIZE || payload[0..4] != FETCH_CHUNK_MAGIC {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let mut offer_id = [0u8; 16];
        offer_id.copy_from_slice(&payload[4..20]);
        let file_index = u32::from_be_bytes(
            payload[20..24]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let offset = u64::from_be_bytes(
            payload[24..32]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let data_len = u32::from_be_bytes(
            payload[32..36]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        ) as usize;
        if data_len == 0
            || data_len > LAZY_FETCH_CHUNK_SIZE
            || payload.len() != LAZY_FETCH_CHUNK_HEADER_SIZE + data_len
        {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let data = payload[LAZY_FETCH_CHUNK_HEADER_SIZE..].to_vec();
        if blake3::hash(&data).as_bytes() != &payload[36..68] {
            return Err(ProtocolError::ChecksumMismatch);
        }
        Ok(Self {
            offer_id: MessageId(offer_id),
            file_index,
            offset,
            data,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClipboardFetchComplete {
    pub offer_id: MessageId,
    pub total_bytes: u64,
    pub content_digest: [u8; 32],
}

impl ClipboardFetchComplete {
    pub fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(61);
        out.extend_from_slice(&FETCH_COMPLETE_MAGIC);
        out.push(CODEC_VERSION);
        out.extend_from_slice(&self.offer_id.0);
        out.extend_from_slice(&self.total_bytes.to_be_bytes());
        out.extend_from_slice(&self.content_digest);
        out
    }

    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() != 61
            || payload[0..4] != FETCH_COMPLETE_MAGIC
            || payload[4] != CODEC_VERSION
        {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let mut offer_id = [0u8; 16];
        offer_id.copy_from_slice(&payload[5..21]);
        let total_bytes = u64::from_be_bytes(
            payload[21..29]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        );
        let mut content_digest = [0u8; 32];
        content_digest.copy_from_slice(&payload[29..61]);
        Ok(Self {
            offer_id: MessageId(offer_id),
            total_bytes,
            content_digest,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LazyFetchRejectReason {
    NotFound = 1,
    Expired = 2,
    Unauthorized = 3,
    SourceChanged = 4,
    TemporaryPressure = 5,
    TooLarge = 6,
}

impl LazyFetchRejectReason {
    pub fn from_u8(value: u8) -> Result<Self, ProtocolError> {
        match value {
            1 => Ok(Self::NotFound),
            2 => Ok(Self::Expired),
            3 => Ok(Self::Unauthorized),
            4 => Ok(Self::SourceChanged),
            5 => Ok(Self::TemporaryPressure),
            6 => Ok(Self::TooLarge),
            _ => Err(ProtocolError::InvalidLazyClipboard),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFetchReject {
    pub offer_id: MessageId,
    pub reason: LazyFetchRejectReason,
    pub detail: String,
}

impl ClipboardFetchReject {
    pub fn new(
        offer_id: MessageId,
        reason: LazyFetchRejectReason,
        detail: impl Into<String>,
    ) -> Self {
        let mut detail = detail.into();
        if detail.len() > MAX_REJECT_DETAIL_BYTES {
            let mut end = MAX_REJECT_DETAIL_BYTES;
            while !detail.is_char_boundary(end) {
                end -= 1;
            }
            detail.truncate(end);
        }
        Self {
            offer_id,
            reason,
            detail,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        if self.detail.len() > MAX_REJECT_DETAIL_BYTES {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let mut out = Vec::with_capacity(24 + self.detail.len());
        out.extend_from_slice(&FETCH_REJECT_MAGIC);
        out.push(CODEC_VERSION);
        out.push(self.reason as u8);
        out.extend_from_slice(&self.offer_id.0);
        out.extend_from_slice(&(self.detail.len() as u16).to_be_bytes());
        out.extend_from_slice(self.detail.as_bytes());
        Ok(out)
    }

    pub fn decode(payload: &[u8]) -> Result<Self, ProtocolError> {
        if payload.len() < 24 || payload[0..4] != FETCH_REJECT_MAGIC || payload[4] != CODEC_VERSION
        {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let reason = LazyFetchRejectReason::from_u8(payload[5])?;
        let mut offer_id = [0u8; 16];
        offer_id.copy_from_slice(&payload[6..22]);
        let detail_len = u16::from_be_bytes(
            payload[22..24]
                .try_into()
                .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
        ) as usize;
        if detail_len > MAX_REJECT_DETAIL_BYTES || payload.len() != 24 + detail_len {
            return Err(ProtocolError::InvalidLazyClipboard);
        }
        let detail = std::str::from_utf8(&payload[24..])
            .map_err(|_| ProtocolError::InvalidLazyClipboard)?
            .to_string();
        Ok(Self {
            offer_id: MessageId(offer_id),
            reason,
            detail,
        })
    }
}

/// Maximum body length accepted on the local helper stdin/stdout lazy IPC pipe.
pub const LAZY_HELPER_MAX_FRAME_BODY: usize = 40 * 1024 * 1024;
pub const LAZY_HELPER_LEGACY_REGISTER_KIND: u8 = 1;
pub const LAZY_HELPER_REGISTER_KIND: u8 = 6;
pub const LAZY_HELPER_REGISTER_CAPABILITY: u32 = 1;

/// Daemon → Helper binary IPC commands for `--lazy-serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyHelperCommand {
    Register {
        registration_id: u64,
        offer_id: MessageId,
        token: [u8; 16],
        expected_revision: i64,
        item_count: u16,
        formats: Vec<String>,
    },
    ProvideResult {
        req_id: u64,
        ok: bool,
        body: Vec<u8>,
    },
    Clear {
        registration_id: u64,
        offer_id: MessageId,
    },
    /// Cancel a queued or pre-write `Register` attempt without invalidating an
    /// already-written native promise. Processed immediately on the helper's
    /// stdin thread so blocked renderers cannot cause late clipboard clears.
    CancelRegister {
        registration_id: u64,
        offer_id: MessageId,
    },
    Shutdown,
}

/// Registration status reported by the OS lazy clipboard helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LazyRegisterStatus {
    Ok = 0,
    /// The expected revision was stale before any native mutation.
    Superseded = 1,
    /// The helper guarantees that this attempt did not modify the clipboard.
    Failed = 2,
    /// The first native mutation was attempted, but publication is not confirmed.
    Uncertain = 3,
}

impl LazyRegisterStatus {
    pub fn from_u8(v: u8) -> Result<Self, ProtocolError> {
        match v {
            0 => Ok(Self::Ok),
            1 => Ok(Self::Superseded),
            2 => Ok(Self::Failed),
            3 => Ok(Self::Uncertain),
            _ => Err(ProtocolError::InvalidLazyClipboard),
        }
    }
}

/// Helper → Daemon binary IPC events from `--lazy-serve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LazyHelperEvent {
    Registered {
        registration_id: u64,
        offer_id: MessageId,
        status: LazyRegisterStatus,
        revision: i64,
    },
    Provide {
        req_id: u64,
        registration_id: u64,
        offer_id: MessageId,
        item_index: u16,
        format: String,
    },
    Finished {
        registration_id: u64,
        offer_id: MessageId,
    },
    /// Emitted by the OS helper only after a timely `ProvideResult` was
    /// actually handed to the OS clipboard API (`setData`/`SetClipboardData`).
    Provided {
        req_id: u64,
        registration_id: u64,
        offer_id: MessageId,
        ok: bool,
    },
}

impl LazyHelperCommand {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut payload = Vec::new();
        let kind: u8 = match self {
            Self::Register {
                registration_id,
                offer_id,
                token,
                expected_revision,
                item_count,
                formats,
            } => {
                if *item_count == 0 || formats.is_empty() || formats.len() > 16 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                payload.extend_from_slice(&registration_id.to_be_bytes());
                payload.extend_from_slice(&offer_id.0);
                payload.extend_from_slice(token);
                payload.extend_from_slice(&expected_revision.to_be_bytes());
                payload.extend_from_slice(&item_count.to_be_bytes());
                payload.extend_from_slice(&(formats.len() as u16).to_be_bytes());
                for name in formats {
                    if name.is_empty() || name.len() > 256 {
                        return Err(ProtocolError::InvalidLazyClipboard);
                    }
                    payload.extend_from_slice(&(name.len() as u16).to_be_bytes());
                    payload.extend_from_slice(name.as_bytes());
                }
                LAZY_HELPER_REGISTER_KIND
            }
            Self::ProvideResult { req_id, ok, body } => {
                if body.len() > LAZY_HELPER_MAX_FRAME_BODY {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                payload.extend_from_slice(&req_id.to_be_bytes());
                payload.push(u8::from(*ok));
                payload.extend_from_slice(body);
                2
            }
            Self::Clear {
                registration_id,
                offer_id,
            } => {
                payload.extend_from_slice(&registration_id.to_be_bytes());
                payload.extend_from_slice(&offer_id.0);
                3
            }
            Self::Shutdown => 4,
            Self::CancelRegister {
                registration_id,
                offer_id,
            } => {
                payload.extend_from_slice(&registration_id.to_be_bytes());
                payload.extend_from_slice(&offer_id.0);
                5
            }
        };
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(kind);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    pub fn decode_body(kind: u8, payload: &[u8]) -> Result<Self, ProtocolError> {
        match kind {
            LAZY_HELPER_REGISTER_KIND => {
                if payload.len() < 52 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let registration_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let mut offer_id = [0u8; 16];
                offer_id.copy_from_slice(&payload[8..24]);
                let mut token = [0u8; 16];
                token.copy_from_slice(&payload[24..40]);
                let expected_revision = i64::from_be_bytes(
                    payload[40..48]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let item_count = u16::from_be_bytes([payload[48], payload[49]]);
                let format_count = u16::from_be_bytes([payload[50], payload[51]]) as usize;
                if item_count == 0 || format_count == 0 || format_count > 16 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let mut cursor = 52usize;
                let mut formats = Vec::with_capacity(format_count);
                for _ in 0..format_count {
                    let len = read_u16(payload, &mut cursor)? as usize;
                    if len == 0 || len > 256 {
                        return Err(ProtocolError::InvalidLazyClipboard);
                    }
                    let slice = read_slice(payload, &mut cursor, len)?;
                    let name = std::str::from_utf8(slice)
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?
                        .to_string();
                    formats.push(name);
                }
                if cursor != payload.len() {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                Ok(Self::Register {
                    registration_id,
                    offer_id: MessageId(offer_id),
                    token,
                    expected_revision,
                    item_count,
                    formats,
                })
            }
            2 => {
                if payload.len() < 9 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let req_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let ok = match payload[8] {
                    0 => false,
                    1 => true,
                    _ => return Err(ProtocolError::InvalidLazyClipboard),
                };
                Ok(Self::ProvideResult {
                    req_id,
                    ok,
                    body: payload[9..].to_vec(),
                })
            }
            3 => {
                if payload.len() != 24 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let registration_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let mut offer_id = [0u8; 16];
                offer_id.copy_from_slice(&payload[8..24]);
                Ok(Self::Clear {
                    registration_id,
                    offer_id: MessageId(offer_id),
                })
            }
            4 => {
                if !payload.is_empty() {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                Ok(Self::Shutdown)
            }
            5 => {
                if payload.len() != 24 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let registration_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let mut offer_id = [0u8; 16];
                offer_id.copy_from_slice(&payload[8..24]);
                Ok(Self::CancelRegister {
                    registration_id,
                    offer_id: MessageId(offer_id),
                })
            }
            _ => Err(ProtocolError::InvalidLazyClipboard),
        }
    }
}

impl LazyHelperEvent {
    pub fn encode(&self) -> Result<Vec<u8>, ProtocolError> {
        let mut payload = Vec::new();
        let kind: u8 = match self {
            Self::Registered {
                registration_id,
                offer_id,
                status,
                revision,
            } => {
                payload.extend_from_slice(&registration_id.to_be_bytes());
                payload.extend_from_slice(&offer_id.0);
                payload.push(*status as u8);
                payload.extend_from_slice(&revision.to_be_bytes());
                10
            }
            Self::Provide {
                req_id,
                registration_id,
                offer_id,
                item_index,
                format,
            } => {
                if format.is_empty() || format.len() > 256 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                payload.extend_from_slice(&req_id.to_be_bytes());
                payload.extend_from_slice(&registration_id.to_be_bytes());
                payload.extend_from_slice(&offer_id.0);
                payload.extend_from_slice(&item_index.to_be_bytes());
                payload.extend_from_slice(format.as_bytes());
                11
            }
            Self::Finished {
                registration_id,
                offer_id,
            } => {
                payload.extend_from_slice(&registration_id.to_be_bytes());
                payload.extend_from_slice(&offer_id.0);
                12
            }
            Self::Provided {
                req_id,
                registration_id,
                offer_id,
                ok,
            } => {
                payload.extend_from_slice(&req_id.to_be_bytes());
                payload.extend_from_slice(&registration_id.to_be_bytes());
                payload.extend_from_slice(&offer_id.0);
                payload.push(u8::from(*ok));
                13
            }
        };
        let mut frame = Vec::with_capacity(5 + payload.len());
        frame.push(kind);
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);
        Ok(frame)
    }

    pub fn decode_body(kind: u8, payload: &[u8]) -> Result<Self, ProtocolError> {
        match kind {
            10 => {
                if payload.len() != 33 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let registration_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let mut offer_id = [0u8; 16];
                offer_id.copy_from_slice(&payload[8..24]);
                let status = LazyRegisterStatus::from_u8(payload[24])?;
                let revision = i64::from_be_bytes(
                    payload[25..33]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                Ok(Self::Registered {
                    registration_id,
                    offer_id: MessageId(offer_id),
                    status,
                    revision,
                })
            }
            11 => {
                if payload.len() < 35 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let req_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let registration_id = u64::from_be_bytes(
                    payload[8..16]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let mut offer_id = [0u8; 16];
                offer_id.copy_from_slice(&payload[16..32]);
                let item_index = u16::from_be_bytes([payload[32], payload[33]]);
                let format = std::str::from_utf8(&payload[34..])
                    .map_err(|_| ProtocolError::InvalidLazyClipboard)?
                    .to_string();
                if format.is_empty() || format.len() > 256 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                Ok(Self::Provide {
                    req_id,
                    registration_id,
                    offer_id: MessageId(offer_id),
                    item_index,
                    format,
                })
            }
            12 => {
                if payload.len() != 24 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let registration_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let mut offer_id = [0u8; 16];
                offer_id.copy_from_slice(&payload[8..24]);
                Ok(Self::Finished {
                    registration_id,
                    offer_id: MessageId(offer_id),
                })
            }
            13 => {
                if payload.len() != 33 {
                    return Err(ProtocolError::InvalidLazyClipboard);
                }
                let req_id = u64::from_be_bytes(
                    payload[0..8]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let registration_id = u64::from_be_bytes(
                    payload[8..16]
                        .try_into()
                        .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
                );
                let mut offer_id = [0u8; 16];
                offer_id.copy_from_slice(&payload[16..32]);
                let ok = match payload[32] {
                    0 => false,
                    1 => true,
                    _ => return Err(ProtocolError::InvalidLazyClipboard),
                };
                Ok(Self::Provided {
                    req_id,
                    registration_id,
                    offer_id: MessageId(offer_id),
                    ok,
                })
            }
            _ => Err(ProtocolError::InvalidLazyClipboard),
        }
    }
}

fn read_u16(bytes: &[u8], cursor: &mut usize) -> Result<u16, ProtocolError> {
    let slice = read_slice(bytes, cursor, 2)?;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u64(bytes: &[u8], cursor: &mut usize) -> Result<u64, ProtocolError> {
    let slice = read_slice(bytes, cursor, 8)?;
    Ok(u64::from_be_bytes(
        slice
            .try_into()
            .map_err(|_| ProtocolError::InvalidLazyClipboard)?,
    ))
}

fn read_slice<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    len: usize,
) -> Result<&'a [u8], ProtocolError> {
    let end = cursor
        .checked_add(len)
        .ok_or(ProtocolError::InvalidLazyClipboard)?;
    let slice = bytes
        .get(*cursor..end)
        .ok_or(ProtocolError::InvalidLazyClipboard)?;
    *cursor = end;
    Ok(slice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Command, Frame, LEGACY_VERSION};

    #[test]
    fn lazy_offer_round_trips_all_kinds_and_rejects_corruption() {
        let image = ClipboardOffer {
            offer_id: MessageId([0x11; 16]),
            timestamp_ms: 1_700_000_000_000,
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Image,
            formats: LazyFormatMask::image(),
            total_bytes: 8 + 4 * 4 * 4,
            content_digest: [0x22; 32],
            image_dimensions: Some((4, 4)),
            files: vec![],
        };
        let encoded = image.encode().unwrap();
        assert_eq!(ClipboardOffer::decode(&encoded).unwrap(), image);
        assert!(ClipboardOffer::decode(&encoded[..encoded.len() - 1]).is_err());
        let mut trailing = encoded.clone();
        trailing.push(0);
        assert!(ClipboardOffer::decode(&trailing).is_err());

        let files = ClipboardOffer {
            offer_id: MessageId([0x33; 16]),
            timestamp_ms: 1_700_000_000_000,
            ttl_ms: LAZY_FILE_OFFER_TTL_MS,
            kind: LazyOfferKind::FileBatch,
            formats: LazyFormatMask::files(),
            total_bytes: 1500,
            content_digest: [0x44; 32],
            image_dimensions: None,
            files: vec![
                LazyOfferedFile {
                    name: "report.pdf".into(),
                    size: 1000,
                    hash: "aabbccdd".into(),
                },
                LazyOfferedFile {
                    name: "notes.txt".into(),
                    size: 500,
                    hash: "11223344".into(),
                },
            ],
        };
        assert_eq!(
            ClipboardOffer::decode(&files.encode().unwrap()).unwrap(),
            files
        );

        let mut traversal = files.clone();
        traversal.files[0].name = "../secret".into();
        assert!(traversal.encode().is_err());
    }

    #[test]
    fn lazy_control_and_chunk_frames_round_trip_and_are_v5_only() {
        let ack = ClipboardOfferAck {
            offer_id: MessageId([0xaa; 16]),
            status: LazyOfferAckStatus::Accepted,
        };
        assert_eq!(ClipboardOfferAck::decode(&ack.encode()).unwrap(), ack);

        let req = ClipboardFetchReq {
            offer_id: MessageId([0xbb; 16]),
        };
        assert_eq!(ClipboardFetchReq::decode(&req.encode()).unwrap(), req);

        let chunk = ClipboardFetchChunk {
            offer_id: MessageId([0xcc; 16]),
            file_index: 2,
            offset: 4096,
            data: vec![0x5a; 1024],
        };
        let mut encoded_chunk = chunk.encode().unwrap();
        assert_eq!(ClipboardFetchChunk::decode(&encoded_chunk).unwrap(), chunk);
        encoded_chunk[LAZY_FETCH_CHUNK_HEADER_SIZE] ^= 0xff;
        assert!(matches!(
            ClipboardFetchChunk::decode(&encoded_chunk),
            Err(ProtocolError::ChecksumMismatch)
        ));

        let complete = ClipboardFetchComplete {
            offer_id: MessageId([0xdd; 16]),
            total_bytes: 1024,
            content_digest: [0xee; 32],
        };
        assert_eq!(
            ClipboardFetchComplete::decode(&complete.encode()).unwrap(),
            complete
        );

        let reject = ClipboardFetchReject::new(
            MessageId([0xff; 16]),
            LazyFetchRejectReason::Expired,
            "offer expired",
        );
        assert_eq!(
            ClipboardFetchReject::decode(&reject.encode().unwrap()).unwrap(),
            reject
        );

        for command in [
            Command::ClipboardOffer,
            Command::ClipboardOfferAck,
            Command::ClipboardFetchReq,
            Command::ClipboardFetchChunk,
            Command::ClipboardFetchComplete,
            Command::ClipboardFetchReject,
        ] {
            let frame = Frame::try_new(command, 0, 1, vec![1, 2, 3]).unwrap();
            let v4_wire = frame.encode_with_version(LEGACY_VERSION);
            assert!(matches!(
                Frame::decode_with_version(&v4_wire, LEGACY_VERSION),
                Err(ProtocolError::UnsupportedVersion(LEGACY_VERSION))
            ));
            let v5_wire = frame.encode();
            assert_eq!(Frame::decode(&v5_wire).unwrap().0.command, command);
        }

        // Helper IPC commands and events round-trip with instance-bound registration_id.
        let reg_cmd = LazyHelperCommand::Register {
            registration_id: 42,
            offer_id: MessageId([0x12; 16]),
            token: [0x34; 16],
            expected_revision: 99,
            item_count: 1,
            formats: vec!["public.utf8-plain-text".into(), "public.png".into()],
        };
        let encoded = reg_cmd.encode().unwrap();
        assert_eq!(
            LazyHelperCommand::decode_body(encoded[0], &encoded[5..]).unwrap(),
            reg_cmd
        );
        let clear_cmd = LazyHelperCommand::Clear {
            registration_id: 42,
            offer_id: MessageId([0x12; 16]),
        };
        let encoded = clear_cmd.encode().unwrap();
        assert_eq!(
            LazyHelperCommand::decode_body(encoded[0], &encoded[5..]).unwrap(),
            clear_cmd
        );
        let cancel_cmd = LazyHelperCommand::CancelRegister {
            registration_id: 42,
            offer_id: MessageId([0x12; 16]),
        };
        let encoded = cancel_cmd.encode().unwrap();
        assert_eq!(
            LazyHelperCommand::decode_body(encoded[0], &encoded[5..]).unwrap(),
            cancel_cmd
        );
        for ev in [
            LazyHelperEvent::Registered {
                registration_id: 42,
                offer_id: MessageId([0x12; 16]),
                status: LazyRegisterStatus::Ok,
                revision: 100,
            },
            LazyHelperEvent::Provide {
                req_id: 7,
                registration_id: 42,
                offer_id: MessageId([0x12; 16]),
                item_index: 0,
                format: "CF_DIBV5".into(),
            },
            LazyHelperEvent::Finished {
                registration_id: 42,
                offer_id: MessageId([0x12; 16]),
            },
            LazyHelperEvent::Provided {
                req_id: 7,
                registration_id: 42,
                offer_id: MessageId([0x12; 16]),
                ok: true,
            },
        ] {
            let encoded = ev.encode().unwrap();
            assert_eq!(
                LazyHelperEvent::decode_body(encoded[0], &encoded[5..]).unwrap(),
                ev
            );
        }
    }
}
