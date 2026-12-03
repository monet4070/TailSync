use anyhow::{bail, ensure, Result};
use std::time::{Duration, Instant};
use tailsync_audio::{
    incident::{RouteEvent, RouteKind, RouteTrace, RouteTransition},
    media::MediaPath,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteCheck {
    Unchanged,
    TraceUpdated,
    DirectHandoff,
}

pub struct ActiveRoute {
    expected: String,
    next_check: Instant,
    paused_since: Option<Instant>,
}

impl ActiveRoute {
    pub fn new(expected: impl Into<String>, now: Instant) -> Self {
        Self {
            expected: expected.into(),
            next_check: now,
            paused_since: None,
        }
    }

    pub fn expected(&self) -> &str {
        &self.expected
    }

    pub fn check_due(&self, now: Instant) -> bool {
        now >= self.next_check
    }

    pub fn paused_since(&self) -> Option<Instant> {
        self.paused_since
    }

    #[allow(clippy::too_many_arguments)]
    pub fn check(
        &mut self,
        path: &MediaPath,
        observed: &str,
        rtt_ms: Option<f64>,
        max_rtt_ms: f64,
        now: Instant,
        elapsed_ms: u64,
        trace: &mut RouteTrace,
    ) -> Result<RouteCheck> {
        const ROUTE_GRACE: Duration = Duration::from_secs(1);
        path.validate()?;
        let paused = self.paused_since.map(|start| now.duration_since(start));
        let expected_kind = RouteKind::from_marker(&self.expected);
        let observed_kind = RouteKind::from_marker(observed);
        let matches_expected = match path {
            MediaPath::Direct { .. } => observed == self.expected,
            MediaPath::Iroh { .. } => {
                tailsync_audio::media::routes_compatible(&self.expected, observed)
            }
        };
        let healthy_direct_handoff = !matches_expected
            && matches!(path, MediaPath::Iroh { .. })
            && expected_kind == RouteKind::IrohDirect
            && observed_kind == RouteKind::IrohDirect
            && !tailsync_audio::media::is_proxy_tun_marker(observed)
            && rtt_ms.is_some_and(|rtt| rtt.is_finite() && rtt >= 0.0 && rtt <= max_rtt_ms);
        let mut record = |transition, matched| {
            trace.push(RouteEvent {
                elapsed_ms,
                transition,
                expected: expected_kind,
                observed: observed_kind,
                matches_expected: matched,
                paused_ms: paused.unwrap_or_default().as_millis() as u64,
            });
        };
        if paused.is_some_and(|age| age >= ROUTE_GRACE) {
            record(RouteTransition::TimedOut, matches_expected);
            bail!("audio media path changed; evaluate the new route");
        }
        if matches_expected {
            self.paused_since = None;
            self.next_check = now + Duration::from_secs(1);
            if paused.is_some() {
                record(RouteTransition::Resumed, true);
                return Ok(RouteCheck::TraceUpdated);
            }
        } else if healthy_direct_handoff {
            self.expected = observed.to_string();
            self.paused_since = None;
            self.next_check = now + Duration::from_secs(1);
            if paused.is_some() {
                record(RouteTransition::Resumed, true);
            }
            return Ok(RouteCheck::DirectHandoff);
        } else {
            ensure!(
                matches!(path, MediaPath::Iroh { .. }),
                "audio media path changed; evaluate the new route"
            );
            self.next_check = now + Duration::from_millis(100);
            if paused.is_none() {
                self.paused_since = Some(now);
                record(RouteTransition::Paused, false);
                return Ok(RouteCheck::TraceUpdated);
            }
        }
        Ok(RouteCheck::Unchanged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iroh_pending_pauses_and_resumes_when_path_returns() {
        let start = Instant::now();
        let path = MediaPath::Iroh {
            environment: String::new(),
        };
        let direct = "iroh:direct:Ip(198.51.100.2:41000):Ip(Some(192.168.1.10))";
        let mut route = ActiveRoute::new(direct, start);
        let mut trace = RouteTrace::default();
        assert!(route.check_due(start));
        assert_eq!(
            route
                .check(&path, "iroh:pending", None, 80.0, start, 0, &mut trace)
                .unwrap(),
            RouteCheck::TraceUpdated
        );
        assert_eq!(route.paused_since(), Some(start));
        let retry = start + Duration::from_millis(100);
        assert!(route.check_due(retry));
        assert_eq!(
            route
                .check(&path, "iroh:pending", None, 80.0, retry, 100, &mut trace)
                .unwrap(),
            RouteCheck::Unchanged
        );
        assert_eq!(route.paused_since(), Some(start));
        assert_eq!(
            route
                .check(
                    &path,
                    direct,
                    Some(10.0),
                    80.0,
                    retry + Duration::from_millis(100),
                    200,
                    &mut trace
                )
                .unwrap(),
            RouteCheck::TraceUpdated
        );
        assert!(route.paused_since().is_none());
        assert!(!route.check_due(retry + Duration::from_millis(200)));
        assert_eq!(
            serde_json::to_value(trace).unwrap(),
            serde_json::json!([
                {"elapsed_ms":0,"transition":"paused","expected":"iroh_direct","observed":"iroh_pending","matches_expected":false,"paused_ms":0},
                {"elapsed_ms":200,"transition":"resumed","expected":"iroh_direct","observed":"iroh_direct","matches_expected":true,"paused_ms":200}
            ])
        );
    }

    #[test]
    fn unqualified_iroh_routes_cannot_extend_the_deadline() {
        let start = Instant::now();
        let path = MediaPath::Iroh {
            environment: String::new(),
        };
        let mut route = ActiveRoute::new(
            "iroh:direct:Ip(198.51.100.2:41000):Ip(Some(192.168.1.10))",
            start,
        );
        let mut trace = RouteTrace::default();
        route
            .check(&path, "iroh:pending", None, 80.0, start, 0, &mut trace)
            .unwrap();
        // A different direct IP routed through proxy TUN or exceeding RTT budget
        // must NOT be adopted as a healthy direct handoff and cannot extend grace.
        route
            .check(
                &path,
                "iroh:direct:Ip(203.0.113.9:41000):Ip(Some(198.18.0.1))",
                Some(12.0),
                80.0,
                start + Duration::from_millis(300),
                300,
                &mut trace,
            )
            .unwrap();
        route
            .check(
                &path,
                "iroh:direct:Ip(203.0.113.9:41000):Ip(Some(192.168.1.10))",
                Some(140.0),
                80.0,
                start + Duration::from_millis(600),
                600,
                &mut trace,
            )
            .unwrap();
        assert!(route
            .check(
                &path,
                "iroh:relay:Relay(https://use1-1.relay.n0.iroh.link/)",
                Some(150.0),
                80.0,
                start + Duration::from_secs(1),
                1000,
                &mut trace,
            )
            .is_err());
        assert_eq!(
            serde_json::to_value(trace).unwrap(),
            serde_json::json!([
                {"elapsed_ms":0,"transition":"paused","expected":"iroh_direct","observed":"iroh_pending","matches_expected":false,"paused_ms":0},
                {"elapsed_ms":1000,"transition":"timed_out","expected":"iroh_direct","observed":"iroh_relay","matches_expected":false,"paused_ms":1000}
            ])
        );
    }

    #[test]
    fn iroh_port_refresh_keeps_stream_but_relay_waits_for_admitted_route() {
        let start = Instant::now();
        let path = MediaPath::Iroh {
            environment: String::new(),
        };
        let initial = "iroh:direct:Ip(198.51.100.2:41000):Ip(Some(192.168.1.10))";
        let port_refreshed = "iroh:direct:Ip(198.51.100.2:41009):Ip(Some(192.168.1.10))";
        let relay =
            "iroh:relay:Relay(https://use1-1.relay.n0.iroh.link/):Relay(https://use1-1.relay.n0.iroh.link/)";
        let mut route = ActiveRoute::new(initial, start);
        let mut trace = RouteTrace::default();
        // Same-kind direct NAT port refresh continues silently without pausing.
        assert_eq!(
            route
                .check(
                    &path,
                    port_refreshed,
                    Some(10.0),
                    80.0,
                    start,
                    0,
                    &mut trace
                )
                .unwrap(),
            RouteCheck::Unchanged
        );
        assert!(route.paused_since().is_none());
        assert!(trace.is_empty());
        assert_eq!(
            route
                .check(
                    &path,
                    relay,
                    Some(150.0),
                    80.0,
                    start + Duration::from_secs(1),
                    1000,
                    &mut trace
                )
                .unwrap(),
            RouteCheck::TraceUpdated
        );
        assert_eq!(route.paused_since(), Some(start + Duration::from_secs(1)));
        assert_eq!(
            route
                .check(
                    &path,
                    port_refreshed,
                    Some(10.0),
                    80.0,
                    start + Duration::from_millis(1200),
                    1200,
                    &mut trace
                )
                .unwrap(),
            RouteCheck::TraceUpdated
        );
        assert_eq!(
            serde_json::to_value(trace).unwrap(),
            serde_json::json!([
                {"elapsed_ms":1000,"transition":"paused","expected":"iroh_direct","observed":"iroh_relay","matches_expected":false,"paused_ms":0},
                {"elapsed_ms":1200,"transition":"resumed","expected":"iroh_direct","observed":"iroh_direct","matches_expected":true,"paused_ms":200}
            ])
        );
    }

    #[test]
    fn healthy_iroh_direct_to_direct_handoff_updates_expected_without_pausing() {
        let start = Instant::now();
        let path = MediaPath::Iroh {
            environment: String::new(),
        };
        let lan = "iroh:direct:Ip(10.29.25.5:58034):Ip(Some(10.29.185.108))";
        let tailscale = "iroh:direct:Ip(100.108.255.2:58034):Ip(Some(100.93.125.91))";
        let mut route = ActiveRoute::new(lan, start);
        let mut trace = RouteTrace::default();
        assert_eq!(
            route
                .check(&path, tailscale, Some(11.6), 80.0, start, 1000, &mut trace)
                .unwrap(),
            RouteCheck::DirectHandoff
        );
        assert_eq!(route.expected(), tailscale);
        assert!(route.paused_since().is_none());
        assert!(trace.is_empty());
        // Subsequent checks on the adopted route stay unchanged.
        assert_eq!(
            route
                .check(
                    &path,
                    tailscale,
                    Some(10.2),
                    80.0,
                    start + Duration::from_secs(1),
                    2000,
                    &mut trace
                )
                .unwrap(),
            RouteCheck::Unchanged
        );
    }

    #[test]
    fn proxy_tun_or_high_rtt_direct_switch_still_pauses_and_fails() {
        let start = Instant::now();
        let path = MediaPath::Iroh {
            environment: String::new(),
        };
        let lan = "iroh:direct:Ip(10.29.25.5:58034):Ip(Some(10.29.185.108))";
        let via_tun = "iroh:direct:Ip(59.64.129.63:58034):Ip(Some(198.18.0.1))";
        let mut route = ActiveRoute::new(lan, start);
        let mut trace = RouteTrace::default();
        assert_eq!(
            route
                .check(&path, via_tun, Some(15.0), 80.0, start, 1000, &mut trace)
                .unwrap(),
            RouteCheck::TraceUpdated
        );
        assert_eq!(route.paused_since(), Some(start));
        assert_eq!(route.expected(), lan);
        assert!(route
            .check(
                &path,
                via_tun,
                Some(15.0),
                80.0,
                start + Duration::from_secs(1),
                2000,
                &mut trace
            )
            .is_err());
    }
}
