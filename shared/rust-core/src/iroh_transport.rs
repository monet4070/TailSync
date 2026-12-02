use std::collections::VecDeque;
use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use iroh::endpoint::{
    presets, ConnectError, ConnectWithOptsError, Connection, RecvStream, SendStream,
};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Mutex, Notify};

use crate::db;
use crate::identity::{
    persist_protected_bytes_create_only, read_protected_bytes, CreateOutcome, IdentityError,
};
use crate::peer::types::{ConnectionInterface, ConnectionMode};

mod recovery;

pub const ALPN: &[u8] = b"tailsync/4";
pub const RTT_ALPN: &[u8] = b"tailsync/4/rtt";
pub const INVITE_ALPN: &[u8] = b"tailsync/4/invite";
const SECRET_KEY_SIZE: usize = 32;
const MAX_RTT_CAPABLE_ENDPOINTS: usize = 1024;
static IDENTITY_RECOVERY_LOCK: OnceLock<StdMutex<()>> = OnceLock::new();

type ShutdownFuture = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

enum ShutdownState {
    Open,
    Waiting(ShutdownFuture),
    Complete,
    Failed(String),
}

pub fn canonical_endpoint_id(value: &str) -> Result<String, String> {
    EndpointId::from_str(value.trim())
        .map(|endpoint_id| endpoint_id.to_string())
        .map_err(|error| format!("Invalid Iroh endpoint ID: {error}"))
}

pub fn persistent_endpoint_id() -> Result<String, String> {
    load_or_recover_secret_key(&identity_path())
        .map(|secret_key| secret_key.public().to_string())
        .map_err(|error| format!("Could not load Iroh identity: {error}"))
}

#[derive(Clone, Debug)]
pub struct IrohEndpoint {
    endpoint: Endpoint,
    activity: Arc<StdMutex<recovery::EndpointActivity>>,
}

#[derive(Default)]
struct EndpointState {
    endpoint: Option<IrohEndpoint>,
    generation: u64,
    recovery: recovery::RecoveryPolicy,
}

/// Owns the process-local lifecycle state for the long-lived Iroh endpoint.
///
/// Endpoint binding, generation invalidation, the local endpoint-id cache, and
/// RTT capability observations are transport rules rather than platform UI or
/// daemon wiring. Keeping them here makes the macOS and Windows adapters share
/// one lifecycle state machine while still letting each adapter run its own
/// inbound connection loop.
pub struct IrohEndpointRegistry {
    state: Mutex<EndpointState>,
    local_endpoint_id: StdMutex<Option<String>>,
    rtt_capable_endpoints: StdMutex<VecDeque<String>>,
    mode_changed: Notify,
    health_requested: Notify,
}

impl Default for IrohEndpointRegistry {
    fn default() -> Self {
        Self {
            state: Mutex::new(EndpointState::default()),
            local_endpoint_id: StdMutex::new(None),
            rtt_capable_endpoints: StdMutex::new(VecDeque::new()),
            mode_changed: Notify::new(),
            health_requested: Notify::new(),
        }
    }
}

impl IrohEndpointRegistry {
    pub fn mode_changed(&self) -> &Notify {
        &self.mode_changed
    }

    pub fn remember_rtt_capability(&self, endpoint_id: &str) {
        let Ok(endpoint_id) = canonical_endpoint_id(endpoint_id) else {
            return;
        };
        let mut endpoints = self
            .rtt_capable_endpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(index) = endpoints.iter().position(|known| known == &endpoint_id) {
            endpoints.remove(index);
        } else if endpoints.len() == MAX_RTT_CAPABLE_ENDPOINTS {
            endpoints.pop_front();
        }
        endpoints.push_back(endpoint_id);
    }

    pub fn supports_rtt(&self, endpoint_id: &str) -> bool {
        let Ok(endpoint_id) = canonical_endpoint_id(endpoint_id) else {
            return false;
        };
        self.rtt_capable_endpoints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(&endpoint_id)
    }

    pub fn local_endpoint_id(&self) -> Option<String> {
        let cached = self
            .local_endpoint_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if cached.is_some() {
            return cached;
        }
        match persistent_endpoint_id() {
            Ok(endpoint_id) => {
                *self
                    .local_endpoint_id
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(endpoint_id.clone());
                Some(endpoint_id)
            }
            Err(error) => {
                log::warn!("Could not load local Iroh endpoint ID: {error}");
                None
            }
        }
    }

    pub async fn ensure_endpoint(&self) -> Result<(IrohEndpoint, u64), String> {
        let mut state = self.state.lock().await;
        if let Some(endpoint) = &state.endpoint {
            return Ok((endpoint.clone(), state.generation));
        }

        let endpoint = IrohEndpoint::bind().await?;
        let endpoint_id = endpoint.endpoint_id();
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        state.endpoint = Some(endpoint.clone());
        state.recovery.started(tokio::time::Instant::now());
        *self
            .local_endpoint_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(endpoint_id.clone());
        log::info!("Iroh endpoint started as {endpoint_id}");
        Ok((endpoint, generation))
    }

    pub async fn endpoint(&self) -> Result<IrohEndpoint, String> {
        self.ensure_endpoint().await.map(|(endpoint, _)| endpoint)
    }

    pub async fn invalidate_endpoint(&self, generation: u64) {
        let mut state = self.state.lock().await;
        if state.generation != generation {
            return;
        }
        state.generation = state.generation.wrapping_add(1);
        if let Some(endpoint) = state.endpoint.take() {
            endpoint.close().await;
        }
    }

    pub async fn close_endpoint(&self) {
        let mut state = self.state.lock().await;
        state.generation = state.generation.wrapping_add(1);
        if let Some(endpoint) = state.endpoint.take() {
            endpoint.close().await;
            log::info!("Iroh endpoint stopped");
        }
    }

    pub async fn refresh_for_mode(&self, mode: &str) -> Result<(), String> {
        let result = if ConnectionMode::parse(mode)
            .is_some_and(|mode| mode.allows(ConnectionInterface::Iroh))
        {
            self.ensure_endpoint().await.map(|_| ())
        } else {
            self.close_endpoint().await;
            Ok(())
        };
        self.mode_changed.notify_waiters();
        result
    }
}

pub struct AcceptedConnection {
    connection: Connection,
    lease: recovery::EndpointLease,
    pub remote_endpoint_id: String,
}

/// Keep accepting new peers while this peer completes its QUIC handshake.
/// Waiting for an incoming packet is cancellation safe; completing its
/// handshake must be owned by a task, independently of listener housekeeping.
pub struct IncomingConnection {
    incoming: iroh::endpoint::Incoming,
    lease: recovery::EndpointLease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrohConnectionKind {
    Business,
    Rtt,
    Invite,
}

pub struct IrohBiStream {
    send: SendStream,
    recv: RecvStream,
    connection: Connection,
    shutdown_state: ShutdownState,
    _lease: recovery::EndpointLease,
}

pub struct IrohRttProbe {
    connection: Connection,
    _lease: recovery::EndpointLease,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SelectedPathMetrics {
    rtt: Duration,
    direct: bool,
}

/// The transport used for a measured route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RttPath {
    /// A peer-to-peer UDP path (possibly via NAT hole punching).
    Direct,
    /// A path relayed through an Iroh relay server.
    Relay,
}

/// A latency sample for the selected route, together with the path that was
/// measured. The path matters because a freshly established probe connection
/// may still be on the relay when a direct path would be reachable later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RttSample {
    pub rtt: Duration,
    pub path: RttPath,
}

impl IrohEndpoint {
    /// Isolated acceptance harness only: no persistent Iroh key or app storage.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn ephemeral_for_test() -> Result<Self, String> {
        Endpoint::builder(presets::N0)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .alpns(vec![ALPN.to_vec(), RTT_ALPN.to_vec(), INVITE_ALPN.to_vec()])
            .bind()
            .await
            .map(|endpoint| Self {
                endpoint,
                activity: Arc::default(),
            })
            .map_err(|error| error.to_string())
    }
    pub async fn bind() -> Result<Self, String> {
        let secret_key = load_or_recover_secret_key(&identity_path())
            .map_err(|error| format!("Could not load Iroh identity: {error}"))?;
        let endpoint = Endpoint::builder(presets::N0)
            .secret_key(secret_key)
            .alpns(vec![ALPN.to_vec(), RTT_ALPN.to_vec(), INVITE_ALPN.to_vec()])
            .bind()
            .await
            .map_err(|error| format!("Could not start Iroh endpoint: {error}"))?;
        Ok(Self {
            endpoint,
            activity: Arc::default(),
        })
    }

    pub fn endpoint_id(&self) -> String {
        self.endpoint.id().to_string()
    }

    /// Remote endpoint-only invites depend on relay/discovery publication.
    /// Binding a UDP socket alone does not make a fresh endpoint reachable.
    pub async fn wait_online(&self) {
        self.endpoint.online().await;
    }

    pub async fn connect(&self, endpoint_id: &str) -> Result<IrohBiStream, String> {
        let endpoint_id = EndpointId::from_str(&canonical_endpoint_id(endpoint_id)?)
            .map_err(|error| format!("Invalid Iroh endpoint ID: {error}"))?;
        self.connect_addr(endpoint_id.into()).await
    }

    async fn connect_addr(&self, endpoint_addr: EndpointAddr) -> Result<IrohBiStream, String> {
        self.connect_addr_with_alpn(endpoint_addr, ALPN).await
    }

    async fn connect_addr_with_alpn(
        &self,
        endpoint_addr: EndpointAddr,
        alpn: &[u8],
    ) -> Result<IrohBiStream, String> {
        let lease = recovery::EndpointLease::acquire(&self.activity)?;
        // A newly published endpoint can become relay-online before its signed
        // addressing record is visible to lookup services. Retry only that
        // typed pre-connect condition; handshake/authentication failures and
        // established streams are never replayed here.
        let mut attempt = 0;
        let delays = [250, 500, 1000, 1500];
        let connection = loop {
            match self.endpoint.connect(endpoint_addr.clone(), alpn).await {
                Ok(connection) => break connection,
                Err(ConnectError::Connect {
                    source: ConnectWithOptsError::NoAddress { .. },
                    ..
                }) if attempt < delays.len() => {
                    tokio::time::sleep(Duration::from_millis(delays[attempt])).await;
                    attempt += 1;
                }
                Err(error) => return Err(format!("Iroh connection failed: {error}")),
            }
        };
        let (send, recv) = connection
            .open_bi()
            .await
            .map_err(|error| format!("Could not open Iroh stream: {error}"))?;
        Ok(IrohBiStream::new(send, recv, connection, lease))
    }

    pub async fn connect_invite(&self, endpoint_id: &str) -> Result<IrohBiStream, String> {
        let endpoint_id = EndpointId::from_str(&canonical_endpoint_id(endpoint_id)?)
            .map_err(|error| format!("Invalid Iroh endpoint ID: {error}"))?;
        self.connect_addr_with_alpn(endpoint_id.into(), INVITE_ALPN)
            .await
    }

    pub async fn connect_rtt(&self, endpoint_id: &str) -> Result<IrohRttProbe, String> {
        let endpoint_id = EndpointId::from_str(&canonical_endpoint_id(endpoint_id)?)
            .map_err(|error| format!("Invalid Iroh endpoint ID: {error}"))?;
        connect_rtt_from(self, endpoint_id.into()).await
    }

    #[cfg(test)]
    async fn connect_rtt_addr(&self, endpoint_addr: EndpointAddr) -> Result<IrohRttProbe, String> {
        connect_rtt_from(self, endpoint_addr).await
    }

    pub async fn accept(&self) -> Result<Option<AcceptedConnection>, String> {
        let Some(incoming) = self.accept_incoming().await else {
            return Ok(None);
        };
        incoming.accept().await.map(Some)
    }

    pub async fn accept_incoming(&self) -> Option<IncomingConnection> {
        let incoming = self.endpoint.accept().await?;
        let lease = recovery::EndpointLease::acquire(&self.activity).ok()?;
        Some(IncomingConnection { incoming, lease })
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }
}

impl IncomingConnection {
    pub async fn accept(self) -> Result<AcceptedConnection, String> {
        let connection = self
            .incoming
            .await
            .map_err(|error| format!("Could not accept Iroh connection: {error}"))?;
        let remote_endpoint_id = connection.remote_id().to_string();
        Ok(AcceptedConnection {
            connection,
            lease: self.lease,
            remote_endpoint_id,
        })
    }
}

impl AcceptedConnection {
    pub fn kind(&self) -> IrohConnectionKind {
        match self.connection.alpn() {
            RTT_ALPN => IrohConnectionKind::Rtt,
            INVITE_ALPN => IrohConnectionKind::Invite,
            _ => IrohConnectionKind::Business,
        }
    }

    pub fn is_rtt_probe(&self) -> bool {
        self.kind() == IrohConnectionKind::Rtt
    }

    pub async fn wait_for_close(self) {
        let _ = self.connection.closed().await;
    }

    pub async fn accept_stream(self) -> Result<IrohBiStream, String> {
        let connection = self.connection;
        let (send, recv) = connection
            .accept_bi()
            .await
            .map_err(|error| format!("Could not accept Iroh stream: {error}"))?;
        Ok(IrohBiStream::new(send, recv, connection, self.lease))
    }
}

impl IrohBiStream {
    fn new(
        send: SendStream,
        recv: RecvStream,
        connection: Connection,
        lease: recovery::EndpointLease,
    ) -> Self {
        Self {
            send,
            recv,
            connection,
            shutdown_state: ShutdownState::Open,
            _lease: lease,
        }
    }

    /// Return the selected QUIC path's RTT, allowing a direct path a short
    /// opportunity to replace the initial relay path after connection setup.
    pub async fn measure_rtt(&self, direct_path_wait: Duration) -> Option<RttSample> {
        measure_connection_rtt(&self.connection, direct_path_wait).await
    }
}

impl IrohRttProbe {
    /// Close only the RTT connection. The endpoint is shared with normal
    /// TailSync traffic and must stay alive across repeated measurements.
    pub fn close_now(&self) {
        self.connection.close(0u32.into(), b"probe cancelled");
    }

    pub async fn measure_rtt(self, direct_path_wait: Duration) -> Option<RttSample> {
        let sample = measure_connection_rtt(&self.connection, direct_path_wait).await;
        self.connection.close(0u32.into(), b"probe complete");
        sample
    }
}

impl Drop for IrohRttProbe {
    fn drop(&mut self) {
        self.close_now();
    }
}

async fn connect_rtt_from(
    endpoint: &IrohEndpoint,
    endpoint_addr: EndpointAddr,
) -> Result<IrohRttProbe, String> {
    let lease = recovery::EndpointLease::acquire(&endpoint.activity)?;
    let connection = endpoint
        .endpoint
        .connect(endpoint_addr, RTT_ALPN)
        .await
        .map_err(|error| format!("Iroh connection failed: {error}"))?;
    Ok(IrohRttProbe {
        connection,
        _lease: lease,
    })
}

fn selected_path_metrics(connection: &Connection) -> Option<SelectedPathMetrics> {
    let paths = connection.paths();
    select_path_metrics(
        paths
            .iter()
            .map(|path| SelectedPathMetrics {
                rtt: path.rtt(),
                direct: path.is_ip(),
            })
            .zip(paths.iter().map(|path| path.is_selected())),
    )
}

async fn measure_connection_rtt(
    connection: &Connection,
    direct_path_wait: Duration,
) -> Option<RttSample> {
    let deadline = tokio::time::Instant::now() + direct_path_wait;
    let mut latest = None;
    loop {
        if let Some(metrics) = selected_path_metrics(connection) {
            latest = Some(sample_from_metrics(metrics));
            if metrics.direct {
                return latest;
            }
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return latest;
        }
        tokio::time::sleep(remaining.min(Duration::from_millis(50))).await;
    }
}

fn sample_from_metrics(metrics: SelectedPathMetrics) -> RttSample {
    RttSample {
        rtt: metrics.rtt,
        path: if metrics.direct {
            RttPath::Direct
        } else {
            RttPath::Relay
        },
    }
}

fn select_path_metrics(
    paths: impl Iterator<Item = (SelectedPathMetrics, bool)>,
) -> Option<SelectedPathMetrics> {
    paths
        .filter_map(|(metrics, selected)| selected.then_some(metrics))
        .next()
}

impl AsyncRead for IrohBiStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for IrohBiStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if matches!(&self.shutdown_state, ShutdownState::Complete) {
            return Poll::Ready(Ok(()));
        }
        if let ShutdownState::Failed(message) = &self.shutdown_state {
            return Poll::Ready(Err(io::Error::other(message.clone())));
        }

        if matches!(&self.shutdown_state, ShutdownState::Open) {
            if let Err(error) = self.send.finish() {
                let message = error.to_string();
                self.shutdown_state = ShutdownState::Failed(message.clone());
                return Poll::Ready(Err(io::Error::other(message)));
            }

            let stopped = self.send.stopped();
            self.shutdown_state = ShutdownState::Waiting(Box::pin(async move {
                match stopped.await {
                    Ok(None) => Ok(()),
                    Ok(Some(code)) => Err(io::Error::other(format!(
                        "peer stopped Iroh send stream with code {code}"
                    ))),
                    Err(error) => Err(io::Error::other(error)),
                }
            }));
        }

        let result = match &mut self.shutdown_state {
            ShutdownState::Waiting(future) => future.as_mut().poll(cx),
            ShutdownState::Complete => return Poll::Ready(Ok(())),
            ShutdownState::Failed(message) => {
                return Poll::Ready(Err(io::Error::other(message.clone())));
            }
            ShutdownState::Open => unreachable!("shutdown state initialized above"),
        };

        match result {
            Poll::Ready(Ok(())) => {
                self.shutdown_state = ShutdownState::Complete;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(error)) => {
                let message = error.to_string();
                self.shutdown_state = ShutdownState::Failed(message.clone());
                Poll::Ready(Err(io::Error::other(message)))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

fn load_or_create_secret_key(path: &Path) -> Result<SecretKey, IdentityError> {
    match read_secret_key(path) {
        Ok(key) => return Ok(key),
        Err(IdentityError::NotFound) => {}
        Err(error) => return Err(error),
    }

    let key = SecretKey::generate();
    match persist_protected_bytes_create_only(path, &key.to_bytes())? {
        CreateOutcome::Created => Ok(key),
        CreateOutcome::AlreadyExists => read_secret_key(path),
    }
}

fn load_or_recover_secret_key(path: &Path) -> Result<SecretKey, IdentityError> {
    let _guard = IDENTITY_RECOVERY_LOCK
        .get_or_init(|| StdMutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    match load_or_create_secret_key(path) {
        Ok(key) => Ok(key),
        Err(IdentityError::Corrupt(reason)) => {
            let archived = archive_corrupt_identity(path)?;
            if let Some(archived) = archived {
                log::warn!(
                    "Archived a corrupt Iroh route identity at {} ({reason}); generating a new route identity",
                    archived.display()
                );
            }
            load_or_create_secret_key(path)
        }
        Err(error) => Err(error),
    }
}

fn archive_corrupt_identity(path: &Path) -> Result<Option<std::path::PathBuf>, IdentityError> {
    let parent = path.parent().ok_or_else(|| {
        IdentityError::Corrupt("the Iroh identity path has no parent directory".to_string())
    })?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("iroh-identity-v1.bin");
    for _ in 0..16 {
        let archived = parent.join(format!(
            "{file_name}.corrupt-{}-{:016x}",
            chrono::Utc::now().timestamp_millis(),
            rand::random::<u64>()
        ));
        match std::fs::rename(path, &archived) {
            Ok(()) => return Ok(Some(archived)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(IdentityError::Io {
                    operation: "archiving a corrupt Iroh identity",
                    source: error,
                });
            }
        }
    }
    Err(IdentityError::Io {
        operation: "archiving a corrupt Iroh identity",
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a unique corrupt identity archive path",
        ),
    })
}

fn read_secret_key(path: &Path) -> Result<SecretKey, IdentityError> {
    let bytes = read_protected_bytes(path)?;
    let bytes: [u8; SECRET_KEY_SIZE] = bytes.try_into().map_err(|bytes: Vec<u8>| {
        IdentityError::Corrupt(format!(
            "Iroh secret key must contain {SECRET_KEY_SIZE} bytes, found {}",
            bytes.len()
        ))
    })?;
    Ok(SecretKey::from_bytes(&bytes))
}

fn identity_path() -> std::path::PathBuf {
    db::get_data_dir().join("iroh-identity-v1.bin")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Settings;
    use crate::identity::DeviceIdentity;
    use crate::pairing::{PairingDirection, PairingManager, PairingPhase, PendingPairing};
    use crate::secure::{self, HandshakePurpose, PeerIdentity};
    use std::sync::Arc;
    use tokio::sync::Mutex;

    #[test]
    fn endpoint_registries_isolate_rtt_capability_observations() {
        let first = IrohEndpointRegistry::default();
        let second = IrohEndpointRegistry::default();

        let endpoint_id = SecretKey::from_bytes(&[1; 32]).public().to_string();
        first.remember_rtt_capability(&endpoint_id);

        assert!(first.supports_rtt(&endpoint_id));
        assert!(!first.supports_rtt("peer-b"));
        assert!(!second.supports_rtt(&endpoint_id));
    }

    #[test]
    fn rtt_capability_cache_rejects_invalid_endpoint_ids() {
        let registry = IrohEndpointRegistry::default();
        registry.remember_rtt_capability("not-an-endpoint");
        assert!(!registry.supports_rtt("not-an-endpoint"));
        assert!(registry.rtt_capable_endpoints.lock().unwrap().is_empty());
    }

    #[test]
    fn rtt_capability_cache_is_bounded_and_refreshes_existing_entries() {
        let registry = IrohEndpointRegistry::default();
        let endpoints = (0..=1024_u64)
            .map(|index| {
                let mut seed = [0_u8; 32];
                seed[..8].copy_from_slice(&index.to_le_bytes());
                SecretKey::from_bytes(&seed).public().to_string()
            })
            .collect::<Vec<_>>();
        for endpoint in &endpoints[..1024] {
            registry.remember_rtt_capability(endpoint);
        }
        registry.remember_rtt_capability(&endpoints[0]);
        registry.remember_rtt_capability(&endpoints[1024]);
        assert!(registry.supports_rtt(&endpoints[0]));
        assert!(!registry.supports_rtt(&endpoints[1]));
        assert!(registry.supports_rtt(&endpoints[1024]));
        assert_eq!(registry.rtt_capable_endpoints.lock().unwrap().len(), 1024);
    }

    // Protocol round trips retain real QUIC + Noise while excluding unrelated
    // multi-interface routing. Network selection has its own device acceptance.
    fn loopback_addr(endpoint: &IrohEndpoint) -> EndpointAddr {
        let port = endpoint.endpoint.addr().ip_addrs().next().unwrap().port();
        EndpointAddr::from_parts(
            endpoint.endpoint.id(),
            [iroh::TransportAddr::Ip(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                port,
            )))],
        )
    }

    #[tokio::test]
    async fn unfinished_incoming_handshake_does_not_block_the_next_peer() {
        let server = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .unwrap(),
        };
        let client_a = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal).bind().await.unwrap(),
        };
        let client_b = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal).bind().await.unwrap(),
        };
        let address = loopback_addr(&server);
        let address_a = address.clone();
        let dial_a = tokio::spawn(async move { client_a.connect_addr(address_a).await.unwrap() });
        let first = tokio::time::timeout(Duration::from_secs(10), server.accept_incoming())
            .await
            .unwrap()
            .unwrap();
        // Leave the first peer before its server-side QUIC handshake. This
        // used to occupy (and be cancelled inside) the listener's select!.
        let dial_b = tokio::spawn(async move { client_b.connect_addr(address).await.unwrap() });
        let second = tokio::time::timeout(Duration::from_secs(10), server.accept_incoming())
            .await
            .expect("the first peer blocked accepting a second peer")
            .unwrap();
        let accepted_b = tokio::time::timeout(Duration::from_secs(10), second.accept())
            .await
            .unwrap()
            .unwrap();
        let stream_b = dial_b.await.unwrap();
        let accepted_a = tokio::time::timeout(Duration::from_secs(10), first.accept())
            .await
            .unwrap()
            .unwrap();
        let stream_a = dial_a.await.unwrap();
        assert_ne!(accepted_a.remote_endpoint_id, accepted_b.remote_endpoint_id);
        drop((accepted_a, accepted_b, stream_a, stream_b));
        server.close().await;
    }

    // Each accepted probe is drained before the next connection attempt. The
    // client must reuse its long-lived endpoint so repeated measurements do
    // not restart relay discovery or race a newly bound endpoint's teardown.
    #[tokio::test]
    async fn repeated_rtt_probes_reuse_the_persistent_endpoint() {
        let server = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec(), RTT_ALPN.to_vec()])
                .bind()
                .await
                .unwrap(),
        };
        let server_port = server.endpoint.addr().ip_addrs().next().unwrap().port();
        let server_addr = EndpointAddr::from_parts(
            server.endpoint.id(),
            [iroh::TransportAddr::Ip(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                server_port,
            )))],
        );
        let client = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal).bind().await.unwrap(),
        };
        let client_endpoint_id = client.endpoint_id();
        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let accepted = server.accept().await.unwrap().unwrap();
                assert!(accepted.is_rtt_probe());
                assert_eq!(accepted.remote_endpoint_id, client_endpoint_id);
                accepted.wait_for_close().await;
            }
        });

        let first = tokio::time::timeout(
            Duration::from_secs(10),
            client.connect_rtt_addr(server_addr.clone()),
        )
        .await
        .expect("first RTT connect timed out")
        .unwrap();
        assert!(first
            .measure_rtt(Duration::from_millis(100))
            .await
            .is_some());
        let second = tokio::time::timeout(
            Duration::from_secs(10),
            client.connect_rtt_addr(server_addr),
        )
        .await
        .expect("second RTT connect timed out")
        .unwrap();
        assert!(second
            .measure_rtt(Duration::from_millis(100))
            .await
            .is_some());

        client.close().await;
        tokio::time::timeout(Duration::from_secs(1), server_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn reverse_direction_rtt_probe_does_not_close_an_existing_business_stream() {
        let mac = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec(), RTT_ALPN.to_vec()])
                .bind()
                .await
                .unwrap(),
        };
        let windows = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec(), RTT_ALPN.to_vec()])
                .bind()
                .await
                .unwrap(),
        };
        let mac_addr = loopback_addr(&mac);
        let windows_addr = loopback_addr(&windows);
        let mac_endpoint_id = mac.endpoint_id();
        let mac_for_server = mac.clone();
        let (business_done_tx, business_done_rx) = tokio::sync::oneshot::channel();
        let server_task = tokio::spawn(async move {
            let accepted = mac_for_server.accept().await.unwrap().unwrap();
            let mut stream = accepted.accept_stream().await.unwrap();
            let mut request = [0u8; 4];
            tokio::io::AsyncReadExt::read_exact(&mut stream, &mut request)
                .await
                .unwrap();
            assert_eq!(&request, b"ping");
            tokio::io::AsyncWriteExt::write_all(&mut stream, b"pong")
                .await
                .unwrap();
            tokio::io::AsyncWriteExt::flush(&mut stream).await.unwrap();
            let _ = business_done_rx.await;
        });
        let windows_for_probe = windows.clone();
        let probe_task = tokio::spawn(async move {
            let accepted = windows_for_probe.accept().await.unwrap().unwrap();
            assert!(accepted.is_rtt_probe());
            assert_eq!(accepted.remote_endpoint_id, mac_endpoint_id);
        });

        let mut business = windows.connect_addr(mac_addr).await.unwrap();
        let probe = mac.connect_rtt_addr(windows_addr).await.unwrap();
        assert!(probe
            .measure_rtt(Duration::from_millis(100))
            .await
            .is_some());

        tokio::io::AsyncWriteExt::write_all(&mut business, b"ping")
            .await
            .unwrap();
        let mut response = [0u8; 4];
        tokio::io::AsyncReadExt::read_exact(&mut business, &mut response)
            .await
            .unwrap();
        assert_eq!(&response, b"pong");
        let _ = business_done_tx.send(());
        server_task.await.unwrap();
        probe_task.await.unwrap();
    }

    #[tokio::test]
    async fn pairing_completes_over_a_real_iroh_stream() {
        tokio::time::timeout(Duration::from_secs(120), pairing_roundtrip(true))
            .await
            .unwrap();
    }

    // R6 retains naturally selected interface addresses, without a loopback override.
    // Relay and two-device acceptance remain separate R7 requirements.
    #[tokio::test]
    async fn real_network_pairing_completes_over_a_real_iroh_stream() {
        tokio::time::timeout(Duration::from_secs(120), pairing_roundtrip(false))
            .await
            .unwrap();
    }

    async fn pairing_roundtrip(use_loopback: bool) {
        let server = IrohEndpoint {
            activity: Arc::default(),
            endpoint: (if use_loopback {
                Endpoint::builder(presets::Minimal)
            } else {
                Endpoint::builder(presets::N0)
            })
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap(),
        };
        let client = IrohEndpoint {
            activity: Arc::default(),
            endpoint: (if use_loopback {
                Endpoint::builder(presets::Minimal)
            } else {
                Endpoint::builder(presets::N0)
            })
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await
            .unwrap(),
        };
        // N0 bind only establishes the sockets. Wait for both endpoints to
        // register with a relay before exporting their naturally selected
        // addresses; the surrounding roundtrip timeout bounds this wait.
        if !use_loopback {
            tokio::join!(server.endpoint.online(), client.endpoint.online());
        }
        let server_endpoint_id = server.endpoint_id();
        let client_endpoint_id = client.endpoint_id();
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let server_settings = Arc::new(Mutex::new(Settings::default()));
        let client_settings = Arc::new(Mutex::new(Settings::default()));
        let server_manager = PairingManager::with_policy(
            server_settings.clone(),
            server_identity.clone(),
            Duration::from_secs(120),
            5,
            false,
        );
        let client_manager = PairingManager::with_policy(
            client_settings.clone(),
            client_identity.clone(),
            Duration::from_secs(120),
            5,
            false,
        );
        server_manager.enable().await;
        client_manager.enable().await;

        let server_task = {
            let server = server.clone();
            let server_manager = server_manager.clone();
            let server_identity = server_identity.clone();
            let client_endpoint_id = client_endpoint_id.clone();
            let server_endpoint_id = server_endpoint_id.clone();
            tokio::spawn(async move {
                let accepted = server.accept().await.unwrap().unwrap();
                assert_eq!(accepted.remote_endpoint_id, client_endpoint_id);
                let stream = accepted.accept_stream().await.unwrap();
                let accepted = secure::accept_with_pairing_window(
                    stream,
                    &server_identity,
                    PeerIdentity {
                        hostname: "server".into(),
                        tailscale_ip: String::new(),
                        iroh_endpoint_id: Some(server_endpoint_id),
                    },
                    server_manager.subscribe_window(),
                )
                .await
                .unwrap();
                assert_eq!(accepted.purpose, HandshakePurpose::Pairing);
                let mut connection = accepted.connection;
                secure::write_ready(&mut connection).await.unwrap();
                server_manager
                    .install_session(PendingPairing {
                        connection,
                        hostname: accepted.peer_identity.hostname,
                        remote_public_key: accepted.remote_public_key,
                        handshake_hash: accepted.handshake_hash,
                        address: client_endpoint_id,
                        interface: "iroh".into(),
                        remote_invite: None,
                        direction: PairingDirection::Inbound,
                    })
                    .await
                    .unwrap();
            })
        };

        let address = if use_loopback {
            loopback_addr(&server)
        } else {
            server.endpoint.addr()
        };
        let stream = client.connect_addr(address).await.unwrap();
        let accepted = secure::connect_pairing(
            stream,
            &client_identity,
            PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: Some(client_endpoint_id),
            },
        )
        .await
        .unwrap();
        client_manager
            .install_session(PendingPairing {
                connection: accepted.connection,
                hostname: accepted.peer_identity.hostname,
                remote_public_key: accepted.remote_public_key,
                handshake_hash: accepted.handshake_hash,
                address: server_endpoint_id,
                interface: "iroh".into(),
                remote_invite: None,
                direction: PairingDirection::Outbound,
            })
            .await
            .unwrap();
        server_task.await.unwrap();

        let server_code = server_manager
            .status()
            .await
            .peer
            .as_ref()
            .unwrap()
            .verification_code
            .clone();
        let client_code = client_manager
            .status()
            .await
            .peer
            .as_ref()
            .unwrap()
            .verification_code
            .clone();
        assert_eq!(server_code, client_code);

        server_manager.confirm().await.unwrap();
        client_manager.confirm().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server_manager.status().await.phase == PairingPhase::Paired
                    && client_manager.status().await.phase == PairingPhase::Paired
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Iroh pairing should complete after both persisted acknowledgements");

        assert_eq!(
            server_settings.lock().await.trusted_peer_keys.get("client"),
            Some(&client_identity.public_key_base64())
        );
        assert_eq!(
            client_settings.lock().await.trusted_peer_keys.get("server"),
            Some(&server_identity.public_key_base64())
        );
        // Pairing is usable only when each device can subsequently initiate
        // an authenticated business connection with the persisted peer key.
        authenticated_roundtrip(
            &client,
            &server,
            &client_identity,
            &server_identity,
            &server_settings,
            "client",
            "server",
            use_loopback,
        )
        .await;
        authenticated_roundtrip(
            &server,
            &client,
            &server_identity,
            &client_identity,
            &client_settings,
            "server",
            "client",
            use_loopback,
        )
        .await;
        client.close().await;
        server.close().await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn authenticated_roundtrip(
        dialer: &IrohEndpoint,
        listener: &IrohEndpoint,
        dialer_identity: &DeviceIdentity,
        listener_identity: &DeviceIdentity,
        listener_settings: &Arc<Mutex<Settings>>,
        dialer_name: &str,
        listener_name: &str,
        use_loopback: bool,
    ) {
        let shutdown_barrier = tokio::sync::Barrier::new(2);
        let incoming = async {
            let accepted = listener.accept().await.unwrap().unwrap();
            let source = crate::peer::inbound_source::InboundSource::Iroh(
                accepted.remote_endpoint_id.clone(),
            );
            let stream = accepted.accept_stream().await.unwrap();
            let accepted = secure::accept(
                stream,
                listener_identity,
                PeerIdentity {
                    hostname: listener_name.into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: Some(listener.endpoint_id()),
                },
            )
            .await
            .unwrap();
            assert_eq!(accepted.purpose, HandshakePurpose::Connection);
            assert!(crate::peer::admission::peer_is_allowed(
                &*listener_settings.lock().await,
                &accepted.peer_identity.hostname,
                &accepted.remote_public_key,
                &source,
            ));
            let mut connection = accepted.connection;
            secure::write_ready(&mut connection).await.unwrap();
            let heartbeat = connection.read_frame().await.unwrap();
            assert_eq!(heartbeat.command, crate::protocol::Command::Heartbeat);
            connection
                .write_frame(
                    &crate::protocol::Frame::try_new(
                        crate::protocol::Command::HeartbeatAck,
                        0,
                        heartbeat.sequence,
                        Vec::new(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            connection.shutdown().await.unwrap();
            shutdown_barrier.wait().await;
        };
        let outgoing = async {
            let address = if use_loopback {
                loopback_addr(listener)
            } else {
                listener.endpoint.addr()
            };
            let stream = dialer.connect_addr(address).await.unwrap();
            let mut connection = secure::connect(
                stream,
                dialer_identity,
                PeerIdentity {
                    hostname: dialer_name.into(),
                    tailscale_ip: String::new(),
                    iroh_endpoint_id: Some(dialer.endpoint_id()),
                },
                listener_name,
                listener_identity.public_key(),
            )
            .await
            .unwrap();
            connection
                .write_frame(
                    &crate::protocol::Frame::try_new(
                        crate::protocol::Command::Heartbeat,
                        0,
                        7,
                        Vec::new(),
                    )
                    .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                connection.read_frame().await.unwrap().command,
                crate::protocol::Command::HeartbeatAck
            );
            connection.shutdown().await.unwrap();
            shutdown_barrier.wait().await;
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(incoming, outgoing);
        })
        .await
        .expect("paired peers must authenticate and exchange a heartbeat in both directions");
    }

    #[tokio::test]
    async fn invite_rejection_is_delivered_before_the_responder_stream_is_dropped() {
        use crate::pairing::invite::{INVITE_ACK_REJECTED, INVITE_HELLO_LENGTH};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal)
                .alpns(vec![INVITE_ALPN.to_vec()])
                .bind()
                .await
                .unwrap(),
        };
        let client = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal).bind().await.unwrap(),
        };
        let server_address = loopback_addr(&server);
        let responder = {
            let server = server.clone();
            tokio::spawn(async move {
                let accepted = server.accept().await.unwrap().unwrap();
                let mut stream = accepted.accept_stream().await.unwrap();
                let mut hello = [0_u8; INVITE_HELLO_LENGTH];
                stream.read_exact(&mut hello).await.unwrap();
                crate::pairing::invite::reject_invite(&mut stream)
                    .await
                    .unwrap();
            })
        };
        let mut stream = client
            .connect_addr_with_alpn(server_address, INVITE_ALPN)
            .await
            .unwrap();
        stream.write_all(&[0; INVITE_HELLO_LENGTH]).await.unwrap();
        stream.flush().await.unwrap();
        responder.await.unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut acknowledgement = [0_u8; 1];
        let received = tokio::time::timeout(
            Duration::from_secs(2),
            stream.read_exact(&mut acknowledgement),
        )
        .await;
        client.close().await;
        server.close().await;
        received
            .expect("the responder must finish sending the rejection")
            .expect("the peer must receive the rejection instead of a connection error");
        assert_eq!(acknowledgement[0], INVITE_ACK_REJECTED);
    }

    #[tokio::test]
    async fn one_time_invite_completes_over_real_iroh_and_is_consumed() {
        tokio::time::timeout(Duration::from_secs(120), invite_roundtrip(true))
            .await
            .unwrap();
    }

    // R6 retains naturally selected interface addresses, without a loopback override.
    // Relay and two-device acceptance remain separate R7 requirements.
    #[tokio::test]
    async fn real_network_one_time_invite_completes_over_real_iroh_and_is_consumed() {
        tokio::time::timeout(Duration::from_secs(120), invite_roundtrip(false))
            .await
            .unwrap();
    }

    async fn invite_roundtrip(use_loopback: bool) {
        use crate::pairing::{
            invite::{INVITE_ACK_ACCEPTED, INVITE_HELLO_LENGTH},
            RemoteInviteState, RemotePairingInvite, RemotePairingInviteManager,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let server = IrohEndpoint {
            activity: Arc::default(),
            endpoint: (if use_loopback {
                Endpoint::builder(presets::Minimal)
            } else {
                Endpoint::builder(presets::N0)
            })
            .alpns(vec![INVITE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap(),
        };
        let client = IrohEndpoint {
            activity: Arc::default(),
            endpoint: (if use_loopback {
                Endpoint::builder(presets::Minimal)
            } else {
                Endpoint::builder(presets::N0)
            })
            .bind()
            .await
            .unwrap(),
        };
        // N0 bind only establishes the sockets. Wait for both endpoints to
        // register with a relay before exporting their naturally selected
        // addresses; the surrounding roundtrip timeout bounds this wait.
        if !use_loopback {
            tokio::join!(server.endpoint.online(), client.endpoint.online());
        }
        let server_endpoint_id = server.endpoint_id();
        let client_endpoint_id = client.endpoint_id();
        let invite_manager = Arc::new(RemotePairingInviteManager::new());
        let invite = invite_manager
            .create(server.endpoint.id(), Duration::from_secs(60))
            .unwrap();
        let invite = RemotePairingInvite::parse(&invite.as_link()).unwrap();

        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = Arc::new(DeviceIdentity::generate_for_test());
        let server_manager = PairingManager::with_policy(
            Arc::new(Mutex::new(Settings::default())),
            server_identity.clone(),
            Duration::from_secs(120),
            5,
            false,
        );
        let client_manager = PairingManager::with_policy(
            Arc::new(Mutex::new(Settings::default())),
            client_identity.clone(),
            Duration::from_secs(120),
            5,
            false,
        );
        server_manager.enable().await;
        client_manager.enable().await;

        let server_task = {
            let server = server.clone();
            let server_identity = server_identity.clone();
            let server_manager = server_manager.clone();
            let invite_manager = invite_manager.clone();
            let server_endpoint_id = server_endpoint_id.clone();
            let client_endpoint_id = client_endpoint_id.clone();
            tokio::spawn(async move {
                let accepted = server.accept().await.unwrap().unwrap();
                assert_eq!(accepted.kind(), IrohConnectionKind::Invite);
                assert_eq!(accepted.remote_endpoint_id, client_endpoint_id);
                let mut stream = accepted.accept_stream().await.unwrap();
                let mut encoded = [0_u8; INVITE_HELLO_LENGTH];
                stream.read_exact(&mut encoded).await.unwrap();
                let hello = crate::pairing::InviteHello::decode(&encoded).unwrap();
                let claim = invite_manager.claim(&hello).unwrap();
                stream.write_all(&[INVITE_ACK_ACCEPTED]).await.unwrap();
                stream.flush().await.unwrap();

                let accepted = secure::accept_with_pairing_window(
                    stream,
                    &server_identity,
                    PeerIdentity {
                        hostname: "server".into(),
                        tailscale_ip: String::new(),
                        iroh_endpoint_id: Some(server_endpoint_id),
                    },
                    server_manager.subscribe_window(),
                )
                .await
                .unwrap();
                assert_eq!(
                    accepted.peer_identity.iroh_endpoint_id.as_deref(),
                    Some(client_endpoint_id.as_str())
                );
                let mut connection = accepted.connection;
                secure::write_ready(&mut connection).await.unwrap();
                server_manager
                    .install_session(PendingPairing {
                        connection,
                        hostname: accepted.peer_identity.hostname,
                        remote_public_key: accepted.remote_public_key,
                        handshake_hash: accepted.handshake_hash,
                        address: client_endpoint_id,
                        interface: "iroh".into(),
                        remote_invite: Some(claim),
                        direction: PairingDirection::Inbound,
                    })
                    .await
                    .unwrap();
            })
        };

        let address = if use_loopback {
            loopback_addr(&server)
        } else {
            server.endpoint.addr()
        };
        let mut stream = client
            .connect_addr_with_alpn(address, INVITE_ALPN)
            .await
            .unwrap();
        stream.write_all(&invite.hello().encode()).await.unwrap();
        stream.flush().await.unwrap();
        let mut ack = [0_u8; 1];
        stream.read_exact(&mut ack).await.unwrap();
        assert_eq!(ack[0], INVITE_ACK_ACCEPTED);
        let accepted = secure::connect_pairing(
            stream,
            &client_identity,
            PeerIdentity {
                hostname: "client".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: Some(client_endpoint_id),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            accepted.peer_identity.iroh_endpoint_id.as_deref(),
            Some(server_endpoint_id.as_str())
        );
        client_manager
            .install_session(PendingPairing {
                connection: accepted.connection,
                hostname: accepted.peer_identity.hostname,
                remote_public_key: accepted.remote_public_key,
                handshake_hash: accepted.handshake_hash,
                address: server_endpoint_id,
                interface: "iroh".into(),
                remote_invite: None,
                direction: PairingDirection::Outbound,
            })
            .await
            .unwrap();
        server_task.await.unwrap();

        assert_eq!(
            invite_manager.status().state,
            Some(RemoteInviteState::Claimed)
        );
        let server_code = server_manager
            .status()
            .await
            .peer
            .as_ref()
            .unwrap()
            .verification_code
            .clone();
        let client_code = client_manager
            .status()
            .await
            .peer
            .as_ref()
            .unwrap()
            .verification_code
            .clone();
        assert_eq!(server_code, client_code);

        server_manager.confirm().await.unwrap();
        client_manager.confirm().await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if server_manager.status().await.phase == PairingPhase::Paired
                    && client_manager.status().await.phase == PairingPhase::Paired
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("invite pairing should complete after both persisted acknowledgements");

        assert!(!invite_manager.status().active);
        client.close().await;
        server.close().await;
    }

    #[tokio::test]
    async fn rejected_alpn_does_not_prevent_the_next_business_connection() {
        let server = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec(), RTT_ALPN.to_vec()])
                .bind()
                .await
                .unwrap(),
        };
        let server_addr = loopback_addr(&server);
        let unsupported_client = Endpoint::builder(presets::Minimal).bind().await.unwrap();
        let unsupported_for_connect = unsupported_client.clone();
        let rejected_connect = tokio::spawn(async move {
            unsupported_for_connect
                .connect(server_addr, b"tailsync/unsupported")
                .await
        });
        assert!(server.accept().await.is_err());
        unsupported_client.close().await;
        assert!(rejected_connect.await.unwrap().is_err());

        let client = IrohEndpoint {
            activity: Arc::default(),
            endpoint: Endpoint::builder(presets::Minimal).bind().await.unwrap(),
        };
        let accept_business = async {
            loop {
                match server.accept().await {
                    Ok(Some(accepted)) => break accepted,
                    Ok(None) => panic!("server endpoint closed"),
                    Err(_) => continue,
                }
            }
        };
        let (accepted, connected) =
            tokio::join!(accept_business, client.connect_addr(loopback_addr(&server)));
        assert!(!accepted.is_rtt_probe());
        assert!(connected.is_ok());
    }

    #[test]
    fn rtt_measurement_uses_the_selected_path() {
        let relay = SelectedPathMetrics {
            rtt: Duration::from_millis(240),
            direct: false,
        };
        let direct = SelectedPathMetrics {
            rtt: Duration::from_millis(4),
            direct: true,
        };

        assert_eq!(
            select_path_metrics([(relay, false), (direct, true)].into_iter()),
            Some(direct)
        );
    }

    #[test]
    fn rtt_samples_label_the_measured_path() {
        let relay = SelectedPathMetrics {
            rtt: Duration::from_millis(240),
            direct: false,
        };
        let direct = SelectedPathMetrics {
            rtt: Duration::from_millis(4),
            direct: true,
        };
        assert_eq!(
            sample_from_metrics(relay),
            RttSample {
                rtt: Duration::from_millis(240),
                path: RttPath::Relay,
            }
        );
        assert_eq!(
            sample_from_metrics(direct),
            RttSample {
                rtt: Duration::from_millis(4),
                path: RttPath::Direct,
            }
        );
    }

    #[test]
    fn persisted_identity_keeps_the_same_endpoint_id() {
        let directory = std::env::temp_dir().join(format!(
            "tailsync-iroh-identity-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let path = directory.join("identity.bin");

        let first = load_or_create_secret_key(&path).unwrap();
        let second = load_or_create_secret_key(&path).unwrap();

        assert_eq!(first.public(), second.public());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn corrupt_iroh_identity_is_archived_before_regeneration() {
        let directory = std::env::temp_dir().join(format!(
            "tailsync-corrupt-iroh-identity-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("iroh-identity-v1.bin");
        std::fs::write(&path, b"not an encrypted identity").unwrap();

        let recovered = load_or_recover_secret_key(&path).unwrap();
        let reloaded = load_or_recover_secret_key(&path).unwrap();
        let archives = std::fs::read_dir(&directory)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("iroh-identity-v1.bin.corrupt-")
            })
            .count();

        assert_eq!(recovered.public(), reloaded.public());
        assert_eq!(archives, 1);
        let _ = std::fs::remove_dir_all(directory);
    }
}
