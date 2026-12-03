use ring::hkdf::{Salt, HKDF_SHA256};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::{mpsc, watch, Mutex};
use tokio::time::Instant;

use crate::crypto::Settings;
use crate::identity::DeviceIdentity;
use crate::protocol::{Command, Frame};
use crate::secure::SecureConnection;

const PAIRING_CODE_CONTEXT: &[u8] = b"tailsync pairing verification code v1";
const X25519_PUBLIC_KEY_LENGTH: usize = 32;
const DEFAULT_PAIRING_WINDOW: Duration = Duration::from_secs(120);
const DEFAULT_MAX_FAILURES: u8 = 5;
const PAIRING_SESSION_TIMEOUT: Duration = Duration::from_secs(30);
const PAIRING_FINALIZE_TIMEOUT: Duration = Duration::from_secs(5);

/// Pairing state-machine errors (T351 migration). The `Display` strings are
/// part of the observable wire contract — Swift localizes by substring
/// (ApiClient.swift `pairingErrorDescription`) — and must stay stable.
#[derive(Debug, Error)]
pub enum PairingError {
    #[error("Pairing window is closed")]
    WindowClosed,
    #[error("Another pairing is already in progress")]
    AlreadyInProgress,
    #[error("Pairing connection was superseded by glare arbitration")]
    GlareSuperseded,
    #[error("Cannot pair this device with itself")]
    SelfPairing,
    #[error("Invalid pairing interface")]
    InvalidInterface,
    #[error("Pairing is unavailable in the selected connection mode")]
    ModeDisallowed,
    #[error("No pairing verification is awaiting confirmation")]
    NoVerification,
    #[error("Pairing session is no longer active")]
    SessionInactive,
    #[error("Pairing session was closed before confirmation")]
    SessionClosed,
    #[error("{0}")]
    Verification(&'static str),
    #[error("{0}")]
    Transport(String),
}

struct VerificationCodeLength;

impl ring::hkdf::KeyType for VerificationCodeLength {
    fn len(&self) -> usize {
        8
    }
}

pub fn derive_verification_code(
    handshake_hash: &[u8],
    local_public_key: &[u8],
    remote_public_key: &[u8],
) -> Result<String, &'static str> {
    if handshake_hash.is_empty() {
        return Err("Noise handshake hash is empty");
    }
    if local_public_key.len() != X25519_PUBLIC_KEY_LENGTH
        || remote_public_key.len() != X25519_PUBLIC_KEY_LENGTH
    {
        return Err("Pairing identity keys must be 32-byte X25519 public keys");
    }

    let (first_key, second_key) = if local_public_key <= remote_public_key {
        (local_public_key, remote_public_key)
    } else {
        (remote_public_key, local_public_key)
    };
    let salt = Salt::new(HKDF_SHA256, PAIRING_CODE_CONTEXT);
    let pseudo_random_key = salt.extract(handshake_hash);
    let info = [PAIRING_CODE_CONTEXT, first_key, second_key];
    let output_key_material = pseudo_random_key
        .expand(&info, VerificationCodeLength)
        .map_err(|_| "Failed to derive pairing verification code")?;
    let mut output = [0u8; 8];
    output_key_material
        .fill(&mut output)
        .map_err(|_| "Failed to fill pairing verification code")?;

    Ok(format!("{:06}", u64::from_be_bytes(output) % 1_000_000))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PairingPhase {
    Disabled,
    Waiting,
    Handshaking,
    Verification,
    WaitingForPeer,
    Finalizing,
    Paired,
    Cancelled,
    TimedOut,
    Locked,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct PairingPeerStatus {
    pub hostname: String,
    pub address: String,
    pub fingerprint: String,
    pub verification_code: String,
    pub local_confirmed: bool,
    pub remote_confirmed: bool,
    /// Monotonic identifier of the active pairing session displayed to the
    /// user. Omitted when absent so older shells still decode cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct PendingPairingSummary {
    pub hostname: String,
    pub address: String,
    pub interface: String,
    pub fingerprint: String,
    pub locally_trusted: bool,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct PairingStatus {
    pub pairing_enabled: bool,
    pub phase: PairingPhase,
    pub expires_at: Option<u64>,
    pub remaining_seconds: u64,
    pub failed_attempts: u8,
    pub max_failures: u8,
    pub peer: Option<PairingPeerStatus>,
    pub error: Option<String>,
    /// Finite classification of the failure that produced `error`, when the
    /// producer knew one. Omitted entirely when there is no classification, so
    /// an older shell model that never heard of the field still decodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<PairingFailureKind>,
    pub pending: Vec<PendingPairingSummary>,
    pub pending_store_unavailable: bool,
}

#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingDirection {
    Inbound,
    Outbound,
}

#[doc(hidden)]
pub struct PendingPairing {
    pub connection: SecureConnection,
    pub hostname: String,
    pub remote_public_key: Vec<u8>,
    pub handshake_hash: Vec<u8>,
    pub address: String,
    pub interface: String,
    pub remote_invite: Option<InviteClaim>,
    pub direction: PairingDirection,
}

enum PairingAction {
    Confirm,
    Cancel,
}

pub struct ManualPairingAttempt {
    serial: u64,
    ended: watch::Receiver<Option<PairingFailure>>,
}

impl ManualPairingAttempt {
    pub async fn ended(&mut self) -> Option<PairingFailure> {
        if self.ended.borrow().is_some() {
            return self.ended.borrow().clone();
        }
        let _ = self.ended.changed().await;
        self.ended.borrow().clone()
    }
}

struct ManualPairingState {
    serial: u64,
    client_id: Option<String>,
    owns_window: bool,
    installed_session: Option<u64>,
    _lifetime: watch::Sender<Option<PairingFailure>>,
}

struct PairingState {
    enabled: bool,
    phase: PairingPhase,
    deadline: Option<Instant>,
    expires_at: Option<u64>,
    failed_attempts: u8,
    peer: Option<PairingPeerStatus>,
    error: Option<String>,
    /// Same-source classification of `error`. `None` means either the producer
    /// had no structural source or the current state has no failure.
    failure_kind: Option<PairingFailureKind>,
    generation: u64,
    session_id: u64,
    verification_deadline: Option<Instant>,
    control: Option<mpsc::Sender<PairingAction>>,
    session_direction: Option<PairingDirection>,
    manual: Option<ManualPairingState>,
    cancelled_manual_ids: std::collections::VecDeque<String>,
}

pub struct PairingManager {
    state: Mutex<PairingState>,
    settings: Arc<Mutex<Settings>>,
    identity: Arc<DeviceIdentity>,
    window_signal: watch::Sender<bool>,
    window_duration: Duration,
    max_failures: u8,
    persist_trust: bool,
    /// Pairings this device confirmed but has not yet seen the peer persist.
    /// Held across restarts in production, in memory only when `persist_trust`
    /// is off so a test never writes to the real data directory.
    pending: Mutex<PendingTrustStore>,
    /// Test-only seam. Promotion parks here between its session check and its
    /// settings write, so a test can prove that nothing else — in particular a
    /// cancellation — can complete inside that window.
    #[cfg(test)]
    promotion_gate: Mutex<Option<Arc<PromotionGate>>>,
}

#[cfg(test)]
pub(crate) struct PromotionGate {
    pub entered: tokio::sync::Notify,
    pub release: tokio::sync::Notify,
}

mod commit;
mod failure;
pub mod invite;
mod manager;
mod pending;

pub use failure::{PairingFailure, PairingFailureKind};

pub use invite::{
    InviteClaim, InviteError, InviteHello, RemoteInviteState, RemoteInviteStatus,
    RemotePairingInvite, RemotePairingInviteManager, DEFAULT_INVITE_TTL,
};
pub use pending::{
    store_path as pending_trust_store_path, PendingTrustPhase, PendingTrustRecord,
    PendingTrustStore,
};

/// Installs an inbound pairing session for an accepted connection (T110
/// migration). When `pairing` is absent (Iroh transport cannot pair), an
/// error frame is written to the stream and the call succeeds so the
/// connection winds down normally.
pub async fn install_pairing_session(
    pairing: Option<&Arc<PairingManager>>,
    stream: SecureConnection,
    hostname: String,
    remote_public_key: Vec<u8>,
    handshake_hash: Vec<u8>,
    address: String,
    interface: String,
) -> Result<(), PairingError> {
    install_pairing_session_with_invite(
        pairing,
        stream,
        hostname,
        remote_public_key,
        handshake_hash,
        address,
        interface,
        None,
    )
    .await
}

/// Installs a pairing session that was authorized by a one-time remote invite.
/// The claim is committed only after both peers have persisted trust; dropping
/// it on any earlier path releases the invite for a retry.
#[allow(clippy::too_many_arguments)]
pub async fn install_pairing_session_with_invite(
    pairing: Option<&Arc<PairingManager>>,
    mut stream: SecureConnection,
    hostname: String,
    remote_public_key: Vec<u8>,
    handshake_hash: Vec<u8>,
    address: String,
    interface: String,
    remote_invite: Option<InviteClaim>,
) -> Result<(), PairingError> {
    let Some(pairing) = pairing else {
        crate::secure::write_error(&mut stream, "Pairing over Iroh is not supported")
            .await
            .map_err(|error| PairingError::Transport(error.to_string()))?;
        return Ok(());
    };
    crate::secure::write_ready(&mut stream)
        .await
        .map_err(|error| PairingError::Transport(error.to_string()))?;
    pairing
        .install_session(PendingPairing {
            connection: stream,
            hostname,
            remote_public_key,
            handshake_hash,
            address,
            interface,
            remote_invite,
            direction: PairingDirection::Inbound,
        })
        .await
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_commit;
#[cfg(test)]
mod tests_pending;
