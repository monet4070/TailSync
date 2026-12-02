//! Dedicated media endpoints. Iroh keys are ephemeral and never use the app's
//! persistent identity, clipboard, database, discovery registry or control socket.
use crate::{lan::LanPath, transport, MAX_DATAGRAM};
use anyhow::{anyhow, bail, ensure, Result};
use iroh::endpoint::{
    transports::{Addr, FourTuple, PathSelection, PathSelectionContext, PathSelector},
    LocalTransportAddr,
};
use serde::{Deserialize, Serialize};
use std::{
    hash::{Hash, Hasher},
    net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket},
    sync::{Arc, RwLock},
    time::Duration,
};
/// This switch is compiled out of normal product builds. It fixes integration
/// fixtures to one loopback path, without changing production admission rules.
fn local_fixture() -> bool {
    #[cfg(feature = "test-support")]
    {
        std::env::var_os("TAILSYNC_AUDIO_TEST_LOOPBACK").is_some()
    }
    #[cfg(not(feature = "test-support"))]
    {
        false
    }
}
const IROH_ALPN: &[u8] = b"tailsync-audio/quality-1";
const IROH_CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
fn iroh_transport_config() -> Result<iroh::endpoint::QuicTransportConfig> {
    Ok(iroh::endpoint::QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(0u32.into())
        .max_concurrent_uni_streams(1u32.into())
        .stream_receive_window(128u32.into())
        .receive_window(1024u32.into())
        .datagram_receive_buffer_size(Some(1200 * 8))
        .datagram_send_buffer_size(1200 * 2)
        // QUIC's idle timer also runs during its handshake. A shorter timer
        // silently defeats the application's cold-connect deadline.
        .max_idle_timeout(Some(IROH_CONNECT_TIMEOUT.try_into()?))
        .keep_alive_interval(Duration::from_millis(250))
        .build())
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaPath {
    Direct { path: LanPath, environment: String },
    Iroh { environment: String },
}
impl MediaPath {
    pub fn environment(&self) -> &str {
        match self {
            Self::Direct { environment, .. } | Self::Iroh { environment } => environment,
        }
    }
    pub fn select(interface: &str, address: &str) -> Result<Self> {
        let environment = environment_stamp()?;
        match interface {
            "lan" => Ok(Self::Direct {
                path: LanPath::select(address.parse::<Ipv4Addr>()?)?,
                environment,
            }),
            "tailscale" => Ok(Self::Direct {
                path: LanPath::select_tailscale(address.parse::<Ipv4Addr>()?)?,
                environment,
            }),
            "iroh" => {
                let _ = address.parse::<iroh::EndpointId>()?;
                Ok(Self::Iroh { environment })
            }
            _ => bail!("unsupported audio route"),
        }
    }
    pub fn validate(&self) -> Result<()> {
        // The environment fingerprint invalidates the host's *cached preflight*.
        // An established stream must follow its selected media path, not every
        // interface on the machine (e.g. an unused utun or IPv6 address refresh).
        if let Self::Direct { path, .. } = self {
            path.validate()?;
        }
        Ok(())
    }
    pub fn validate_selected_route(&self, expected: &str, observed: &str) -> Result<()> {
        self.validate()?;
        ensure!(
            routes_compatible(expected, observed),
            "audio media path changed; evaluate the new route"
        );
        Ok(())
    }
}

/// Extracts `(remote_ip, local_ip)` from an Iroh direct `path_marker()` string.
/// Matches real Iroh 1.1 `PathInfo` markers where `remote_addr()` is
/// `TransportAddr::Ip(SocketAddr)` (`Ip(198.51.100.2:41000)`) and `local_addr()`
/// is `LocalTransportAddr::Ip(Option<IpAddr>)` (`Ip(Some(192.168.1.10))` or `Ip(None)`),
/// while also accepting `Ip(ip:port)` / `Ip(ip)` forms.
fn iroh_direct_host_pair(marker: &str) -> Option<(IpAddr, Option<IpAddr>)> {
    let rest = marker.strip_prefix("iroh:direct:")?;
    let (remote_raw, local_raw) = rest.split_once("):Ip(")?;
    let remote_sock: SocketAddr = remote_raw.strip_prefix("Ip(")?.parse().ok()?;
    let local_inner = local_raw.strip_suffix(')')?;
    let local_ip = if local_inner == "None" {
        None
    } else if let Some(ip_str) = local_inner
        .strip_prefix("Some(")
        .and_then(|s| s.strip_suffix(')'))
    {
        if let Ok(ip) = ip_str.parse::<IpAddr>() {
            Some(ip)
        } else {
            Some(ip_str.parse::<SocketAddr>().ok()?.ip())
        }
    } else if let Ok(sock) = local_inner.parse::<SocketAddr>() {
        Some(sock.ip())
    } else {
        Some(local_inner.parse::<IpAddr>().ok()?)
    };
    Some((remote_sock.ip(), local_ip))
}

/// RFC 2544 benchmarking range (`198.18.0.0/15`), commonly used by local proxy
/// TUN/Fake-IP virtual adapters (Clash/Mihomo/Surge/Sing-box).
pub fn is_proxy_tun_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 198 && (b & 0xfe) == 18
        }
        IpAddr::V6(_) => false,
    }
}

/// Returns `true` when an Iroh direct `path_marker()` involves a proxy TUN IP
/// (`198.18.0.0/15`) as either remote or local endpoint address.
pub fn is_proxy_tun_marker(marker: &str) -> bool {
    iroh_direct_host_pair(marker).is_some_and(|(remote, local)| {
        is_proxy_tun_ip(remote) || local.is_some_and(is_proxy_tun_ip)
    })
}

fn iroh_direct_pair_compatible(
    expected: (IpAddr, Option<IpAddr>),
    observed: (IpAddr, Option<IpAddr>),
) -> bool {
    expected.0.to_canonical() == observed.0.to_canonical()
        && match (expected.1, observed.1) {
            (Some(a), Some(b)) => a.to_canonical() == b.to_canonical(),
            // Treat `Ip(None)` <-> `Ip(Some(local))` on the same remote IP as
            // the same direct path rather than a route change.
            _ => true,
        }
}

/// Exact match, or a same-peer/same-local-IP Iroh direct UDP NAT port refresh
/// (including `local_ip: None <-> Some(ip)` resolution on the same remote IP).
/// Never treats remote IP changes, direct↔relay switches, or `iroh:pending` as equivalent.
pub fn routes_compatible(expected: &str, observed: &str) -> bool {
    if expected == "iroh:pending" || observed == "iroh:pending" {
        return false;
    }
    if expected == observed {
        return true;
    }
    match (
        iroh_direct_host_pair(expected),
        iroh_direct_host_pair(observed),
    ) {
        (Some(a), Some(b)) => iroh_direct_pair_compatible(a, b),
        _ => false,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LockedIrohRoute {
    Direct {
        remote_ip: IpAddr,
        local_ip: Option<IpAddr>,
    },
    Relay {
        marker: String,
    },
}

impl LockedIrohRoute {
    fn from_marker(marker: &str) -> Option<Self> {
        if let Some((remote_ip, local_ip)) = iroh_direct_host_pair(marker) {
            Some(Self::Direct {
                remote_ip: remote_ip.to_canonical(),
                local_ip: local_ip.map(|ip| ip.to_canonical()),
            })
        } else if marker.starts_with("iroh:relay:") {
            Some(Self::Relay {
                marker: marker.to_string(),
            })
        } else {
            None
        }
    }

    fn matches_tuple(&self, tuple: &FourTuple) -> bool {
        match (self, tuple.remote(), tuple.local()) {
            (
                Self::Direct {
                    remote_ip,
                    local_ip,
                },
                Addr::Ip(remote),
                LocalTransportAddr::Ip(local),
            ) => iroh_direct_pair_compatible(
                (*remote_ip, *local_ip),
                (
                    remote.ip().to_canonical(),
                    local.map(|ip| ip.to_canonical()),
                ),
            ),
            (Self::Relay { marker }, Addr::Relay(url, _), LocalTransportAddr::Relay(local_url)) => {
                let candidate = format!(
                    "iroh:relay:{:?}:{:?}",
                    iroh::TransportAddr::Relay(url),
                    LocalTransportAddr::Relay(local_url)
                );
                &candidate == marker
            }
            _ => false,
        }
    }
}

fn is_tailscale_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => crate::lan::is_tailscale(v4),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

fn is_lan_private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
    }
}

/// Lower tier is strictly preferred during unlocked Iroh path selection:
/// 0 = direct private LAN (non-TUN),
/// 1 = direct Tailscale/CGNAT (non-TUN),
/// 2 = direct public/other IP (non-TUN),
/// 3 = direct IP involving proxy TUN (`198.18.0.0/15`),
/// 4 = Relay (backup only).
fn iroh_path_tier(tuple: &FourTuple) -> u8 {
    match (tuple.remote(), tuple.local()) {
        (Addr::Ip(remote), LocalTransportAddr::Ip(local)) => {
            let remote_ip = remote.ip().to_canonical();
            let local_ip = local.map(|ip| ip.to_canonical());
            if is_proxy_tun_ip(remote_ip) || local_ip.is_some_and(is_proxy_tun_ip) {
                3
            } else if is_tailscale_ip(remote_ip) {
                1
            } else if is_lan_private_ip(remote_ip) {
                0
            } else {
                2
            }
        }
        (Addr::Relay(..), _) => 4,
        _ => 2,
    }
}

/// Stickiness threshold for unlocked same-tier switching. Larger than Iroh's
/// default 5 ms (and without IPv6's 3 ms bias) to prevent Wi-Fi flapping.
const UNLOCKED_RTT_SWITCHING_MIN: Duration = Duration::from_millis(10);

/// Audio-specific Iroh `PathSelector` (Option A):
/// - Prefers direct LAN -> Tailscale -> non-TUN public -> proxy-TUN -> Relay.
/// - Once locked onto an admitted route, refuses to migrate away while that
///   path remains open, preventing Iroh's 60 s `UPGRADE_INTERVAL` holepunching
///   from abandoning a healthy active audio path.
#[derive(Debug, Default)]
pub struct AudioPathSelector {
    locked: RwLock<Option<LockedIrohRoute>>,
}

impl AudioPathSelector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pin selection to the admitted `path_marker()` until replaced or until
    /// that path disappears from the connection.
    pub fn lock_marker(&self, marker: &str) {
        let parsed = LockedIrohRoute::from_marker(marker);
        let mut guard = self
            .locked
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = parsed;
    }

    fn select_index(
        locked: Option<&LockedIrohRoute>,
        current: Option<&FourTuple>,
        candidates: &[(&FourTuple, Duration)],
    ) -> Option<usize> {
        if let Some(locked) = locked {
            // If the currently selected path is still open and matches the
            // locked route, keep it without churn.
            if let Some(cur) = current {
                if locked.matches_tuple(cur) && candidates.iter().any(|(addr, _)| *addr == cur) {
                    return None;
                }
            }
            // Otherwise, if any open path matches the locked route (e.g. after
            // NAT port refresh or right after locking), pick the lowest-RTT match.
            if let Some((idx, _)) = candidates
                .iter()
                .enumerate()
                .filter(|(_, (addr, _))| locked.matches_tuple(addr))
                .min_by_key(|(_, (_, rtt))| *rtt)
            {
                return Some(idx);
            }
            // Locked path is genuinely gone; fall through to tier-ranked fallback.
        }

        let mut best: Option<(usize, (u8, Duration))> = None;
        let mut current_key: Option<(u8, Duration)> = None;
        for (idx, (addr, rtt)) in candidates.iter().enumerate() {
            let key = (iroh_path_tier(addr), *rtt);
            if Some(*addr) == current && current_key.is_none_or(|c| key < c) {
                current_key = Some(key);
            }
            if best.is_none_or(|(_, b)| key < b) {
                best = Some((idx, key));
            }
        }
        let (best_idx, (best_tier, best_rtt)) = best?;
        let Some((current_tier, current_rtt)) = current_key else {
            return Some(best_idx);
        };
        if best_tier < current_tier
            || (best_tier == current_tier
                && best_rtt.saturating_add(UNLOCKED_RTT_SWITCHING_MIN) <= current_rtt)
        {
            Some(best_idx)
        } else {
            None
        }
    }
}

impl PathSelector for AudioPathSelector {
    fn select(&self, ctx: &PathSelectionContext<'_>) -> PathSelection {
        let live: Vec<_> = ctx
            .paths()
            .filter_map(|psd| psd.stats().map(|stats| (psd, stats.rtt)))
            .collect();
        let candidates: Vec<_> = live
            .iter()
            .map(|(psd, rtt)| (psd.network_path(), *rtt))
            .collect();
        let locked = self
            .locked
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut selection = PathSelection::none();
        if let Some(idx) = Self::select_index(locked.as_ref(), ctx.current(), &candidates) {
            selection.set(&live[idx].0);
        }
        selection
    }
}
pub fn environment_stamp() -> Result<String> {
    let mut interfaces: Vec<_> = if_addrs::get_if_addrs()?
        .into_iter()
        .filter(|i| !i.is_loopback() && i.oper_status == if_addrs::IfOperStatus::Up)
        .map(|i| format!("{}:{:?}:{:?}", i.name, i.index, i.addr))
        .collect();
    interfaces.sort();
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    interfaces.hash(&mut hash);
    Ok(format!("{:016x}", hash.finish()))
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaPeer {
    Direct {
        address: SocketAddr,
        certificate: Vec<u8>,
    },
    Iroh {
        endpoint_id: String,
        addresses: Vec<SocketAddr>,
        relays: Vec<String>,
    },
}
impl MediaPeer {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Direct {
                address,
                certificate,
            } => ensure!(
                address.port() != 0 && (100..=2048).contains(&certificate.len()),
                "invalid audio endpoint"
            ),
            Self::Iroh {
                endpoint_id,
                addresses,
                relays,
            } => {
                let _ = endpoint_id.parse::<iroh::EndpointId>()?;
                ensure!(
                    addresses.len() <= 16 && relays.len() <= 1,
                    "too many media addresses"
                );
                for address in addresses {
                    ensure!(usable_address(*address), "invalid Iroh media address");
                }
                for relay in relays {
                    let url = relay.parse::<iroh::RelayUrl>()?;
                    let host = url.host_str().unwrap_or("").trim_end_matches('.');
                    ensure!(
                        url.scheme() == "https"
                            && host.ends_with(".relay.n0.iroh.link")
                            && url.port_or_known_default() == Some(443)
                            && url.username().is_empty()
                            && url.password().is_none(),
                        "unsupported audio relay"
                    );
                }
            }
        };
        Ok(())
    }
}
fn usable_address(addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_broadcast()
                && (!ip.is_loopback() || cfg!(test) || local_fixture())
        }
        IpAddr::V6(ip) => {
            !ip.is_unspecified()
                && !ip.is_multicast()
                && !ip.is_unicast_link_local()
                && (!ip.is_loopback() || cfg!(test) || local_fixture())
        }
    }
}
pub enum PreparedMedia {
    Direct {
        identity: transport::Identity,
        socket: UdpSocket,
        path: MediaPath,
    },
    Iroh {
        endpoint: iroh::Endpoint,
        path: MediaPath,
        selector: Arc<AudioPathSelector>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupStage {
    Validation,
    QuicHandshake,
    SessionConfirmation,
    Ready,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConnectionSetup {
    pub stage: SetupStage,
    pub initiator: bool,
    pub elapsed_ms: u64,
    pub remote_ip_hints: u8,
    pub remote_relay_hints: u8,
    pub local_relay_advertised: bool,
}
#[derive(Debug)]
pub struct SetupFailure {
    pub setup: ConnectionSetup,
    source: anyhow::Error,
}
impl std::fmt::Display for SetupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "media setup {:?}: {}", self.setup.stage, self.source)
    }
}
impl std::error::Error for SetupFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}
impl PreparedMedia {
    pub async fn prepare(path: MediaPath) -> Result<(Self, MediaPeer)> {
        path.validate()?;
        match &path {
            MediaPath::Direct { path: lan, .. } => {
                let socket = lan.bind()?;
                let identity = transport::Identity::generate()?;
                let peer = MediaPeer::Direct {
                    address: socket.local_addr()?,
                    certificate: identity.certificate.clone(),
                };
                Ok((
                    Self::Direct {
                        identity,
                        socket,
                        path,
                    },
                    peer,
                ))
            }
            MediaPath::Iroh { .. } => {
                let transport = iroh_transport_config()?;
                let selector = Arc::new(AudioPathSelector::new());
                let builder = if local_fixture() {
                    iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                } else {
                    iroh::Endpoint::builder(iroh::endpoint::presets::N0)
                };
                let endpoint = builder
                    .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                    .alpns(vec![IROH_ALPN.to_vec()])
                    .transport_config(transport)
                    .path_selector(selector.clone())
                    .bind()
                    .await?;
                // A reachable direct Iroh path does not require a working relay.
                // Give publication a brief head start, then evaluate the actual path.
                if !local_fixture() {
                    let _ = tokio::time::timeout(Duration::from_secs(3), endpoint.online()).await;
                }
                let peer = iroh_peer(&endpoint);
                peer.validate()?;
                Ok((
                    Self::Iroh {
                        endpoint,
                        path,
                        selector,
                    },
                    peer,
                ))
            }
        }
    }
    pub async fn connect(
        self,
        peer: MediaPeer,
        receiver: bool,
        session: [u8; 16],
    ) -> Result<MediaSession> {
        let (ips, relays) = match &peer {
            MediaPeer::Direct { .. } => (1, 0),
            MediaPeer::Iroh {
                addresses, relays, ..
            } => (addresses.len().min(16) as u8, relays.len().min(1) as u8),
        };
        let mut setup = ConnectionSetup {
            stage: SetupStage::Validation,
            initiator: !receiver,
            elapsed_ms: 0,
            remote_ip_hints: ips,
            remote_relay_hints: relays,
            local_relay_advertised: matches!(&self,Self::Iroh{endpoint,..} if endpoint.addr().relay_urls().next().is_some()),
        };
        let started = std::time::Instant::now();
        let result = async {
            match &self {
                Self::Direct { path, .. } | Self::Iroh { path, .. } => path.validate()?,
            }
            peer.validate()?;
            setup.stage = SetupStage::QuicHandshake;
            let (connection, endpoint, path) = match (self, peer) {
                (
                    Self::Direct {
                        identity,
                        socket,
                        path,
                    },
                    MediaPeer::Direct {
                        address,
                        certificate,
                    },
                ) => {
                    if let MediaPath::Direct { path: lan, .. } = &path {
                        ensure!(
                            address.ip() == IpAddr::V4(lan.remote),
                            "audio peer address mismatch"
                        );
                    }
                    let endpoint = identity.endpoint(socket, &certificate, receiver)?;
                    let connection =
                        transport::connect(&endpoint, address, receiver, &certificate).await?;
                    (
                        MediaConnection::Direct(connection),
                        MediaEndpoint::Direct(endpoint),
                        path,
                    )
                }
                (
                    Self::Iroh {
                        endpoint,
                        path,
                        selector,
                    },
                    MediaPeer::Iroh {
                        endpoint_id,
                        addresses,
                        relays,
                    },
                ) => {
                    let id = endpoint_id.parse::<iroh::EndpointId>()?;
                    let mut addr = iroh::EndpointAddr::new(id);
                    for address in addresses {
                        // Silently skip proxy TUN/Fake-IP hints (e.g. 198.18.0.1) from
                        // un-updated peers instead of failing validation or dialing TUN.
                        if !is_proxy_tun_ip(address.ip()) {
                            addr = addr.with_ip_addr(address);
                        }
                    }
                    for relay in relays {
                        addr = addr.with_relay_url(relay.parse()?);
                    }
                    let connection = tokio::time::timeout(IROH_CONNECT_TIMEOUT, async {
                        if receiver {
                            loop {
                                let incoming = endpoint
                                    .accept()
                                    .await
                                    .ok_or_else(|| anyhow!("Iroh media endpoint closed"))?;
                                let connection = incoming.await?;
                                if connection.remote_id() == id {
                                    break Ok::<_, anyhow::Error>(connection);
                                }
                                connection.close(0u32.into(), b"identity mismatch");
                            }
                        } else {
                            Ok(endpoint.connect(addr, IROH_ALPN).await?)
                        }
                    })
                    .await
                    .map_err(|_| anyhow!("Iroh media handshake timed out"))??;
                    ensure!(connection.remote_id() == id, "Iroh media identity mismatch");
                    (
                        MediaConnection::Iroh(connection),
                        MediaEndpoint::Iroh { endpoint, selector },
                        path,
                    )
                }
                _ => bail!("audio media transport mismatch"),
            };
            ensure!(
                connection
                    .max_datagram_size()
                    .is_some_and(|size| size >= MAX_DATAGRAM),
                "audio DATAGRAM unsupported"
            );
            setup.stage = SetupStage::SessionConfirmation;
            connection.confirm(session, receiver).await?;
            setup.stage = SetupStage::Ready;
            Ok(MediaSession {
                connection,
                endpoint,
                path,
                setup: setup.clone(),
            })
        }
        .await;
        setup.elapsed_ms = started.elapsed().as_millis() as u64;
        match result {
            Ok(mut media) => {
                media.setup = setup;
                Ok(media)
            }
            Err(source) => Err(SetupFailure { setup, source }.into()),
        }
    }
}
fn iroh_peer(endpoint: &iroh::Endpoint) -> MediaPeer {
    let addr = endpoint.addr();
    if local_fixture() {
        let port = addr
            .ip_addrs()
            .find(|a| a.is_ipv4())
            .or_else(|| addr.ip_addrs().next())
            .expect("bound endpoint address")
            .port();
        return MediaPeer::Iroh {
            endpoint_id: endpoint.id().to_string(),
            addresses: vec![SocketAddr::from(([127, 0, 0, 1], port))],
            relays: vec![],
        };
    }
    MediaPeer::Iroh {
        endpoint_id: endpoint.id().to_string(),
        addresses: addr
            .ip_addrs()
            .copied()
            .filter(|a| usable_address(*a) && !is_proxy_tun_ip(a.ip()))
            .take(16)
            .collect(),
        relays: addr.relay_urls().take(1).map(ToString::to_string).collect(),
    }
}
pub enum MediaConnection {
    Direct(quinn::Connection),
    Iroh(iroh::endpoint::Connection),
}
/// QUIC protocol counters, not proof of a packet reaching the physical wire.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DatagramCounters {
    pub udp_tx: u64,
    pub udp_rx: u64,
    pub datagram_tx: u64,
    pub datagram_rx: u64,
    pub lost_packets: u64,
    pub send_buffer_space_bytes: usize,
}
impl MediaConnection {
    pub fn rtt_ms(&self) -> Option<f64> {
        match self {
            Self::Direct(c) => Some(c.rtt().as_secs_f64() * 1000.),
            Self::Iroh(c) => c
                .paths()
                .iter()
                .find(|p| p.is_selected())
                .and_then(|p| c.rtt(p.id()))
                .map(|d| d.as_secs_f64() * 1000.),
        }
    }
    pub fn datagram_counters(&self) -> DatagramCounters {
        match self {
            Self::Direct(c) => {
                let s = c.stats();
                DatagramCounters {
                    udp_tx: s.udp_tx.datagrams,
                    udp_rx: s.udp_rx.datagrams,
                    datagram_tx: s.frame_tx.datagram,
                    datagram_rx: s.frame_rx.datagram,
                    lost_packets: s.path.lost_packets,
                    send_buffer_space_bytes: c.datagram_send_buffer_space(),
                }
            }
            Self::Iroh(c) => {
                let s = c.stats();
                DatagramCounters {
                    udp_tx: s.udp_tx.datagrams,
                    udp_rx: s.udp_rx.datagrams,
                    datagram_tx: s.frame_tx.datagram,
                    datagram_rx: s.frame_rx.datagram,
                    lost_packets: s.lost_packets,
                    send_buffer_space_bytes: c.datagram_send_buffer_space(),
                }
            }
        }
    }
    /// Free application DATAGRAM send-buffer bytes, not packet age or physical delivery.
    pub fn datagram_send_buffer_space(&self) -> usize {
        match self {
            Self::Direct(c) => c.datagram_send_buffer_space(),
            Self::Iroh(c) => c.datagram_send_buffer_space(),
        }
    }
    pub fn max_datagram_size(&self) -> Option<usize> {
        match self {
            Self::Direct(c) => c.max_datagram_size(),
            Self::Iroh(c) => c.max_datagram_size(),
        }
    }
    pub fn send_datagram(&self, data: bytes::Bytes) -> Result<()> {
        match self {
            Self::Direct(c) => c.send_datagram(data)?,
            Self::Iroh(c) => c.send_datagram(data)?,
        };
        Ok(())
    }
    pub async fn read_datagram(&self) -> Result<bytes::Bytes> {
        let result = match self {
            Self::Direct(c) => c.read_datagram().await.map_err(|_| ()),
            Self::Iroh(c) => c.read_datagram().await.map_err(|_| ()),
        };
        match result {
            Ok(data) => Ok(data),
            Err(()) => anyhow::bail!("media receive ended: {}", self.closed().await),
        }
    }
    /// Preserve the transport's typed closure category without peer reason text.
    pub async fn closed(&self) -> &'static str {
        macro_rules! code {
            ($error:expr) => {
                match $error {
                    VersionMismatch => "media_version_mismatch",
                    TransportError(_) => "media_transport_error",
                    ConnectionClosed(_) => "media_peer_transport_close",
                    ApplicationClosed(_) => "media_peer_close",
                    Reset => "media_reset",
                    TimedOut => "media_timeout",
                    LocallyClosed => "media_local_close",
                    CidsExhausted => "media_cids_exhausted",
                }
            };
        }
        match self {
            Self::Direct(c) => {
                use quinn::ConnectionError::*;
                code!(c.closed().await)
            }
            Self::Iroh(c) => {
                use iroh::endpoint::ConnectionError::*;
                code!(c.closed().await)
            }
        }
    }
    pub fn close(&self) {
        match self {
            Self::Direct(c) => c.close(0u32.into(), b"audio ended"),
            Self::Iroh(c) => c.close(0u32.into(), b"audio ended"),
        }
    }
    pub fn path_marker(&self) -> String {
        match self {
            Self::Direct(c) => format!("direct:{}", c.remote_address()),
            Self::Iroh(c) => c
                .paths()
                .iter()
                .find(|p| p.is_selected())
                .map(|p| {
                    format!(
                        "iroh:{}:{:?}:{:?}",
                        if p.is_relay() { "relay" } else { "direct" },
                        p.remote_addr(),
                        p.local_addr()
                    )
                })
                .unwrap_or_else(|| "iroh:pending".into()),
        }
    }
    pub fn transport_label(&self) -> &'static str {
        match self {
            Self::Direct(_) => "lan",
            Self::Iroh(connection) => {
                match connection.paths().iter().find(|path| path.is_selected()) {
                    Some(path) if path.is_relay() => "iroh_relay",
                    Some(_) => "iroh_direct",
                    None => "unknown",
                }
            }
        }
    }
    async fn confirm(&self, session: [u8; 16], receiver: bool) -> Result<()> {
        let mut ready = b"TSA2-network-ready".to_vec();
        ready.extend_from_slice(&session);
        tokio::time::timeout(Duration::from_secs(4), async {
            match self {
                Self::Direct(c) => {
                    if receiver {
                        let mut stream = c.open_uni().await?;
                        stream.write_all(&ready).await?;
                        stream.finish()?;
                    } else {
                        ensure!(
                            c.accept_uni().await?.read_to_end(64).await? == ready,
                            "audio session confirmation mismatch"
                        );
                    }
                }
                Self::Iroh(c) => {
                    if receiver {
                        let mut stream = c.open_uni().await?;
                        stream.write_all(&ready).await?;
                        stream.finish()?;
                    } else {
                        ensure!(
                            c.accept_uni().await?.read_to_end(64).await? == ready,
                            "audio session confirmation mismatch"
                        );
                    }
                }
            };
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(())
    }
}
enum MediaEndpoint {
    Direct(quinn::Endpoint),
    Iroh {
        endpoint: iroh::Endpoint,
        selector: Arc<AudioPathSelector>,
    },
}
pub struct MediaSession {
    pub connection: MediaConnection,
    endpoint: MediaEndpoint,
    pub path: MediaPath,
    pub setup: ConnectionSetup,
}
impl MediaSession {
    /// Pin Iroh path selection to the admitted `path_marker()` so background
    /// holepunching / RTT jitter will not migrate away from a healthy active path.
    pub fn lock_selected_route(&self, marker: &str) {
        if let MediaEndpoint::Iroh { selector, .. } = &self.endpoint {
            selector.lock_marker(marker);
        }
    }
    pub async fn close(&self) {
        self.connection.close();
        match &self.endpoint {
            MediaEndpoint::Direct(e) => e.close(0u32.into(), b"audio ended"),
            MediaEndpoint::Iroh { endpoint, .. } => endpoint.close().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn routes_compatible_matches_real_iroh_path_marker_port_refresh_and_rejects_ip_change() {
        let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .transport_config(iroh_transport_config().unwrap())
            .bind()
            .await
            .unwrap();
        let server = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .alpns(vec![IROH_ALPN.to_vec()])
            .transport_config(iroh_transport_config().unwrap())
            .bind()
            .await
            .unwrap();
        let address = server
            .addr()
            .ip_addrs()
            .find(|a| a.is_ipv4())
            .copied()
            .unwrap();
        let peer = iroh::EndpointAddr::new(server.id())
            .with_ip_addr(SocketAddr::from(([127, 0, 0, 1], address.port())));
        let (connected, accepted) = tokio::join!(client.connect(peer, IROH_ALPN), async {
            server.accept().await.unwrap().await
        });
        let conn = MediaConnection::Iroh(connected.unwrap());
        let _server_conn = accepted.unwrap();
        let real_marker = conn.path_marker();
        assert!(
            real_marker.starts_with("iroh:direct:Ip("),
            "unexpected real Iroh marker: {real_marker}"
        );
        // Replace ONLY the remote UDP port on the real Iroh 1.1 marker (`Ip(Some(...))` local form).
        let old_port = format!(":{})", address.port());
        let new_port = format!(":{})", address.port().wrapping_add(1).max(1024));
        let port_refreshed = real_marker.replacen(&old_port, &new_port, 1);
        assert_ne!(real_marker, port_refreshed);
        assert!(
            routes_compatible(&real_marker, &port_refreshed),
            "expected port refresh to be compatible: {real_marker} -> {port_refreshed}"
        );
        let different_ip = real_marker.replacen("127.0.0.1:", "127.0.0.2:", 1);
        assert!(
            !routes_compatible(&real_marker, &different_ip),
            "different remote IP must not be compatible: {real_marker} -> {different_ip}"
        );
        conn.close();
        client.close().await;
        server.close().await;
    }

    #[test]
    fn routes_compatible_allows_iroh_nat_port_refresh_only() {
        assert!(!routes_compatible("iroh:pending", "iroh:pending"));
        assert!(routes_compatible(
            "iroh:direct:Ip(198.51.100.2:41000):Ip(Some(192.168.1.10))",
            "iroh:direct:Ip(198.51.100.2:41005):Ip(Some(192.168.1.10))"
        ));
        assert!(routes_compatible(
            "iroh:direct:Ip(198.51.100.2:41000):Ip(None)",
            "iroh:direct:Ip(198.51.100.2:41005):Ip(None)"
        ));
        assert!(routes_compatible(
            "iroh:direct:Ip([2001:db8::1]:41000):Ip(Some(2001:db8::2))",
            "iroh:direct:Ip([2001:db8::1]:41999):Ip(Some(2001:db8::2))"
        ));
        assert!(!routes_compatible(
            "iroh:direct:Ip(198.51.100.2:41000):Ip(Some(192.168.1.10))",
            "iroh:direct:Ip(203.0.113.9:41000):Ip(Some(192.168.1.10))"
        ));
        assert!(!routes_compatible(
            "iroh:direct:Ip(198.51.100.2:41000):Ip(Some(192.168.1.10))",
            "iroh:relay:Relay(https://use1-1.relay.n0.iroh.link/):Relay(https://use1-1.relay.n0.iroh.link/)"
        ));
        assert!(!routes_compatible(
            "direct:192.168.1.5:5000",
            "direct:192.168.1.5:5001"
        ));
    }

    #[tokio::test]
    async fn cold_receiver_gets_the_full_iroh_handshake_budget() {
        let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .transport_config(iroh_transport_config().unwrap())
            .bind()
            .await
            .unwrap();
        let server = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .alpns(vec![IROH_ALPN.to_vec()])
            .transport_config(iroh_transport_config().unwrap())
            .bind()
            .await
            .unwrap();
        let address = server
            .addr()
            .ip_addrs()
            .find(|a| a.is_ipv4())
            .copied()
            .unwrap();
        let peer = iroh::EndpointAddr::new(server.id())
            .with_ip_addr(SocketAddr::from(([127, 0, 0, 1], address.port())));
        let connect = async { client.connect(peer, IROH_ALPN).await };
        let accept = async {
            // Model a cold receiver whose handshake processing is delayed.
            tokio::time::sleep(Duration::from_secs(4)).await;
            server.accept().await.unwrap().await
        };
        let (connected, accepted) = tokio::time::timeout(IROH_CONNECT_TIMEOUT, async {
            tokio::join!(connect, accept)
        })
        .await
        .unwrap();
        assert!(
            connected.is_ok(),
            "client expired before the application handshake budget: {connected:?}"
        );
        assert!(
            accepted.is_ok(),
            "cold server handshake failed: {accepted:?}"
        );
        client.close().await;
        server.close().await;
    }
    #[tokio::test]
    async fn unreachable_iroh_handshake_stays_bounded_and_reports_its_stage() {
        let client = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .transport_config(iroh_transport_config().unwrap())
            .bind()
            .await
            .unwrap();
        let server = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .alpns(vec![IROH_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let port = server
            .addr()
            .ip_addrs()
            .find(|a| a.is_ipv4())
            .unwrap()
            .port();
        let peer = MediaPeer::Iroh {
            endpoint_id: server.id().to_string(),
            addresses: vec![SocketAddr::from(([127, 0, 0, 1], port))],
            relays: vec![],
        };
        let path = MediaPath::Iroh {
            environment: "isolated".into(),
        };
        let result = tokio::time::timeout(
            Duration::from_secs(14),
            PreparedMedia::Iroh {
                endpoint: client,
                path,
                selector: Arc::new(AudioPathSelector::new()),
            }
            .connect(peer, false, [7; 16]),
        )
        .await
        .unwrap();
        let error = match result {
            Ok(_) => panic!("unaccepted connection succeeded"),
            Err(e) => e,
        };
        let failure = error.downcast_ref::<SetupFailure>().unwrap();
        assert!(matches!(failure.setup.stage, SetupStage::QuicHandshake));
        assert!(failure.setup.initiator);
        assert_eq!(failure.setup.remote_ip_hints, 1);
        assert_eq!(failure.setup.remote_relay_hints, 0);
        assert!((11000..14000).contains(&failure.setup.elapsed_ms));
        let evidence = serde_json::to_string(&failure.setup).unwrap();
        assert!(!evidence.contains("127.0.0.1") && !evidence.contains(&server.id().to_string()));
        server.close().await;
    }
    #[test]
    fn unrelated_interface_change_does_not_end_selected_iroh_stream() {
        let path = MediaPath::Iroh {
            environment: "previous-interface-snapshot".into(),
        };
        let direct = "iroh:direct:peer:local";
        assert!(path
            .validate_selected_route("iroh:pending", "iroh:pending")
            .is_err());
        assert!(path.validate_selected_route(direct, direct).is_ok());
        assert!(path
            .validate_selected_route(direct, "iroh:relay:peer:relay")
            .is_err());
        assert!(path
            .validate_selected_route(direct, "iroh:direct:peer:new-local")
            .is_err());
    }
    #[tokio::test]
    async fn ephemeral_iroh_media_is_pinned_and_preflight_captures_no_audio() {
        let a = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .alpns(vec![IROH_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        let b = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .alpns(vec![IROH_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        fn peer(e: &iroh::Endpoint) -> MediaPeer {
            MediaPeer::Iroh {
                endpoint_id: e.id().to_string(),
                addresses: vec![SocketAddr::from((
                    [127, 0, 0, 1],
                    e.addr().ip_addrs().next().unwrap().port(),
                ))],
                relays: vec![],
            }
        }
        let pa = peer(&a);
        let pb = peer(&b);
        let path = MediaPath::Iroh {
            // A stale host-wide adapter snapshot must not prevent a real,
            // unchanged media path from completing its measured handshake.
            environment: "old-interface-snapshot".into(),
        };
        let (a, b) = tokio::join!(
            PreparedMedia::Iroh {
                endpoint: a,
                path: path.clone(),
                selector: Arc::new(AudioPathSelector::new()),
            }
            .connect(pb, false, [1; 16]),
            PreparedMedia::Iroh {
                endpoint: b,
                path,
                selector: Arc::new(AudioPathSelector::new()),
            }
            .connect(pa, true, [1; 16])
        );
        let a = a.unwrap();
        let b = b.unwrap();
        let (qa, qb) = tokio::join!(
            crate::quality::measure(&a.connection, [1; 16]),
            crate::quality::measure(&b.connection, [1; 16])
        );
        let qa = qa.unwrap();
        let qb = qb.unwrap();
        assert!(qa.assess().passed, "{qa:?}");
        assert!(qb.assess().passed, "{qb:?}");
        a.path
            .validate_selected_route(&a.connection.path_marker(), &a.connection.path_marker())
            .unwrap();
        a.connection
            .send_datagram(bytes::Bytes::from_static(b"audio-after-quality"))
            .unwrap();
        assert_eq!(
            b.connection.read_datagram().await.unwrap().as_ref(),
            b"audio-after-quality"
        );
        a.connection.close();
        assert_eq!(a.connection.closed().await, "media_local_close");
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), b.connection.closed())
                .await
                .unwrap(),
            "media_peer_close"
        );
        a.close().await;
        b.close().await;
    }
    #[test]
    fn rejects_unapproved_relays_and_oversized_descriptors() {
        let key = iroh::SecretKey::generate().public().to_string();
        assert!(MediaPeer::Iroh {
            endpoint_id: key.clone(),
            addresses: vec![],
            relays: vec!["http://127.0.0.1/".into()]
        }
        .validate()
        .is_err());
        assert!(MediaPeer::Iroh {
            endpoint_id: key,
            addresses: vec!["255.255.255.255:1".parse().unwrap()],
            relays: vec![]
        }
        .validate()
        .is_err());
    }

    #[test]
    fn proxy_tun_detection_and_local_ip_resolution_work_as_expected() {
        assert!(is_proxy_tun_ip("198.18.0.1".parse().unwrap()));
        assert!(is_proxy_tun_ip("198.19.255.254".parse().unwrap()));
        assert!(is_proxy_tun_ip("::ffff:198.18.0.1".parse().unwrap()));
        assert!(!is_proxy_tun_ip("198.20.0.1".parse().unwrap()));
        assert!(!is_proxy_tun_ip("10.29.185.108".parse().unwrap()));
        assert!(!is_proxy_tun_ip("100.93.125.91".parse().unwrap()));

        assert!(is_proxy_tun_marker(
            "iroh:direct:Ip(59.64.129.63:58034):Ip(Some(198.18.0.1))"
        ));
        assert!(is_proxy_tun_marker(
            "iroh:direct:Ip(198.18.0.1:58034):Ip(None)"
        ));
        assert!(!is_proxy_tun_marker(
            "iroh:direct:Ip(10.29.25.5:58034):Ip(Some(10.29.185.108))"
        ));

        // Same remote IP transitioning between local Ip(None) and Ip(Some(local)) is compatible.
        assert!(routes_compatible(
            "iroh:direct:Ip(10.29.25.5:58034):Ip(None)",
            "iroh:direct:Ip(10.29.25.5:58034):Ip(Some(10.29.185.108))"
        ));
        assert!(routes_compatible(
            "iroh:direct:Ip(10.29.25.5:58034):Ip(Some(10.29.185.108))",
            "iroh:direct:Ip(10.29.25.5:58099):Ip(None)"
        ));
        // Different local IPs on same remote IP remain incompatible.
        assert!(!routes_compatible(
            "iroh:direct:Ip(10.29.25.5:58034):Ip(Some(10.29.185.108))",
            "iroh:direct:Ip(10.29.25.5:58034):Ip(Some(198.18.0.1))"
        ));
    }

    #[test]
    fn audio_path_selector_prioritizes_non_tun_direct_and_pins_locked_route() {
        let lan = FourTuple::new(
            Addr::Ip("10.29.25.5:58034".parse().unwrap()),
            LocalTransportAddr::Ip(Some("10.29.185.108".parse().unwrap())),
        );
        let tailscale = FourTuple::new(
            Addr::Ip("100.108.255.2:58034".parse().unwrap()),
            LocalTransportAddr::Ip(Some("100.93.125.91".parse().unwrap())),
        );
        let public_direct = FourTuple::new(
            Addr::Ip("59.64.129.63:58034".parse().unwrap()),
            LocalTransportAddr::Ip(Some("10.29.185.108".parse().unwrap())),
        );
        let tun_direct = FourTuple::new(
            Addr::Ip("59.64.129.63:58034".parse().unwrap()),
            LocalTransportAddr::Ip(Some("198.18.0.1".parse().unwrap())),
        );
        let relay = FourTuple::from_remote(Addr::Relay(
            "https://usw1-1.relay.n0.iroh.link/".parse().unwrap(),
            iroh::SecretKey::generate().public(),
        ));

        // Tier ordering: LAN (0) < Tailscale (1) < Public (2) < TUN (3) < Relay (4).
        assert_eq!(iroh_path_tier(&lan), 0);
        assert_eq!(iroh_path_tier(&tailscale), 1);
        assert_eq!(iroh_path_tier(&public_direct), 2);
        assert_eq!(iroh_path_tier(&tun_direct), 3);
        assert_eq!(iroh_path_tier(&relay), 4);

        // Unlocked: LAN beats Tailscale, Public, TUN, and Relay even with slightly higher RTT.
        let candidates = [
            (&relay, Duration::from_millis(120)),
            (&tun_direct, Duration::from_millis(5)),
            (&public_direct, Duration::from_millis(6)),
            (&tailscale, Duration::from_millis(7)),
            (&lan, Duration::from_millis(11)),
        ];
        assert_eq!(
            AudioPathSelector::select_index(None, Some(&tun_direct), &candidates),
            Some(4)
        );

        // Locked onto Tailscale: refuses to switch to LAN even when LAN is faster.
        let locked = LockedIrohRoute::from_marker(
            "iroh:direct:Ip(100.108.255.2:58034):Ip(Some(100.93.125.91))",
        )
        .unwrap();
        let faster_lan = [
            (&tailscale, Duration::from_millis(12)),
            (&lan, Duration::from_millis(2)),
        ];
        assert_eq!(
            AudioPathSelector::select_index(Some(&locked), Some(&tailscale), &faster_lan),
            None
        );

        // Locked onto Tailscale, NAT port refreshed: stays on Tailscale (re-selects refreshed tuple).
        let tailscale_refreshed = FourTuple::new(
            Addr::Ip("100.108.255.2:59000".parse().unwrap()),
            LocalTransportAddr::Ip(Some("100.93.125.91".parse().unwrap())),
        );
        let after_port_refresh = [
            (&tailscale_refreshed, Duration::from_millis(12)),
            (&lan, Duration::from_millis(2)),
        ];
        assert_eq!(
            AudioPathSelector::select_index(Some(&locked), Some(&tailscale), &after_port_refresh),
            Some(0)
        );

        // Locked path genuinely gone: falls back cleanly to best tier (LAN over TUN/Relay).
        let fallback = [
            (&relay, Duration::from_millis(100)),
            (&tun_direct, Duration::from_millis(8)),
            (&lan, Duration::from_millis(12)),
        ];
        assert_eq!(
            AudioPathSelector::select_index(Some(&locked), Some(&tailscale), &fallback),
            Some(2)
        );
    }
}
