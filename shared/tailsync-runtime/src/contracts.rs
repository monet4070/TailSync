//! Versioned contracts shared by the local UI transports.
//!
//! The capability response is intentionally small.  It lets a client choose
//! an optional transport optimization without guessing from platform names or
//! falling back after an authentication or protocol error.

use serde::{de::Error as _, Deserialize, Deserializer, Serialize};

use tailsync_core::pairing::{PairingFailure, PairingFailureKind};

pub const LOCAL_CONTRACT_SCHEMA_VERSION: u32 = 2;
pub const LOCAL_PREVIEW_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const STABLE_ERROR_SCHEMA_VERSION: u32 = 1;

/// Stable local-IPC error categories. Deserializers deliberately map future
/// categories to `internal_error` so an older UI never crashes or guesses a
/// retry policy for an error it does not understand.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StableErrorCode {
    InvalidArgument,
    NotFound,
    TemporarilyBusy,
    StorageUnavailable,
    Unauthorized,
    ProtocolIncompatible,
    PublishPartial,
    PublishUnknown,
    PublishSuperseded,
    NativeOnly,
    OriginalsIncomplete,
    ResourcesIncomplete,
    NoSingleImage,
    FormatUnavailable,
    UnsupportedFormat,
    PairingIdentityMismatch,
    PairingWindowClosed,
    PairingTimedOut,
    PairingConnectionClosed,
    PairingBusy,
    PairingCancelled,
    #[serde(other)]
    InternalError,
}

impl StableErrorCode {
    pub fn from_manual_lan_probe(
        error: &tailsync_core::peer::lan_hints::ManualLanProbeError,
    ) -> Self {
        use tailsync_core::peer::lan_hints::ManualLanProbeError;
        match error {
            ManualLanProbeError::InvalidArgument(_) => Self::InvalidArgument,
            ManualLanProbeError::NoResponse(_) => Self::NotFound,
            ManualLanProbeError::Unavailable(_) => Self::TemporarilyBusy,
        }
    }

    /// Fixed category for a finite pairing failure kind.
    ///
    /// Only the enum variant is read; the human-readable message is never
    /// consulted, so rewriting the display text cannot move the category.
    /// Kinds that carry no finer structural source stay `internal_error`
    /// instead of guessing a network or retry policy: `Transport` also covers
    /// persisted `PairingError::Transport` text, and an unclassified failure
    /// must not claim to be a connectivity problem.
    pub const fn from_pairing_failure_kind(kind: PairingFailureKind) -> Self {
        match kind {
            PairingFailureKind::ProtocolIncompatible => Self::ProtocolIncompatible,
            PairingFailureKind::InvalidArgument => Self::InvalidArgument,
            PairingFailureKind::IdentityMismatch => Self::PairingIdentityMismatch,
            PairingFailureKind::WindowClosed => Self::PairingWindowClosed,
            PairingFailureKind::TimedOut => Self::PairingTimedOut,
            PairingFailureKind::ConnectionClosed => Self::PairingConnectionClosed,
            PairingFailureKind::Busy => Self::PairingBusy,
            PairingFailureKind::Cancelled => Self::PairingCancelled,
            PairingFailureKind::InvalidAdvertisement
            | PairingFailureKind::Transport
            | PairingFailureKind::Unknown => Self::InternalError,
        }
    }
}

/// Coarse, non-sensitive context for localizing an error. These values never
/// contain clipboard data, file paths, peer identities, keys, or tokens.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StableErrorDetailClass {
    Request,
    Resource,
    Contention,
    Storage,
    Authorization,
    Protocol,
    Internal,
}

/// Versioned error returned to clients that explicitly opt in to the stable
/// local contract. The legacy message is used only for classification and is
/// never copied into this envelope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, schemars::JsonSchema)]
pub struct StableErrorEnvelope {
    #[schemars(range(min = 1, max = 1))]
    pub schema_version: u32,
    pub code: StableErrorCode,
    pub retryable: bool,
    pub message_key: String,
    pub detail_class: StableErrorDetailClass,
}

impl<'de> Deserialize<'de> for StableErrorEnvelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct WireEnvelope {
            schema_version: u32,
            code: String,
            retryable: bool,
            message_key: String,
            detail_class: String,
        }

        let wire = WireEnvelope::deserialize(deserializer)?;
        if wire.schema_version != STABLE_ERROR_SCHEMA_VERSION {
            return Err(D::Error::custom("unsupported stable error schema version"));
        }
        let code = match wire.code.as_str() {
            "invalid_argument" => StableErrorCode::InvalidArgument,
            "not_found" => StableErrorCode::NotFound,
            "temporarily_busy" => StableErrorCode::TemporarilyBusy,
            "storage_unavailable" => StableErrorCode::StorageUnavailable,
            "unauthorized" => StableErrorCode::Unauthorized,
            "protocol_incompatible" => StableErrorCode::ProtocolIncompatible,
            "publish_partial" => StableErrorCode::PublishPartial,
            "publish_unknown" => StableErrorCode::PublishUnknown,
            "publish_superseded" => StableErrorCode::PublishSuperseded,
            "native_only" => StableErrorCode::NativeOnly,
            "originals_incomplete" => StableErrorCode::OriginalsIncomplete,
            "resources_incomplete" => StableErrorCode::ResourcesIncomplete,
            "no_single_image" => StableErrorCode::NoSingleImage,
            "format_unavailable" => StableErrorCode::FormatUnavailable,
            "unsupported_format" => StableErrorCode::UnsupportedFormat,
            "pairing_identity_mismatch" => StableErrorCode::PairingIdentityMismatch,
            "pairing_window_closed" => StableErrorCode::PairingWindowClosed,
            "pairing_timed_out" => StableErrorCode::PairingTimedOut,
            "pairing_connection_closed" => StableErrorCode::PairingConnectionClosed,
            "pairing_busy" => StableErrorCode::PairingBusy,
            "pairing_cancelled" => StableErrorCode::PairingCancelled,
            "internal_error" => StableErrorCode::InternalError,
            _ => return Ok(Self::new(StableErrorCode::InternalError)),
        };
        let _ = (wire.retryable, wire.message_key, wire.detail_class);
        Ok(Self::new(code))
    }
}

impl StableErrorEnvelope {
    pub fn new(code: StableErrorCode) -> Self {
        let (retryable, message_key, detail_class) = match code {
            StableErrorCode::InvalidArgument => (
                false,
                "error.invalid_argument",
                StableErrorDetailClass::Request,
            ),
            StableErrorCode::NotFound => {
                (false, "error.not_found", StableErrorDetailClass::Resource)
            }
            StableErrorCode::TemporarilyBusy => (
                true,
                "error.temporarily_busy",
                StableErrorDetailClass::Contention,
            ),
            StableErrorCode::StorageUnavailable => (
                true,
                "error.storage_unavailable",
                StableErrorDetailClass::Storage,
            ),
            StableErrorCode::Unauthorized => (
                false,
                "error.unauthorized",
                StableErrorDetailClass::Authorization,
            ),
            StableErrorCode::ProtocolIncompatible => (
                false,
                "error.protocol_incompatible",
                StableErrorDetailClass::Protocol,
            ),
            StableErrorCode::PublishPartial => (
                true,
                "history.restore.code.publish_partial",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::PublishUnknown => (
                true,
                "history.restore.code.publish_unknown",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::PublishSuperseded => (
                false,
                "history.restore.code.publish_superseded",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::NativeOnly => (
                false,
                "history.restore.code.native_only",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::OriginalsIncomplete => (
                false,
                "history.restore.code.originals_incomplete",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::ResourcesIncomplete => (
                false,
                "history.restore.code.resources_incomplete",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::NoSingleImage => (
                false,
                "history.restore.code.no_single_image",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::FormatUnavailable => (
                false,
                "history.restore.code.format_unavailable",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::UnsupportedFormat => (
                false,
                "history.restore.code.unsupported_format",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::PairingIdentityMismatch => (
                false,
                "error.pairing_identity_mismatch",
                StableErrorDetailClass::Authorization,
            ),
            StableErrorCode::PairingWindowClosed => (
                false,
                "error.pairing_window_closed",
                StableErrorDetailClass::Resource,
            ),
            StableErrorCode::PairingTimedOut => (
                false,
                "error.pairing_timed_out",
                StableErrorDetailClass::Contention,
            ),
            StableErrorCode::PairingConnectionClosed => (
                false,
                "error.pairing_connection_closed",
                StableErrorDetailClass::Protocol,
            ),
            StableErrorCode::PairingBusy => (
                false,
                "error.pairing_busy",
                StableErrorDetailClass::Contention,
            ),
            StableErrorCode::PairingCancelled => (
                false,
                "error.pairing_cancelled",
                StableErrorDetailClass::Request,
            ),
            StableErrorCode::InternalError => {
                (false, "error.internal", StableErrorDetailClass::Internal)
            }
        };
        Self {
            schema_version: STABLE_ERROR_SCHEMA_VERSION,
            code,
            retryable,
            message_key: message_key.to_string(),
            detail_class,
        }
    }

    /// Fixed envelope for a typed pairing failure. The failure's display text
    /// is discarded: it can carry a peer address, a private path or a token,
    /// and it must not be able to change the fixed category either.
    pub fn from_pairing_failure(failure: &PairingFailure) -> Self {
        Self::new(StableErrorCode::from_pairing_failure_kind(failure.kind()))
    }

    /// Compatibility classifier used while platform adapters are migrated
    /// from text errors to typed sources. Matching affects only the stable
    /// category; the original message is intentionally discarded.
    pub fn from_legacy_message(command: &str, message: &str) -> Self {
        let message = message.trim().to_ascii_lowercase();
        // Restore outcomes are fixed machine codes. Preserve their identity
        // so clients can offer an explicit retry without replaying the write.
        let restore_code = match message.as_str() {
            "publish_partial" => Some(StableErrorCode::PublishPartial),
            "publish_unknown" => Some(StableErrorCode::PublishUnknown),
            "publish_superseded" => Some(StableErrorCode::PublishSuperseded),
            "native_only" => Some(StableErrorCode::NativeOnly),
            "originals_incomplete" => Some(StableErrorCode::OriginalsIncomplete),
            "resources_incomplete" => Some(StableErrorCode::ResourcesIncomplete),
            "no_single_image" => Some(StableErrorCode::NoSingleImage),
            "format_unavailable" => Some(StableErrorCode::FormatUnavailable),
            "unsupported_format" => Some(StableErrorCode::UnsupportedFormat),
            _ => None,
        };
        if let Some(code) = restore_code {
            return Self::new(code);
        }
        let starts_with_any =
            |prefixes: &[&str]| prefixes.iter().any(|prefix| message.starts_with(prefix));
        // Only recognize fixed route messages or unambiguous leading error
        // categories. A private path or database detail containing words such
        // as "missing" must never turn a storage failure into a request error.
        let code = if matches!(
            message.as_str(),
            "content analysis busy" | "content analysis is stale" | "history image is stale"
        ) {
            StableErrorCode::TemporarilyBusy
        } else if message == "unauthorized" || message.starts_with("unauthorized:") {
            StableErrorCode::Unauthorized
        } else if starts_with_any(&[
            "incompatible protocol",
            "incompatible tailsync protocol:",
            "pairing handshake failed: incompatible tailsync protocol:",
            "protocol incompatible",
            "unsupported version",
            "requires v4",
        ]) {
            StableErrorCode::ProtocolIncompatible
        } else if starts_with_any(&[
            "database locked",
            "database busy",
            "temporarily busy",
            "would block",
            "timed out",
            "timeout",
        ]) {
            StableErrorCode::TemporarilyBusy
        } else if starts_with_any(&[
            "database ",
            "sqlite ",
            "disk ",
            "storage ",
            "quota ",
            "no space",
            "read-only ",
        ]) {
            StableErrorCode::StorageUnavailable
        } else if message == "entry not found"
            || message == "batch not found"
            || message.starts_with("unknown command:")
        {
            StableErrorCode::NotFound
        } else if matches!(
            message.as_str(),
            "missing id"
                | "missing batch_id"
                | "missing peer address"
                | "missing invite_link"
                | "missing fields"
                | "missing settings"
                | "missing connection_mode"
                | "invalid connection_mode"
                | "missing parent"
                | "missing path"
                | "missing hostname"
                | "missing address"
                | "missing time"
                | "missing type"
                | "missing description"
                | "missing total_size"
                | "missing import_id"
                | "missing import_offset"
                | "missing chunk_b64"
                | "missing expected digest"
                | "missing theme id"
                | "missing theme_id or storage_handle"
                | "missing theme digest"
                | "missing asset slot"
                | "missing digest"
                | "invalid request_id"
                | "invalid hostname"
                | "invalid import timestamp"
                | "unknown type"
        ) || message.starts_with("invalid request json:")
            || message.starts_with("unsupported history collection:")
        {
            StableErrorCode::InvalidArgument
        } else if command == "change_storage_location" {
            // Every remaining route failure is a typed storage-migration
            // failure. OS messages such as "File exists (os error 17)" do
            // not carry a stable prefix, so classify by the command boundary.
            StableErrorCode::StorageUnavailable
        } else {
            StableErrorCode::InternalError
        };
        Self::new(code)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, schemars::JsonSchema)]
pub struct LocalCapabilities {
    #[schemars(range(min = 2, max = 2))]
    pub schema_version: u32,
    #[schemars(range(min = 4, max = 5))]
    pub wire_version: u32,
    pub platform: String,
    #[schemars(range(min = 67108864, max = 67108864))]
    pub max_preview_bytes: u64,
    pub supports_binary_preview: bool,
    pub supports_runtime_snapshot: bool,
    pub supports_stable_errors: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1))]
    pub history_display_version: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 1))]
    pub document_preview_version: Option<u16>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct DaemonStatus {
    pub tcp_server_healthy: bool,
    pub clipboard_monitor_healthy: bool,
    pub clipboard_monitor_failures: u64,
    pub active_routes: std::collections::HashMap<String, tailsync_core::peer::types::ActiveRoute>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct MacRuntimeSnapshot {
    pub revision: u64,
    pub history_version: u64,
    pub progress: Option<FileProgress>,
    pub storage: tailsync_core::db::StorageStatus,
    pub sync_enabled: bool,
    pub status: DaemonStatus,
    pub notifications: Vec<RuntimeNotification>,
    /// Oldest notification id still readable. A client whose cursor is below
    /// `notification_earliest_available_id - 1` has missed events that can no longer
    /// be read and must re-read a full snapshot instead of trusting its cursor.
    pub notification_earliest_available_id: u64,
    /// How many notifications were evicted from the bounded buffer since this daemon
    /// started, for diagnostics and trend.
    pub notification_dropped_total: u64,
    /// Identifies this daemon process. A changed value means the daemon restarted, so
    /// any cursor the client kept refers to a previous instance.
    pub service_instance: u64,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct WindowsRuntimeSnapshot {
    pub revision: u64,
    pub history_version: u64,
    pub progress: Option<FileProgress>,
    pub sync_warning: Option<tailsync_core::sync_warning::SyncWarning>,
    pub notifications: Vec<RuntimeNotification>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct PeerSnapshot {
    #[serde(flatten)]
    pub peer: tailsync_core::peer::types::PeerInfo,
    pub routes: Vec<tailsync_core::peer::types::PeerRouteSnapshot>,
    pub protocol_error: Option<String>,
    pub required_protocol_version: Option<u8>,
}

impl PeerSnapshot {
    pub fn new(
        peer: tailsync_core::peer::types::PeerInfo,
        paired_endpoint: Option<&String>,
        protocol_error: Option<String>,
        version: u8,
    ) -> Self {
        use tailsync_core::peer::types::{PeerRouteSnapshot, PeerStatus};
        let routes = peer
            .candidates
            .iter()
            .map(|candidate| {
                let connected = peer.current_address.as_deref() == Some(&candidate.address)
                    && peer.current_interface == Some(candidate.interface);
                PeerRouteSnapshot {
                    interface: candidate.interface,
                    address: candidate.address.clone(),
                    status: if connected {
                        PeerStatus::Connected
                    } else {
                        candidate.status
                    },
                    online: candidate.online,
                    connected,
                    latency_ms: candidate.latency,
                    pairing_endpoint: paired_endpoint == Some(&candidate.address),
                    rtt_capable: candidate.rtt_capable,
                }
            })
            .collect();
        Self {
            peer,
            routes,
            required_protocol_version: protocol_error.as_ref().map(|_| version),
            protocol_error,
        }
    }
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct LocalDeviceSnapshot {
    pub hostname: String,
    pub tailscale_ip: String,
    pub routes: Vec<tailsync_core::peer::types::PeerRouteSnapshot>,
    pub connection_mode: String,
    pub public_key: String,
    pub fingerprint: String,
    pub iroh_endpoint_id: Option<String>,
}

#[derive(Serialize, schemars::JsonSchema)]
pub struct PeersResponse {
    #[serde(rename = "self")]
    pub local: LocalDeviceSnapshot,
    pub peers: Vec<PeerSnapshot>,
    pub paired_peer_endpoints: std::collections::HashMap<String, String>,
    pub discovery_error: Option<String>,
}

impl LocalCapabilities {
    pub fn current(
        platform: impl Into<String>,
        wire_version: u8,
        supports_binary_preview: bool,
        supports_runtime_snapshot: bool,
    ) -> Self {
        Self {
            schema_version: LOCAL_CONTRACT_SCHEMA_VERSION,
            wire_version: u32::from(wire_version),
            platform: platform.into(),
            max_preview_bytes: LOCAL_PREVIEW_MAX_BYTES,
            supports_binary_preview,
            supports_runtime_snapshot,
            supports_stable_errors: false,
            history_display_version: Some(1),
            document_preview_version: supports_binary_preview.then_some(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnail_contention_and_changed_snapshot_keep_the_fixed_retry_policy() {
        for message in [
            "content analysis busy",
            "content analysis is stale",
            "history image is stale",
        ] {
            let error = StableErrorEnvelope::from_legacy_message("get_image_data", message);
            assert_eq!(error.code, StableErrorCode::TemporarilyBusy);
            assert!(error.retryable);
            assert_eq!(error.message_key, "error.temporarily_busy");
            assert_eq!(
                StableErrorEnvelope::from_legacy_message(
                    "get_image_data",
                    &format!("{message} /private/path")
                )
                .code,
                StableErrorCode::InternalError
            );
        }
    }

    #[test]
    fn current_capabilities_are_stable_and_json_safe() {
        let capabilities = LocalCapabilities::current("macos", 5, true, true);
        assert_eq!(capabilities.schema_version, LOCAL_CONTRACT_SCHEMA_VERSION);
        assert_eq!(capabilities.wire_version, 5);
        assert_eq!(capabilities.max_preview_bytes, 64 * 1024 * 1024);
        assert!(!capabilities.supports_stable_errors);
        let round_trip = serde_json::from_value::<LocalCapabilities>(
            serde_json::to_value(&capabilities).expect("serialize capabilities"),
        )
        .expect("decode capabilities");
        assert_eq!(round_trip, capabilities);
    }

    #[test]
    fn stable_errors_have_fixed_policy_and_discard_legacy_details() {
        let envelope = StableErrorEnvelope::from_legacy_message(
            "change_storage_location",
            r#"database failed at C:\Users\private\history.db with token secret"#,
        );
        assert_eq!(envelope.schema_version, STABLE_ERROR_SCHEMA_VERSION);
        assert_eq!(envelope.code, StableErrorCode::StorageUnavailable);
        assert!(envelope.retryable);
        let serialized = serde_json::to_string(&envelope).expect("serialize stable error");
        assert!(!serialized.contains("Users"));
        assert!(!serialized.contains("private"));
        assert!(!serialized.contains("secret"));
    }

    #[test]
    fn manual_lan_probe_errors_have_structural_categories() {
        use tailsync_core::peer::lan_hints::ManualLanProbeError;
        let cases = [
            (
                ManualLanProbeError::InvalidArgument("invalid".into()),
                StableErrorCode::InvalidArgument,
            ),
            (
                ManualLanProbeError::NoResponse("192.168.1.10".parse().unwrap()),
                StableErrorCode::NotFound,
            ),
            (
                ManualLanProbeError::Unavailable("socket unavailable".into()),
                StableErrorCode::TemporarilyBusy,
            ),
        ];
        for (error, code) in cases {
            assert_eq!(StableErrorCode::from_manual_lan_probe(&error), code);
        }
    }

    #[test]
    fn unknown_stable_error_codes_fail_closed_to_internal_error() {
        let decoded: StableErrorEnvelope = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "code": "future_error",
            "retryable": true,
            "message_key": "future.key",
            "detail_class": "future_detail"
        }))
        .expect("unknown code remains decodable");
        assert_eq!(decoded.code, StableErrorCode::InternalError);
        assert!(!decoded.retryable);
        assert_eq!(decoded.message_key, "error.internal");
        assert_eq!(decoded.detail_class, StableErrorDetailClass::Internal);
    }

    #[test]
    fn known_stable_error_codes_use_fixed_policy() {
        let decoded: StableErrorEnvelope = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "code": "unauthorized",
            "retryable": true,
            "message_key": "untrusted.message",
            "detail_class": "future_detail"
        }))
        .expect("known code remains decodable");
        assert_eq!(
            decoded,
            StableErrorEnvelope::new(StableErrorCode::Unauthorized)
        );
    }

    #[test]
    fn stable_error_classifier_covers_public_categories() {
        let cases = [
            ("cmd", "missing id", StableErrorCode::InvalidArgument),
            (
                "get_history",
                "unsupported history collection: bogus",
                StableErrorCode::InvalidArgument,
            ),
            (
                "change_storage_location",
                "File exists (os error 17)",
                StableErrorCode::StorageUnavailable,
            ),
            (
                "change_storage_location",
                "missing parent",
                StableErrorCode::InvalidArgument,
            ),
            (
                "change_storage_location",
                "Timed out waiting for active file transfers to finish",
                StableErrorCode::TemporarilyBusy,
            ),
            (
                "start_pairing",
                "Pairing handshake failed: Incompatible TailSync protocol: peer uses v2",
                StableErrorCode::ProtocolIncompatible,
            ),
            ("cmd", "entry not found", StableErrorCode::NotFound),
            ("cmd", "database locked", StableErrorCode::TemporarilyBusy),
            (
                "get_history",
                "database unavailable",
                StableErrorCode::StorageUnavailable,
            ),
            ("cmd", "unauthorized", StableErrorCode::Unauthorized),
            (
                "cmd",
                "incompatible protocol version",
                StableErrorCode::ProtocolIncompatible,
            ),
            ("cmd", "unexpected failure", StableErrorCode::InternalError),
        ];
        for (command, message, expected) in cases {
            assert_eq!(
                StableErrorEnvelope::from_legacy_message(command, message).code,
                expected
            );
        }
    }

    #[test]
    fn legacy_classifier_does_not_infer_codes_from_private_details() {
        let storage = StableErrorEnvelope::from_legacy_message(
            "get_history",
            "database missing table at C:\\private\\history.db",
        );
        assert_eq!(storage.code, StableErrorCode::StorageUnavailable);
        let unknown = StableErrorEnvelope::from_legacy_message(
            "get_history",
            "Could not open C:\\private\\not found\\history.db",
        );
        assert_eq!(unknown.code, StableErrorCode::InternalError);
        let bad_request =
            StableErrorEnvelope::from_legacy_message("change_storage_location", "missing parent");
        assert_eq!(bad_request.code, StableErrorCode::InvalidArgument);
    }

    #[test]
    fn every_pairing_kind_maps_to_a_fixed_code_that_ignores_its_display_text() {
        use tailsync_core::pairing::{PairingFailure, PairingFailureKind};

        let cases = [
            (
                PairingFailureKind::ProtocolIncompatible,
                StableErrorCode::ProtocolIncompatible,
            ),
            (
                PairingFailureKind::InvalidArgument,
                StableErrorCode::InvalidArgument,
            ),
            (
                PairingFailureKind::IdentityMismatch,
                StableErrorCode::PairingIdentityMismatch,
            ),
            (
                PairingFailureKind::WindowClosed,
                StableErrorCode::PairingWindowClosed,
            ),
            (
                PairingFailureKind::TimedOut,
                StableErrorCode::PairingTimedOut,
            ),
            (
                PairingFailureKind::ConnectionClosed,
                StableErrorCode::PairingConnectionClosed,
            ),
            (PairingFailureKind::Busy, StableErrorCode::PairingBusy),
            (
                PairingFailureKind::Cancelled,
                StableErrorCode::PairingCancelled,
            ),
            // Kinds without a finer structural source stay conservative: the
            // text of a persisted transport failure must not be promoted into
            // a "network failed" claim.
            (
                PairingFailureKind::InvalidAdvertisement,
                StableErrorCode::InternalError,
            ),
            (
                PairingFailureKind::Transport,
                StableErrorCode::InternalError,
            ),
            (PairingFailureKind::Unknown, StableErrorCode::InternalError),
        ];
        for (kind, expected) in cases {
            // A deliberately contradictory message that also carries a private
            // path and a token: neither the category nor the envelope may move.
            let failure = PairingFailure::new(
                kind,
                "database locked at /private/peer; token=secret; not found",
            );
            let envelope = StableErrorEnvelope::from_pairing_failure(&failure);
            assert_eq!(envelope.code, expected, "{kind:?}");
            assert_eq!(envelope.schema_version, STABLE_ERROR_SCHEMA_VERSION);
            let serialized = serde_json::to_string(&envelope).expect("serialize envelope");
            assert!(!serialized.contains("private"), "{kind:?}");
            assert!(!serialized.contains("secret"), "{kind:?}");
            assert!(!serialized.contains("database"), "{kind:?}");
            assert!(!serialized.contains("token"), "{kind:?}");
            assert!(!serialized.contains("not found"), "{kind:?}");
        }
    }

    #[test]
    fn pairing_codes_are_never_retryable_and_survive_the_wire() {
        use tailsync_core::pairing::{PairingFailure, PairingFailureKind};

        for kind in [
            PairingFailureKind::IdentityMismatch,
            PairingFailureKind::WindowClosed,
            PairingFailureKind::TimedOut,
            PairingFailureKind::ConnectionClosed,
            PairingFailureKind::Busy,
            PairingFailureKind::Cancelled,
        ] {
            let envelope =
                StableErrorEnvelope::from_pairing_failure(&PairingFailure::new(kind, "x"));
            assert!(!envelope.retryable, "{kind:?}");
            let encoded = serde_json::to_value(&envelope).expect("serialize envelope");
            let decoded: StableErrorEnvelope =
                serde_json::from_value(encoded).expect("pairing code stays decodable");
            assert_eq!(decoded, envelope, "{kind:?}");
        }

        // A peer-supplied envelope must not be able to move the fixed policy of
        // a pairing code either: the wire `retryable`/`message_key`/
        // `detail_class` are ignored, exactly as for the frozen codes.
        let hostile: StableErrorEnvelope = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "code": "pairing_window_closed",
            "retryable": true,
            "message_key": "untrusted.message",
            "detail_class": "future_detail"
        }))
        .expect("pairing code stays decodable");
        assert_eq!(
            hostile,
            StableErrorEnvelope::new(StableErrorCode::PairingWindowClosed)
        );
        assert!(!hostile.retryable);
    }
}

#[derive(Clone, Serialize, schemars::JsonSchema)]
pub struct FileProgress {
    pub batch_id: String,
    pub name: String,
    pub sent: u64,
    pub total: u64,
    pub active: bool,
    #[schemars(extend("enum" = ["sending", "receiving"]))]
    pub direction: String,
    pub device: String,
    pub completed_files: usize,
    pub total_files: usize,
    pub speed_bytes_per_second: u64,
    pub status: String,
    pub can_stop: bool,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, schemars::JsonSchema)]
pub struct RuntimeNotification {
    pub id: u64,
    pub level: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arrival: Option<tailsync_core::notifications::ClipboardArrival>,
}
