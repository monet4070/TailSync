//! Network-only media preflight. Packet timestamps use elapsed monotonic time;
//! relative transit variation needs no synchronized clocks. No audio is captured.
use anyhow::{ensure, Result};
use std::time::Duration;
pub const PROBE_PACKETS: usize = 500;
pub const PROBE_INTERVAL: Duration = Duration::from_millis(10);
pub const PROBE_PAYLOAD: usize = 300;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeKind {
    Full,
    Fast,
}
impl ProbeKind {
    pub const fn packets(self) -> usize {
        match self {
            Self::Full => PROBE_PACKETS,
            Self::Fast => 100,
        }
    }
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QualityReport {
    pub expected: usize,
    pub received: usize,
    pub acknowledged: usize,
    pub duplicates: u64,
    pub reordered: u64,
    pub loss_percent: f64,
    pub longest_loss_ms: u64,
    pub rtt_p95_ms: Option<f64>,
    pub jitter_p95_ms: Option<f64>,
    pub late_percent: f64,
    pub probe_payload_bps: u64,
    pub route_stable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_variation: Option<DelayVariation>,
}
/// Exact exceedance counts at fixed microsecond budgets. Bounded to nine bins,
/// sufficient for every v1 profile without storing per-packet timestamps.
pub const VARIATION_BUDGETS_US: [u64; 9] = [
    10_000, 20_000, 30_000, 40_000, 60_000, 80_000, 100_000, 200_000, 500_000,
];
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelayVariation {
    pub version: u8,
    pub samples: u16,
    pub exceedance_counts: [u16; 9],
}
impl DelayVariation {
    fn valid(&self, received: usize) -> bool {
        self.version == 1
            && self.samples as usize == received
            && self.exceedance_counts.iter().all(|n| *n <= self.samples)
            && self.exceedance_counts.windows(2).all(|p| p[0] >= p[1])
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityIssue {
    Incomplete,
    NoMediaPath,
    Loss,
    BurstLoss,
    Latency,
    Jitter,
    LatePackets,
    RouteChanged,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QualityDecision {
    pub passed: bool,
    pub issues: Vec<QualityIssue>,
}
/// Per-mode network admission budgets.
/// Security, route stability, and real packet-loss bounds remain strict across all modes;
/// Continuity relaxes RTT/jitter/burst ceilings to match its 80 ms (60–140 ms adaptive) budget.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdmissionBudget {
    pub max_loss_percent: f64,
    pub max_burst_loss_ms: u64,
    pub max_rtt_p95_ms: f64,
    pub max_jitter_p95_ms: f64,
    pub max_late_percent: f64,
}

impl AdmissionBudget {
    pub const fn for_mode(mode: crate::profile::Mode) -> Self {
        match mode {
            crate::profile::Mode::Latency | crate::profile::Mode::Compatibility => Self {
                max_loss_percent: 1.0,
                max_burst_loss_ms: 20,
                max_rtt_p95_ms: 80.0,
                max_jitter_p95_ms: 15.0,
                max_late_percent: 1.0,
            },
            crate::profile::Mode::Continuity => Self {
                max_loss_percent: 1.0,
                max_burst_loss_ms: 30,
                max_rtt_p95_ms: 180.0,
                max_jitter_p95_ms: 45.0,
                max_late_percent: 1.0,
            },
        }
    }
}

impl QualityReport {
    pub fn late_percent_for(&self, profile: &crate::profile::PlaybackProfile) -> Option<f64> {
        if profile.validate().is_err() || !matches!(self.expected, 100 | PROBE_PACKETS) {
            return None;
        }
        if let Some(distribution) = &self.delay_variation {
            if !distribution.valid(self.received)
                || (distribution.exceedance_counts[2] as f64 * 100. / self.expected as f64
                    - self.late_percent)
                    .abs()
                    > 0.000001
            {
                return None;
            }
            let index = VARIATION_BUDGETS_US
                .iter()
                .position(|us| *us == profile.network_wait_ms as u64 * 1000)?;
            return Some(
                distribution.exceedance_counts[index] as f64 * 100. / self.expected as f64,
            );
        }
        (profile.mode == crate::profile::Mode::Compatibility).then_some(self.late_percent)
    }
    /// Mode-aware admission policy: retains independent route/identity/loss checks
    /// while evaluating RTT, jitter, burst-loss, and late-arrival budgets for the accepted mode.
    pub fn assess_for(&self, profile: &crate::profile::PlaybackProfile) -> QualityDecision {
        let budget = AdmissionBudget::for_mode(profile.mode);
        let mut decision = self.assess_with_budget(budget);
        decision.issues.retain(|i| *i != QualityIssue::LatePackets);
        match self.late_percent_for(profile) {
            Some(percent) if percent.is_finite() && (0.0..=100.0).contains(&percent) => {
                if percent > budget.max_late_percent {
                    decision.issues.push(QualityIssue::LatePackets);
                }
            }
            _ => {
                if !decision.issues.contains(&QualityIssue::Incomplete) {
                    decision.issues.push(QualityIssue::Incomplete);
                }
            }
        }
        decision.passed = decision.issues.is_empty();
        decision
    }
    /// A conservative admission budget for the existing 30ms jitter buffer.
    /// RTT is only a network measure, never a substitute for acoustic latency.
    pub fn assess(&self) -> QualityDecision {
        self.assess_with_budget(AdmissionBudget::for_mode(
            crate::profile::Mode::Compatibility,
        ))
    }
    fn assess_with_budget(&self, budget: AdmissionBudget) -> QualityDecision {
        let mut issues = Vec::new();
        let seconds = match self.expected {
            100 => 1,
            PROBE_PACKETS => 5,
            _ => {
                return QualityDecision {
                    passed: false,
                    issues: vec![QualityIssue::Incomplete],
                };
            }
        };
        if self.received > self.expected
            || self.acknowledged > self.expected
            || self.acknowledged < self.expected * 9 / 10
            || !self.loss_percent.is_finite()
            || !(0.0..=100.0).contains(&self.loss_percent)
            || !self.late_percent.is_finite()
            || !(0.0..=100.0).contains(&self.late_percent)
            || self.rtt_p95_ms.is_some_and(|v| !v.is_finite() || v < 0.)
            || self.jitter_p95_ms.is_some_and(|v| !v.is_finite() || v < 0.)
            || (self.received > 0 && self.jitter_p95_ms.is_none())
            || (self.loss_percent
                - self.expected.saturating_sub(self.received) as f64 * 100. / self.expected as f64)
                .abs()
                > 0.000001
            || self.probe_payload_bps
                != self.received.min(self.expected) as u64 * PROBE_PAYLOAD as u64 * 8 / seconds
        {
            issues.push(QualityIssue::Incomplete);
        }
        if self.received == 0 || self.rtt_p95_ms.is_none() {
            issues.push(QualityIssue::NoMediaPath);
        }
        if self.loss_percent > budget.max_loss_percent {
            issues.push(QualityIssue::Loss);
        }
        if self.longest_loss_ms > budget.max_burst_loss_ms {
            issues.push(QualityIssue::BurstLoss);
        }
        if self.rtt_p95_ms.is_some_and(|v| v > budget.max_rtt_p95_ms) {
            issues.push(QualityIssue::Latency);
        }
        if self
            .jitter_p95_ms
            .is_some_and(|v| v > budget.max_jitter_p95_ms)
        {
            issues.push(QualityIssue::Jitter);
        }
        if self.late_percent > budget.max_late_percent {
            issues.push(QualityIssue::LatePackets);
        }
        if !self.route_stable {
            issues.push(QualityIssue::RouteChanged);
        }
        QualityDecision {
            passed: issues.is_empty(),
            issues,
        }
    }
}
pub struct QualityWindow {
    packets: Vec<Option<(u64, u64)>>,
    acknowledgements: Vec<Option<u64>>,
    highest: Option<usize>,
    duplicates: u64,
    reordered: u64,
}
impl Default for QualityWindow {
    fn default() -> Self {
        Self::new()
    }
}
impl QualityWindow {
    pub fn new() -> Self {
        Self::with_probe(ProbeKind::Full)
    }
    pub fn with_probe(probe: ProbeKind) -> Self {
        Self {
            packets: vec![None; probe.packets()],
            acknowledgements: vec![None; probe.packets()],
            highest: None,
            duplicates: 0,
            reordered: 0,
        }
    }
    pub fn receive(&mut self, sequence: usize, sent_us: u64, arrived_us: u64) -> Result<()> {
        ensure!(
            sequence < self.packets.len() && sent_us <= 8_000_000 && arrived_us <= 8_000_000,
            "invalid media probe sample"
        );
        if self.packets[sequence].is_some() {
            self.duplicates += 1;
            return Ok(());
        }
        if self.highest.is_some_and(|highest| sequence < highest) {
            self.reordered += 1;
        }
        self.highest = Some(self.highest.unwrap_or(sequence).max(sequence));
        self.packets[sequence] = Some((sent_us, arrived_us));
        Ok(())
    }
    pub fn acknowledge(&mut self, sequence: usize, rtt: Duration) -> Result<()> {
        ensure!(
            sequence < self.packets.len() && rtt <= Duration::from_secs(8),
            "invalid media probe acknowledgement"
        );
        self.acknowledgements[sequence].get_or_insert(rtt.as_micros() as u64);
        Ok(())
    }
    pub fn finish(self) -> QualityReport {
        fn percentile95(mut values: Vec<u64>) -> Option<f64> {
            if values.is_empty() {
                return None;
            }
            values.sort_unstable();
            Some(values[(values.len() * 95).div_ceil(100).saturating_sub(1)] as f64 / 1000.)
        }
        let expected = self.packets.len();
        let received = self.packets.iter().filter(|v| v.is_some()).count();
        let transits: Vec<_> = self
            .packets
            .iter()
            .flatten()
            .map(|(sent, arrived)| i128::from(*arrived) - i128::from(*sent))
            .collect();
        let baseline = transits.iter().min().copied().unwrap_or(0);
        let variation: Vec<_> = transits
            .into_iter()
            .map(|v| (v - baseline) as u64)
            .collect();
        let late = variation.iter().filter(|v| **v > 30_000).count();
        let distribution = DelayVariation {
            version: 1,
            samples: received as u16,
            exceedance_counts: VARIATION_BUDGETS_US
                .map(|budget| variation.iter().filter(|v| **v > budget).count() as u16),
        };
        let mut longest = 0;
        let mut run = 0;
        for packet in &self.packets {
            if packet.is_none() {
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
        }
        let rtts: Vec<_> = self.acknowledgements.into_iter().flatten().collect();
        QualityReport {
            expected,
            received,
            acknowledged: rtts.len(),
            duplicates: self.duplicates,
            reordered: self.reordered,
            loss_percent: (expected - received) as f64 * 100. / expected as f64,
            longest_loss_ms: longest * 10,
            rtt_p95_ms: percentile95(rtts),
            jitter_p95_ms: percentile95(variation),
            late_percent: late as f64 * 100. / expected as f64,
            // This reports delivered probe payload, not available link capacity.
            probe_payload_bps: received as u64 * PROBE_PAYLOAD as u64 * 8 / (expected / 100) as u64,
            route_stable: true,
            delay_variation: Some(distribution),
        }
    }
}
#[cfg(target_os = "windows")]
struct ProbeTimerResolution;
#[cfg(target_os = "windows")]
impl ProbeTimerResolution {
    fn new() -> Result<Self> {
        ensure!(
            unsafe { windows::Win32::Media::timeBeginPeriod(1) } == 0,
            "Windows network preflight timer resolution unavailable"
        );
        Ok(Self)
    }
}
#[cfg(target_os = "windows")]
impl Drop for ProbeTimerResolution {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Media::timeEndPeriod(1);
        }
    }
}

/// About 0.35MB across both peers. Each direction uses the media cadence and a
/// full-size probe payload; small echoes measure RTT on this exact DATAGRAM path.
/// The endpoint stays alive after this returns so the host can compare both
/// reports and obtain explicit playback acceptance before opening native audio.
pub async fn measure(
    connection: &crate::media::MediaConnection,
    session: [u8; 16],
) -> Result<QualityReport> {
    measure_with_probe(connection, session, ProbeKind::Full).await
}
pub async fn measure_with_probe(
    connection: &crate::media::MediaConnection,
    session: [u8; 16],
    probe: ProbeKind,
) -> Result<QualityReport> {
    // Native WASAPI already holds this resolution while audio is active. The
    // preflight runs before native initialization and must provide the same
    // 5ms wake-up budget itself; coarse Windows timers cannot submit 500
    // individually paced probes within the unchanged measurement window.
    #[cfg(target_os = "windows")]
    let _timer_resolution = ProbeTimerResolution::new()?;
    use std::time::Instant;
    let origin = Instant::now();
    let mut last_tick = origin;
    let warm_ceiling_ms = if probe == ProbeKind::Fast {
        0
    } else if matches!(connection, crate::media::MediaConnection::Iroh(_)) {
        2000
    } else {
        500
    };
    // An established direct path already carries authenticated session data.
    // Relay paths retain their promotion window. Old peers may still warm up
    // for two seconds, so the deadline retains that allowance on either side.
    let initial_marker = connection.path_marker();
    let warm_ms = if initial_marker.starts_with("iroh:direct")
        && !crate::media::is_proxy_tun_marker(&initial_marker)
    {
        0
    } else {
        warm_ceiling_ms
    };
    let mut marker: Option<String> = None;
    let mut stable = true;
    let packets = probe.packets();
    let mut window = QualityWindow::with_probe(probe);
    let mut sent = vec![None; packets];
    let mut next = 0;
    let mut timer = tokio::time::interval(Duration::from_millis(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            data=connection.read_datagram()=>{
                let data=data?;
                ensure!(data.len()>=31 && data.len()<=PROBE_PAYLOAD && &data[..4]==b"TSP1" && data[4..20]==session,"invalid media probe datagram");
                let kind=data[20];let sequence=u16::from_be_bytes(data[21..23].try_into()?) as usize;
                let timestamp=u64::from_be_bytes(data[23..31].try_into()?);
                ensure!(sequence<packets,"invalid media probe sequence");
                if kind==0 {
                    ensure!(data.len()==PROBE_PAYLOAD,"invalid media probe payload");
                    window.receive(sequence,timestamp,origin.elapsed().as_micros() as u64)?;
                    let mut echo=data[..31].to_vec();echo[20]=1;connection.send_datagram(echo.into())?;
                }else if kind==1 {
                    ensure!(data.len()==31,"invalid media probe echo");
                    let (time,elapsed)=sent[sequence].ok_or_else(||anyhow::anyhow!("unsolicited media probe echo"))?;
                    ensure!(timestamp==elapsed,"media probe echo timestamp mismatch");window.acknowledge(sequence,Instant::now().duration_since(time))?;
                }else{anyhow::bail!("invalid media probe message");}
            },
            reason=connection.closed()=>anyhow::bail!("media path closed during network evaluation: {reason}"),
            _=timer.tick()=>{
                let now=Instant::now();ensure!(now.duration_since(last_tick)<Duration::from_millis(100),"network evaluation interrupted by local scheduling");last_tick=now;
                if origin.elapsed()>=Duration::from_millis(warm_ms) {let current=connection.path_marker();stable &= current!="iroh:pending";if let Some(marker)=&marker{stable &= crate::media::routes_compatible(marker, &current);}else{marker=Some(current);}}
                if next<packets && origin.elapsed()>=Duration::from_millis(warm_ms+next as u64*10){
                    let elapsed=origin.elapsed().as_micros() as u64;
                    let mut packet=vec![0;PROBE_PAYLOAD];packet[..4].copy_from_slice(b"TSP1");packet[4..20].copy_from_slice(&session);packet[20]=0;
                    packet[21..23].copy_from_slice(&(next as u16).to_be_bytes());packet[23..31].copy_from_slice(&elapsed.to_be_bytes());
                    sent[next]=Some((now,elapsed));connection.send_datagram(packet.into())?;next+=1;
                }
                if next==packets && window.packets.iter().all(Option::is_some)
                    && window.acknowledgements.iter().all(Option::is_some) {break;}
                if origin.elapsed()>=Duration::from_millis(warm_ceiling_ms+packets as u64*10+750){ensure!(next==packets,"incomplete media probe cadence");break;}
            }
        }
    }
    let mut report = window.finish();
    report.route_stable = stable;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn window(
        loss: impl Fn(usize) -> bool,
        delay: impl Fn(usize) -> u64,
        rtt_ms: u64,
    ) -> QualityReport {
        let mut window = QualityWindow::new();
        let mut arrivals: Vec<_> = (0..PROBE_PACKETS)
            .filter(|i| !loss(*i))
            .map(|i| (i as u64 * 10_000 + 50_000 + delay(i), i))
            .collect();
        arrivals.sort_unstable();
        for (arrived, i) in arrivals {
            window.receive(i, i as u64 * 10_000, arrived).unwrap();
        }
        for i in 0..PROBE_PACKETS {
            window
                .acknowledge(i, Duration::from_millis(rtt_ms))
                .unwrap();
        }
        window.finish()
    }
    #[test]
    fn mode_lateness_is_recomputed_without_relaxing_loss_or_missing_evidence() {
        use crate::profile::{Mode, PlaybackProfile};
        let report = window(|_| false, |i| if i % 100 < 3 { 70_000 } else { 0 }, 20);
        assert!(
            !report
                .assess_for(&PlaybackProfile::for_mode(Mode::Latency))
                .passed
        );
        assert!(
            report
                .assess_for(&PlaybackProfile::for_mode(Mode::Continuity))
                .passed
        );
        let mut legacy = report.clone();
        legacy.delay_variation = None;
        assert!(legacy
            .assess_for(&PlaybackProfile::for_mode(Mode::Continuity))
            .issues
            .contains(&QualityIssue::Incomplete));
        assert_eq!(
            legacy.assess().passed,
            legacy.assess_for(&PlaybackProfile::default()).passed
        );
        let actual_loss = window(|i| i % 100 < 3, |_| 0, 20);
        assert!(actual_loss
            .assess_for(&PlaybackProfile::for_mode(Mode::Continuity))
            .issues
            .contains(&QualityIssue::Loss));
    }
    #[test]
    fn healthy_reordered_route_passes_without_clock_sync() {
        let report = window(
            |i| i == 50 || i == 150,
            |i| if i % 50 == 0 { 12_000 } else { 0 },
            20,
        );
        assert!(report.assess().passed);
        assert_eq!(report.received, 498);
        assert!(report.reordered > 0);
        assert_eq!(report.jitter_p95_ms, Some(0.));
        assert_eq!(report.longest_loss_ms, 10);
    }
    #[test]
    fn rejects_loss_bursts_and_network_latency_independently() {
        assert!(window(|i| i % 100 < 3, |_| 0, 20)
            .assess()
            .issues
            .contains(&QualityIssue::Loss));
        let burst = window(|i| (100..103).contains(&i), |_| 0, 20);
        assert!(!burst.assess().passed && burst.loss_percent < 1.);
        assert!(burst.assess().issues.contains(&QualityIssue::BurstLoss));
        assert!(window(|_| false, |_| 0, 81)
            .assess()
            .issues
            .contains(&QualityIssue::Latency));
        assert!(
            window(|_| false, |i| if i % 2 == 0 { 40_000 } else { 0 }, 20)
                .assess()
                .issues
                .contains(&QualityIssue::Jitter)
        );
    }
    #[test]
    fn no_data_and_out_of_range_samples_cannot_pass() {
        let mut probe_window = QualityWindow::new();
        assert!(probe_window.receive(500, 0, 0).is_err());
        assert!(probe_window.receive(0, 0, 9_000_000).is_err());
        let decision = probe_window.finish().assess();
        assert!(!decision.passed && decision.issues.contains(&QualityIssue::NoMediaPath));
        let mut forged = window(|i| i < 40, |_| 0, 20);
        forged.loss_percent = 0.;
        assert!(forged.assess().issues.contains(&QualityIssue::Incomplete));
    }
    #[test]
    fn fast_probe_uses_a_real_one_second_window_and_keeps_quality_limits() {
        for missing in [0, 2] {
            let mut window = QualityWindow::with_probe(ProbeKind::Fast);
            for sequence in missing..100 {
                window
                    .receive(
                        sequence,
                        sequence as u64 * 10_000,
                        sequence as u64 * 10_000 + 10_000,
                    )
                    .unwrap();
                window
                    .acknowledge(sequence, Duration::from_millis(20))
                    .unwrap();
            }
            let report = window.finish();
            assert_eq!(report.expected, 100);
            assert_eq!(report.probe_payload_bps, report.received as u64 * 300 * 8);
            assert_eq!(
                report
                    .assess_for(&crate::profile::PlaybackProfile::default())
                    .passed,
                missing == 0
            );
            let mut malformed = report.clone();
            malformed.expected = 0;
            assert!(
                !malformed
                    .assess_for(&crate::profile::PlaybackProfile::default())
                    .passed
            );
            let mut slow = report;
            slow.rtt_p95_ms = Some(100.);
            assert!(slow.assess().issues.contains(&QualityIssue::Latency));
        }
    }
    #[test]
    fn continuity_mode_admits_moderate_wan_rtt_and_jitter_while_keeping_strict_loss_and_upper_bounds(
    ) {
        use crate::profile::{Mode, PlaybackProfile};
        // 155 ms RTT, 35 ms jitter, 0.2% loss (single packet), 0% late at 80 ms:
        // must fail Latency & Compatibility, but pass Continuity.
        let report = window(|i| i == 250, |i| if i % 10 == 0 { 35_000 } else { 0 }, 155);
        let lat = report.assess_for(&PlaybackProfile::for_mode(Mode::Latency));
        assert!(!lat.passed);
        assert!(lat.issues.contains(&QualityIssue::Latency));
        assert!(lat.issues.contains(&QualityIssue::Jitter));
        let compat = report.assess_for(&PlaybackProfile::for_mode(Mode::Compatibility));
        assert!(!compat.passed);
        assert!(compat.issues.contains(&QualityIssue::Latency));
        assert!(compat.issues.contains(&QualityIssue::Jitter));
        let cont = report.assess_for(&PlaybackProfile::for_mode(Mode::Continuity));
        assert!(
            cont.passed,
            "expected continuity to pass, got {:?}",
            cont.issues
        );

        // Continuity still rejects excessive RTT (>180 ms), excessive jitter (>45 ms),
        // >1% loss, >30 ms burst loss, and unstable routes.
        assert!(window(|_| false, |_| 0, 185)
            .assess_for(&PlaybackProfile::for_mode(Mode::Continuity))
            .issues
            .contains(&QualityIssue::Latency));
        assert!(
            window(|_| false, |i| if i % 10 == 0 { 50_000 } else { 0 }, 20)
                .assess_for(&PlaybackProfile::for_mode(Mode::Continuity))
                .issues
                .contains(&QualityIssue::Jitter)
        );
        assert!(window(|i| (100..104).contains(&i), |_| 0, 20)
            .assess_for(&PlaybackProfile::for_mode(Mode::Continuity))
            .issues
            .contains(&QualityIssue::BurstLoss));
        let mut unstable = report;
        unstable.route_stable = false;
        assert!(unstable
            .assess_for(&PlaybackProfile::for_mode(Mode::Continuity))
            .issues
            .contains(&QualityIssue::RouteChanged));
    }
}
