//! Bounded in-memory LAN unicast hint store for environments where L2 broadcast
//! and mDNS multicast are suppressed (e.g., campus or enterprise Wi-Fi VLANs).
//!
//! Hints come from two strictly separated sources:
//! 1. **Authenticated peer hints**: LAN IPv4 addresses advertised by a trusted,
//!    Noise-authenticated peer after handshake verification. These never
//!    persist directly to settings until a LAN connection itself is
//!    authenticated.
//! 2. **Manual probe targets**: IPv4 addresses explicitly entered by the user
//!    for unicast discovery. Bounded in count and TTL-expired so manually
//!    discovered devices remain visible across refresh ticks without modifying
//!    persisted trust state.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, SystemTime};

use super::directory::{is_tailscale_address, source_matches_mode};
use super::types::{ConnectionInterface, ConnectionMode};

/// Maximum LAN IPv4 addresses accepted per authenticated peer.
pub const MAX_HINTS_PER_PEER: usize = 4;
/// Maximum number of distinct authenticated peers tracked in memory.
pub const MAX_TRACKED_PEERS: usize = 64;
/// Maximum number of user-supplied manual LAN probe targets retained in memory.
pub const MAX_MANUAL_TARGETS: usize = 32;
/// How long a manually probed LAN IP remains included in periodic LAN discovery.
pub const MANUAL_TARGET_TTL: Duration = Duration::from_secs(15 * 60);
pub const AUTHENTICATED_HINT_TTL: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, thiserror::Error)]
pub enum ManualLanProbeError {
    #[error("{0}")]
    InvalidArgument(String),
    #[error("No TailSync device responded at {0}")]
    NoResponse(Ipv4Addr),
    #[error("{0}")]
    Unavailable(String),
}

/// Filter an advertised LAN IP list down to safe, deduplicated, non-local IPv4
/// LAN addresses suitable for unicast UDP discovery probes.
pub fn filter_advertised_lan_ipv4s<'a>(
    advertised: impl IntoIterator<Item = &'a str>,
    local_ips: &HashSet<IpAddr>,
) -> Vec<Ipv4Addr> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in advertised {
        let trimmed = raw.trim();
        let Ok(IpAddr::V4(ip)) = trimmed.parse::<IpAddr>() else {
            continue;
        };
        let addr = IpAddr::V4(ip);
        if ip.is_loopback()
            || ip.is_unspecified()
            || ip.is_multicast()
            || ip.is_broadcast()
            || is_tailscale_address(addr)
            || !source_matches_mode(addr, "lan_only")
            || local_ips.contains(&addr)
        {
            continue;
        }
        if seen.insert(ip) {
            out.push(ip);
            if out.len() >= MAX_HINTS_PER_PEER {
                break;
            }
        }
    }
    out
}

/// Validate a user-entered IP address for manual LAN unicast discovery.
pub fn parse_manual_lan_probe_ip(input: &str, mode: &str) -> Result<Ipv4Addr, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Enter a LAN IPv4 address (for example, 10.29.25.5)".to_string());
    }
    if !ConnectionMode::parse(mode).is_some_and(|parsed| parsed.allows(ConnectionInterface::Lan)) {
        return Err(
            "Manual LAN IP discovery is only available in Auto or LAN-only mode".to_string(),
        );
    }
    if trimmed.contains('%') {
        return Err(
            "Scoped IPv6 addresses are not supported; enter the peer's LAN IPv4 address"
                .to_string(),
        );
    }
    let ip: IpAddr = trimmed
        .parse()
        .map_err(|_| format!("Invalid IP address: {trimmed}"))?;
    let IpAddr::V4(v4) = ip else {
        return Err("Enter an IPv4 LAN address (IPv6 UDP discovery is not supported)".to_string());
    };
    if v4.is_loopback() || v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast() {
        return Err(format!("Address {v4} is not a usable peer LAN address"));
    }
    if is_tailscale_address(ip) {
        return Err(format!(
            "Address {v4} is a Tailscale address, not a LAN IPv4 address"
        ));
    }
    if !source_matches_mode(ip, "lan_only") {
        return Err(format!(
            "Address {v4} is outside private/link-local LAN ranges"
        ));
    }
    Ok(v4)
}

#[derive(Debug, Default)]
pub struct LanHintStore {
    authenticated: HashMap<String, (Vec<Ipv4Addr>, SystemTime)>,
    manual: HashMap<Ipv4Addr, SystemTime>,
    generation: u64,
}

impl LanHintStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.authenticated.clear();
        self.manual.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Record LAN IPv4 hints received from a Noise-authenticated trusted peer.
    /// Returns `true` when the peer's hint set changed.
    pub fn record_authenticated(
        &mut self,
        hostname: &str,
        advertised: &[String],
        local_ips: &HashSet<IpAddr>,
    ) -> bool {
        self.record_authenticated_at(hostname, advertised, local_ips, SystemTime::now())
    }

    fn record_authenticated_at(
        &mut self,
        hostname: &str,
        advertised: &[String],
        local_ips: &HashSet<IpAddr>,
        now: SystemTime,
    ) -> bool {
        self.authenticated
            .retain(|_, (_, seen_at)| is_fresh(now, *seen_at, AUTHENTICATED_HINT_TTL));
        let hostname = hostname.trim();
        if hostname.is_empty() {
            return false;
        }
        let filtered =
            filter_advertised_lan_ipv4s(advertised.iter().map(String::as_str), local_ips);
        if filtered.is_empty() {
            return self.authenticated.remove(hostname).is_some();
        }
        if let Some((existing, seen_at)) = self.authenticated.get_mut(hostname) {
            let changed = existing != &filtered;
            *existing = filtered;
            *seen_at = now;
            return changed;
        } else if self.authenticated.len() >= MAX_TRACKED_PEERS {
            // Bounded capacity: do not grow unboundedly; evict an arbitrary entry only
            // if we are at the cap. Real deployments have a handful of paired peers.
            if let Some(oldest) = self
                .authenticated
                .iter()
                .min_by_key(|(_, (_, seen_at))| *seen_at)
                .map(|(hostname, _)| hostname.clone())
            {
                self.authenticated.remove(&oldest);
            }
        }
        self.authenticated
            .insert(hostname.to_string(), (filtered, now));
        true
    }

    /// Remove any in-memory LAN hints for a forgotten or revoked peer.
    pub fn clear_peer(&mut self, hostname: &str) {
        self.authenticated.remove(hostname);
    }

    /// Return the current authenticated LAN IPv4 hints for one peer.
    pub fn peer_hints(&self, hostname: &str) -> Vec<Ipv4Addr> {
        self.peer_hints_at(hostname, SystemTime::now())
    }

    fn peer_hints_at(&self, hostname: &str, now: SystemTime) -> Vec<Ipv4Addr> {
        self.authenticated
            .get(hostname)
            .filter(|(_, seen_at)| is_fresh(now, *seen_at, AUTHENTICATED_HINT_TTL))
            .map(|(ips, _)| ips.clone())
            .unwrap_or_default()
    }

    /// Remember a manually probed LAN IPv4 target for periodic LAN discovery.
    pub fn record_manual_target(&mut self, ip: Ipv4Addr, now: SystemTime) {
        self.prune_manual(now);
        if !self.manual.contains_key(&ip) && self.manual.len() >= MAX_MANUAL_TARGETS {
            if let Some((oldest_ip, _)) = self
                .manual
                .iter()
                .min_by_key(|(_, seen_at)| **seen_at)
                .map(|(ip, seen_at)| (*ip, *seen_at))
            {
                self.manual.remove(&oldest_ip);
            }
        }
        self.manual.insert(ip, now);
    }

    /// Collect all live unicast LAN probe targets (authenticated peer hints +
    /// non-expired manual probe targets), excluding this device's own IPs.
    pub fn all_probe_targets(
        &mut self,
        local_ips: &HashSet<IpAddr>,
        now: SystemTime,
    ) -> Vec<Ipv4Addr> {
        self.prune_manual(now);
        let mut seen = HashSet::new();
        let mut targets = Vec::new();
        self.authenticated
            .retain(|_, (_, seen_at)| is_fresh(now, *seen_at, AUTHENTICATED_HINT_TTL));
        for (ips, _) in self.authenticated.values() {
            for &ip in ips {
                if !local_ips.contains(&IpAddr::V4(ip)) && seen.insert(ip) {
                    targets.push(ip);
                }
            }
        }
        for &ip in self.manual.keys() {
            if !local_ips.contains(&IpAddr::V4(ip)) && seen.insert(ip) {
                targets.push(ip);
            }
        }
        targets.sort();
        targets
    }

    fn prune_manual(&mut self, now: SystemTime) {
        self.manual
            .retain(|_, seen_at| is_fresh(now, *seen_at, MANUAL_TARGET_TTL));
    }
}

fn is_fresh(now: SystemTime, seen_at: SystemTime, ttl: Duration) -> bool {
    now.duration_since(seen_at).unwrap_or_default() < ttl
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_lan_filter_keeps_private_v4_and_drops_invalid_local_and_tailscale() {
        let local = HashSet::from([IpAddr::V4(Ipv4Addr::new(10, 29, 110, 27))]);
        let input = [
            "10.29.110.27",  // local self -> drop
            "100.108.255.2", // tailscale CGNAT -> drop
            "8.8.8.8",       // public -> drop
            "127.0.0.1",     // loopback -> drop
            "255.255.255.255",
            "fe80::1",      // ipv6 -> drop
            "10.29.25.5",   // valid
            "10.29.25.5",   // duplicate
            "192.168.1.20", // valid
            "172.16.0.4",   // valid
            "169.254.1.2",  // valid link-local
            "10.0.0.9",     // capped by MAX_HINTS_PER_PEER
        ];
        assert_eq!(
            filter_advertised_lan_ipv4s(input, &local),
            vec![
                Ipv4Addr::new(10, 29, 25, 5),
                Ipv4Addr::new(192, 168, 1, 20),
                Ipv4Addr::new(172, 16, 0, 4),
                Ipv4Addr::new(169, 254, 1, 2),
            ]
        );
    }

    #[test]
    fn manual_lan_probe_parser_enforces_mode_and_private_v4_bounds() {
        assert_eq!(
            parse_manual_lan_probe_ip(" 10.29.25.5 ", "auto").unwrap(),
            Ipv4Addr::new(10, 29, 25, 5)
        );
        assert_eq!(
            parse_manual_lan_probe_ip("192.168.1.12", "lan_only").unwrap(),
            Ipv4Addr::new(192, 168, 1, 12)
        );
        assert!(parse_manual_lan_probe_ip("10.29.25.5", "iroh_only").is_err());
        assert!(parse_manual_lan_probe_ip("10.29.25.5", "tailscale_only").is_err());
        assert!(parse_manual_lan_probe_ip("100.108.255.2", "auto").is_err());
        assert!(parse_manual_lan_probe_ip("8.8.8.8", "auto").is_err());
        assert!(parse_manual_lan_probe_ip("127.0.0.1", "auto").is_err());
        assert!(parse_manual_lan_probe_ip("fe80::1", "auto").is_err());
        assert!(parse_manual_lan_probe_ip("", "auto").is_err());
    }

    #[test]
    fn hint_store_tracks_authenticated_and_expiring_manual_targets() {
        let mut store = LanHintStore::new();
        let local = HashSet::from([IpAddr::V4(Ipv4Addr::new(10, 29, 110, 27))]);
        let t0 = SystemTime::now();

        assert!(store.record_authenticated("DESKTOP-V62KRAF", &["10.29.25.5".to_string()], &local,));
        // Recording identical hints is idempotent.
        assert!(!store.record_authenticated(
            "DESKTOP-V62KRAF",
            &["10.29.25.5".to_string()],
            &local,
        ));
        assert_eq!(
            store.peer_hints("DESKTOP-V62KRAF"),
            vec![Ipv4Addr::new(10, 29, 25, 5)]
        );

        store.record_manual_target(Ipv4Addr::new(10, 29, 88, 17), t0);
        assert_eq!(
            store.all_probe_targets(&local, t0),
            vec![Ipv4Addr::new(10, 29, 25, 5), Ipv4Addr::new(10, 29, 88, 17)]
        );

        // After TTL, manual targets expire while authenticated hints remain.
        let later = t0 + MANUAL_TARGET_TTL + Duration::from_secs(1);
        assert_eq!(
            store.all_probe_targets(&local, later),
            vec![Ipv4Addr::new(10, 29, 25, 5)]
        );

        // Clearing a forgotten peer removes its hints.
        store.clear_peer("DESKTOP-V62KRAF");
        assert!(store.peer_hints("DESKTOP-V62KRAF").is_empty());
        assert!(store.all_probe_targets(&local, later).is_empty());
    }

    #[test]
    fn manual_target_store_evicts_oldest_when_capped() {
        let mut store = LanHintStore::new();
        let local = HashSet::new();
        let t0 = SystemTime::now();
        for idx in 0..(MAX_MANUAL_TARGETS + 2) {
            let ip = Ipv4Addr::new(10, 29, 1, (idx + 1) as u8);
            store.record_manual_target(ip, t0 + Duration::from_secs(idx as u64));
        }
        let targets = store.all_probe_targets(&local, t0 + Duration::from_secs(60));
        assert_eq!(targets.len(), MAX_MANUAL_TARGETS);
        assert!(!targets.contains(&Ipv4Addr::new(10, 29, 1, 1)));
        assert!(!targets.contains(&Ipv4Addr::new(10, 29, 1, 2)));
        assert!(targets.contains(&Ipv4Addr::new(10, 29, 1, (MAX_MANUAL_TARGETS + 2) as u8)));
    }

    #[test]
    fn new_advertisement_replaces_and_can_withdraw_pre_dhcp_addresses() {
        let mut store = LanHintStore::new();
        let local = HashSet::new();
        let now = SystemTime::now();
        assert!(store.record_authenticated("peer", &["10.1.2.3".into()], &local));
        assert!(store.record_authenticated("peer", &["10.9.8.7".into()], &local));
        assert_eq!(
            store.all_probe_targets(&local, now),
            [Ipv4Addr::new(10, 9, 8, 7)]
        );
        assert!(store.record_authenticated("peer", &[], &local));
        assert!(store.all_probe_targets(&local, now).is_empty());
        assert!(!store.record_authenticated("peer", &[], &local));
    }

    #[test]
    fn clearing_for_a_mode_change_drops_both_sources_and_invalidates_inflight_probes() {
        let mut store = LanHintStore::new();
        let local = HashSet::new();
        let now = SystemTime::now();
        assert!(store.record_authenticated("peer", &["10.1.2.3".into()], &local));
        store.record_manual_target(Ipv4Addr::new(192, 168, 1, 4), now);
        let generation = store.generation();
        store.clear();
        assert_ne!(store.generation(), generation);
        assert!(store.peer_hints("peer").is_empty());
        assert!(store.all_probe_targets(&local, now).is_empty());
    }

    #[test]
    fn elapsed_wall_time_discards_only_stale_targets_and_repeat_advertisements_extend_lifetime() {
        let mut store = LanHintStore::new();
        let local = HashSet::new();
        let before_sleep = SystemTime::now();
        let now = before_sleep + AUTHENTICATED_HINT_TTL;
        let fresh = "10.3.4.5".parse().unwrap();
        let stale_manual = "10.1.2.4".parse().unwrap();
        assert!(store.record_authenticated_at("old", &["10.1.2.3".into()], &local, before_sleep));
        assert!(store.record_authenticated_at("live", &["10.3.4.5".into()], &local, before_sleep));
        assert!(!store.record_authenticated_at(
            "live",
            &["10.3.4.5".into()],
            &local,
            now - Duration::from_secs(1)
        ));
        store.record_manual_target(stale_manual, before_sleep);
        let fresh_manual = "10.1.2.6".parse().unwrap();
        store.record_manual_target(fresh_manual, now - Duration::from_secs(1));
        assert!(store.peer_hints_at("old", now).is_empty());
        assert_eq!(store.peer_hints_at("live", now), [fresh]);
        assert_eq!(store.all_probe_targets(&local, now), [fresh_manual, fresh]);
    }
}
