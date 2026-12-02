use super::*;
use tokio::time::{timeout, Instant};

const CHECK_INTERVAL: Duration = Duration::from_secs(30);
const RECOVERY_COOLDOWN: Duration = Duration::from_secs(120);
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, Default)]
pub(super) struct EndpointActivity {
    leases: usize,
    retiring: bool,
}

pub(super) struct EndpointLease(Arc<StdMutex<EndpointActivity>>);

impl EndpointLease {
    pub(super) fn acquire(activity: &Arc<StdMutex<EndpointActivity>>) -> Result<Self, String> {
        let mut state = activity.lock().unwrap_or_else(|error| error.into_inner());
        if state.retiring {
            return Err("Iroh endpoint is recovering; retry the connection".into());
        }
        state.leases += 1;
        Ok(Self(activity.clone()))
    }
}

impl Drop for EndpointLease {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .leases -= 1;
    }
}

#[derive(Default)]
pub(super) struct RecoveryPolicy {
    started_at: Option<Instant>,
    last_check: Option<Instant>,
    last_recovery: Option<Instant>,
    failures: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RelayHealth {
    Healthy,
    LocalUnreachable,
    NetworkUnavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryAction {
    None,
    NotifyNetwork,
    Rebuild,
    Busy,
}

impl RecoveryPolicy {
    pub(super) fn started(&mut self, now: Instant) {
        self.started_at = Some(now);
        self.last_check = None;
        self.failures = 0;
    }

    fn begin_check(&mut self, now: Instant) -> bool {
        if self
            .started_at
            .is_none_or(|started| now.duration_since(started) < CHECK_INTERVAL)
            || self
                .last_check
                .is_some_and(|last| now.duration_since(last) < CHECK_INTERVAL)
        {
            return false;
        }
        self.last_check = Some(now);
        true
    }

    fn observe(&mut self, health: RelayHealth, now: Instant) -> RecoveryAction {
        if health != RelayHealth::LocalUnreachable {
            self.failures = 0;
            return RecoveryAction::None;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures == 1 {
            return RecoveryAction::NotifyNetwork;
        }
        if self
            .last_recovery
            .is_some_and(|last| now.duration_since(last) < RECOVERY_COOLDOWN)
        {
            return RecoveryAction::None;
        }
        RecoveryAction::Rebuild
    }
}

impl IrohEndpointRegistry {
    pub async fn notify_network_change(&self) {
        let endpoint = self.state.lock().await.endpoint.clone();
        if let Some(endpoint) = endpoint {
            let _ = timeout(Duration::from_secs(3), endpoint.endpoint.network_change()).await;
        }
        self.health_requested.notify_one();
    }

    pub async fn monitor_health(&self) {
        let mut interval = tokio::time::interval(CHECK_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = self.health_requested.notified() => {}
            }
            let candidate = {
                let mut state = self.state.lock().await;
                if state.endpoint.is_none() || !state.recovery.begin_check(Instant::now()) {
                    continue;
                }
                (state.endpoint.clone().unwrap(), state.generation)
            };
            let health = relay_health(&candidate.0).await;
            log::debug!(
                "Iroh local relay self-check: {health:?}, generation {}",
                candidate.1
            );
            #[cfg(test)]
            eprintln!(
                "Iroh local relay self-check: {health:?}, generation {}",
                candidate.1
            );
            match self.apply_health(candidate.1, health).await {
                RecoveryAction::NotifyNetwork => {
                    log::warn!("Iroh local relay self-check failed; refreshing network state");
                    let _ = timeout(
                        Duration::from_secs(3),
                        candidate.0.endpoint.network_change(),
                    )
                    .await;
                }
                RecoveryAction::Rebuild => log::warn!(
                    "Iroh local relay self-check failed twice; retired idle endpoint for recovery"
                ),
                RecoveryAction::Busy => {
                    log::debug!("Iroh relay recovery deferred while endpoint sessions are in use")
                }
                RecoveryAction::None => {}
            }
        }
    }

    async fn apply_health(&self, generation: u64, health: RelayHealth) -> RecoveryAction {
        let mut state = self.state.lock().await;
        if state.generation != generation || state.endpoint.is_none() {
            return RecoveryAction::None;
        }
        let now = Instant::now();
        let action = state.recovery.observe(health, now);
        if action != RecoveryAction::Rebuild {
            return action;
        }
        let endpoint = state.endpoint.as_ref().unwrap();
        {
            let mut activity = endpoint
                .activity
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if activity.leases > 0 {
                return RecoveryAction::Busy;
            }
            activity.retiring = true;
        }
        let endpoint = state.endpoint.take().unwrap();
        state.generation = state.generation.wrapping_add(1);
        state.recovery.last_recovery = Some(now);
        let _ = timeout(Duration::from_secs(2), endpoint.close()).await;
        self.mode_changed.notify_one();
        action
    }
}

async fn relay_health(target: &IrohEndpoint) -> RelayHealth {
    let relays: Vec<_> = target.endpoint.addr().relay_urls().cloned().collect();
    let mut builder = Endpoint::builder(presets::N0)
        .clear_ip_transports()
        .clear_address_lookup()
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled);
    if !relays.is_empty() {
        builder = builder.relay_mode(iroh::RelayMode::custom(relays.clone()));
    }
    let Ok(probe) = builder.bind().await else {
        return RelayHealth::NetworkUnavailable;
    };
    let health = if timeout(PROBE_TIMEOUT, probe.online()).await.is_err() {
        RelayHealth::NetworkUnavailable
    } else if relays.is_empty() {
        RelayHealth::LocalUnreachable
    } else {
        let address = EndpointAddr::from_parts(
            target.endpoint.id(),
            relays.into_iter().map(iroh::TransportAddr::Relay),
        );
        match timeout(PROBE_TIMEOUT, probe.connect(address, RTT_ALPN)).await {
            Ok(Ok(connection)) => {
                connection.close(0u32.into(), b"local relay health check");
                RelayHealth::Healthy
            }
            _ => RelayHealth::LocalUnreachable,
        }
    };
    let _ = timeout(Duration::from_secs(2), probe.close()).await;
    health
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_grace_and_requests_are_rate_limited() {
        let now = Instant::now();
        let mut policy = RecoveryPolicy::default();
        policy.started(now);
        assert!(!policy.begin_check(now));
        assert!(policy.begin_check(now + CHECK_INTERVAL));
        assert!(!policy.begin_check(now + CHECK_INTERVAL));
        assert!(policy.begin_check(now + CHECK_INTERVAL * 2));
    }

    #[test]
    fn only_consecutive_local_failures_trigger_recovery_with_cooldown() {
        let now = Instant::now();
        let mut policy = RecoveryPolicy::default();
        for health in [RelayHealth::Healthy, RelayHealth::NetworkUnavailable] {
            assert_eq!(
                policy.observe(RelayHealth::LocalUnreachable, now),
                RecoveryAction::NotifyNetwork
            );
            assert_eq!(policy.observe(health, now), RecoveryAction::None);
        }
        assert_eq!(
            policy.observe(RelayHealth::LocalUnreachable, now),
            RecoveryAction::NotifyNetwork
        );
        assert_eq!(
            policy.observe(RelayHealth::LocalUnreachable, now),
            RecoveryAction::Rebuild
        );
        policy.last_recovery = Some(now);
        policy.started(now);
        assert_eq!(
            policy.observe(RelayHealth::LocalUnreachable, now),
            RecoveryAction::NotifyNetwork
        );
        assert_eq!(
            policy.observe(RelayHealth::LocalUnreachable, now + CHECK_INTERVAL),
            RecoveryAction::None
        );
        assert_eq!(
            policy.observe(RelayHealth::LocalUnreachable, now + RECOVERY_COOLDOWN),
            RecoveryAction::Rebuild
        );
    }

    async fn registry() -> (IrohEndpointRegistry, IrohEndpoint) {
        let registry = IrohEndpointRegistry::default();
        let endpoint = IrohEndpoint::ephemeral_for_test().await.unwrap();
        {
            let mut state = registry.state.lock().await;
            state.endpoint = Some(endpoint.clone());
            state.generation = 7;
            state.recovery.started(Instant::now());
        }
        (registry, endpoint)
    }

    #[tokio::test]
    async fn stale_generation_cannot_retire_replacement() {
        let (registry, endpoint) = registry().await;
        assert_eq!(
            registry
                .apply_health(6, RelayHealth::LocalUnreachable)
                .await,
            RecoveryAction::None
        );
        registry.invalidate_endpoint(6).await;
        assert!(!endpoint.endpoint.is_closed());
        assert_eq!(registry.state.lock().await.generation, 7);
        registry.close_endpoint().await;
    }

    #[tokio::test]
    async fn active_audio_or_pending_handshake_defers_rebuild_until_released() {
        let (registry, endpoint) = registry().await;
        let session = EndpointLease::acquire(&endpoint.activity).unwrap();
        assert_eq!(
            registry
                .apply_health(7, RelayHealth::LocalUnreachable)
                .await,
            RecoveryAction::NotifyNetwork
        );
        assert_eq!(
            registry
                .apply_health(7, RelayHealth::LocalUnreachable)
                .await,
            RecoveryAction::Busy
        );
        assert!(!endpoint.endpoint.is_closed());
        let second_session = EndpointLease::acquire(&endpoint.activity).unwrap();
        drop(session);
        assert_eq!(
            registry
                .apply_health(7, RelayHealth::LocalUnreachable)
                .await,
            RecoveryAction::Busy
        );
        drop(second_session);
        assert_eq!(
            registry
                .apply_health(7, RelayHealth::LocalUnreachable)
                .await,
            RecoveryAction::Rebuild
        );
        assert!(endpoint.endpoint.is_closed());
        assert!(EndpointLease::acquire(&endpoint.activity).is_err());
        assert!(registry.state.lock().await.endpoint.is_none());
    }

    #[tokio::test]
    async fn external_network_outage_does_not_restart_local_endpoint() {
        let (registry, endpoint) = registry().await;
        for _ in 0..5 {
            assert_eq!(
                registry
                    .apply_health(7, RelayHealth::NetworkUnavailable)
                    .await,
                RecoveryAction::None
            );
        }
        assert!(!endpoint.endpoint.is_closed());
        registry.close_endpoint().await;
    }

    #[tokio::test]
    #[ignore = "requires public Iroh relay access"]
    async fn live_relay_self_check_detects_closed_endpoint_and_preserves_identity() {
        let registry = IrohEndpointRegistry::default();
        let (endpoint, generation) = registry.ensure_endpoint().await.unwrap();
        let endpoint_id = endpoint.endpoint_id();
        let listener = endpoint.clone();
        let accept = tokio::spawn(async move {
            while let Some(incoming) = listener.accept_incoming().await {
                tokio::spawn(async move {
                    if let Ok(accepted) = incoming.accept().await {
                        accepted.wait_for_close().await;
                    }
                });
            }
        });
        timeout(Duration::from_secs(20), endpoint.wait_online())
            .await
            .unwrap();
        assert_eq!(relay_health(&endpoint).await, RelayHealth::Healthy);
        endpoint.close().await;
        accept.await.unwrap();
        assert_eq!(relay_health(&endpoint).await, RelayHealth::LocalUnreachable);
        assert_eq!(
            registry
                .apply_health(generation, RelayHealth::LocalUnreachable)
                .await,
            RecoveryAction::NotifyNetwork
        );
        assert_eq!(
            registry
                .apply_health(generation, RelayHealth::LocalUnreachable)
                .await,
            RecoveryAction::Rebuild
        );
        let (replacement, new_generation) = registry.ensure_endpoint().await.unwrap();
        assert_eq!(replacement.endpoint_id(), endpoint_id);
        assert_ne!(new_generation, generation);
        registry.invalidate_endpoint(generation).await;
        assert!(!replacement.endpoint.is_closed());
        registry.close_endpoint().await;
    }

    #[tokio::test]
    #[ignore = "requires public Iroh relay access"]
    async fn live_monitor_recovers_lost_relays_without_restart() {
        let registry = Arc::new(IrohEndpointRegistry::default());
        let (endpoint, generation) = registry.ensure_endpoint().await.unwrap();
        timeout(Duration::from_secs(20), endpoint.wait_online())
            .await
            .unwrap();
        let endpoint_id = endpoint.endpoint_id();
        for relay in iroh::RelayMode::Default.relay_map().urls::<Vec<_>>() {
            endpoint.endpoint.remove_relay(&relay).await;
        }
        assert!(!endpoint.endpoint.is_closed());
        registry
            .state
            .lock()
            .await
            .recovery
            .started(Instant::now() - CHECK_INTERVAL);
        let health_registry = registry.clone();
        let monitor = tokio::spawn(async move { health_registry.monitor_health().await });
        let recovered = timeout(Duration::from_secs(150), async {
            loop {
                if registry.state.lock().await.endpoint.is_none() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        monitor.abort();
        let _ = monitor.await;
        assert!(
            recovered.is_ok(),
            "background monitor must retire the endpoint with lost relays"
        );
        let (replacement, new_generation) = registry.ensure_endpoint().await.unwrap();
        assert_eq!(replacement.endpoint_id(), endpoint_id);
        assert_ne!(new_generation, generation);
        let listener = replacement.clone();
        let accept = tokio::spawn(async move {
            while let Some(incoming) = listener.accept_incoming().await {
                tokio::spawn(async move {
                    if let Ok(accepted) = incoming.accept().await {
                        accepted.wait_for_close().await;
                    }
                });
            }
        });
        timeout(Duration::from_secs(20), replacement.wait_online())
            .await
            .unwrap();
        assert_eq!(relay_health(&replacement).await, RelayHealth::Healthy);
        registry.close_endpoint().await;
        accept.await.unwrap();
    }
}
