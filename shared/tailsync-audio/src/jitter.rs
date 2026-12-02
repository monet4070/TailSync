use crate::wire::Packet;
use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};
#[derive(Default, Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Stats {
    pub capture_samples: u64,
    pub capture_peak: f32,
    pub decoded_samples: u64,
    pub decoded_peak: f32,
    pub rendered_samples: u64,
    pub resyncs: u64,
    pub received: u64,
    pub lost: u64,
    /// Legacy aggregate: late arrivals plus scheduler skips. Keep for old clients.
    pub late: u64,
    pub late_arrivals: u64,
    pub plc_frames: u64,
    pub scheduler_plc_frames: u64,
    pub decoder_resets: u64,
    pub scheduler_skipped: u64,
    pub duplicates: u64,
    pub malformed: u64,
    pub overflow: u64,
    pub decode_errors: u64,
    pub underruns: u64,
    pub queue_frames: usize,
    pub startup_discarded_packets: u64,
    pub headroom_recoveries: u64,
    pub stale_packets: u64,
    pub fec_recovered: u64,
    pub fec_failures: u64,
    pub adaptive_target_ms: u16,
    pub adaptive_increases: u64,
    pub adaptive_decreases: u64,
    pub max_queue_wait_us: u64,
    pub limiter_engaged_frames: u64,
    pub tx_bitrate_kbps: u16,
    pub tx_loss_hint_pct: u8,
}
/// Hard monotonic residence limit for any packet waiting in the jitter buffer.
/// Matches TS3-mobile's 360 ms talker media age cap so stale audio never replays.
pub const MAX_MEDIA_AGE: Duration = Duration::from_millis(360);
pub const PLAYBACK_POLL_INTERVAL: Duration = Duration::from_millis(5);
const FRAME_TIME: Duration = Duration::from_millis(10);
const MAX_DELAY_GROWTH: Duration = Duration::from_micros(80);
const MAX_DELAY_SHRINK: Duration = Duration::from_micros(40);

/// Validated bounds for jitter buffering. One frame is 10 ms.
/// Fixed configs keep `min_frames == startup_frames == max_frames` and `adaptive == false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitterBufferConfig {
    startup_frames: usize,
    min_frames: usize,
    max_frames: usize,
    capacity_frames: usize,
    adaptive: bool,
}
impl JitterBufferConfig {
    pub fn new(startup_frames: usize, capacity_frames: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(
            (1..=12).contains(&startup_frames)
                && capacity_frames > startup_frames
                && capacity_frames <= 32,
            "invalid jitter buffer bounds"
        );
        Ok(Self {
            startup_frames,
            min_frames: startup_frames,
            max_frames: startup_frames,
            capacity_frames,
            adaptive: false,
        })
    }
    pub fn with_adaptive(
        startup_frames: usize,
        min_frames: usize,
        max_frames: usize,
        capacity_frames: usize,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            min_frames >= 1
                && min_frames <= startup_frames
                && startup_frames <= max_frames
                && max_frames <= 24
                && capacity_frames > max_frames
                && capacity_frames <= 32,
            "invalid adaptive jitter buffer bounds"
        );
        Ok(Self {
            startup_frames,
            min_frames,
            max_frames,
            capacity_frames,
            adaptive: true,
        })
    }
    pub fn is_adaptive(self) -> bool {
        self.adaptive
    }
    pub fn min_frames(self) -> usize {
        self.min_frames
    }
    pub fn max_frames(self) -> usize {
        self.max_frames
    }
}
impl Default for JitterBufferConfig {
    fn default() -> Self {
        Self {
            startup_frames: 3,
            min_frames: 3,
            max_frames: 3,
            capacity_frames: 8,
            adaptive: false,
        }
    }
}

/// Sliding-window high-quantile jitter estimator with asymmetric hysteresis
/// (fast attack on jitter/late bursts, slow decay after sustained clean arrivals).
/// Zero heap allocations: stores the 64-observation window inline on the stack.
struct AdaptiveDelay {
    enabled: bool,
    min_frames: usize,
    max_frames: usize,
    target_frames: usize,
    previous: Option<(u64, Instant)>,
    deviations: [f64; Self::WINDOW],
    count: usize,
    cursor: usize,
    stable: usize,
    late_streak: usize,
}
impl AdaptiveDelay {
    const WINDOW: usize = 64;
    const PERCENTILE_INDEX: usize = 60; // ~p95 of 64 observations
    const JITTER_MULTIPLIER: f64 = 2.0;
    const INCREASE_EVERY_PACKETS: usize = 16;
    const LATE_PACKETS_TO_INCREASE: usize = 2;
    const STABLE_PACKETS_TO_DECREASE: usize = 256; // 2.56 s at 10 ms/frame

    fn new(config: JitterBufferConfig) -> Self {
        Self {
            enabled: config.adaptive,
            min_frames: config.min_frames,
            max_frames: config.max_frames,
            target_frames: config.startup_frames,
            previous: None,
            deviations: [0.0; Self::WINDOW],
            count: 0,
            cursor: 0,
            stable: 0,
            late_streak: 0,
        }
    }
    fn target_frames(&self) -> usize {
        self.target_frames
    }
    fn target_delay(&self) -> Duration {
        Duration::from_millis(self.target_frames as u64 * 10)
    }
    fn observe(&mut self, sequence: u64, arrival: Instant, stats: &mut Stats) {
        if !self.enabled {
            return;
        }
        if let Some((prev_seq, _)) = self.previous {
            if sequence <= prev_seq {
                return;
            }
        }
        self.late_streak = 0;
        if let Some((prev_seq, prev_arrival)) = self.previous {
            if sequence == prev_seq.saturating_add(1) && arrival >= prev_arrival {
                let delta_ms = arrival.duration_since(prev_arrival).as_secs_f64() * 1000.0;
                let deviation_ms = (delta_ms - 10.0).abs();
                self.deviations[self.cursor] = deviation_ms;
                self.cursor = (self.cursor + 1) % Self::WINDOW;
                if self.count < Self::WINDOW {
                    self.count += 1;
                }
                self.stable = self.stable.saturating_add(1);
                if self.count == Self::WINDOW {
                    let mut ordered = self.deviations;
                    ordered.sort_by(f64::total_cmp);
                    let percentile_ms = ordered[Self::PERCENTILE_INDEX];
                    let extra_frames = (Self::JITTER_MULTIPLIER * percentile_ms / 10.0).ceil();
                    let desired = (self.min_frames + extra_frames.max(0.0) as usize)
                        .clamp(self.min_frames, self.max_frames);
                    if desired > self.target_frames
                        && self.stable.is_multiple_of(Self::INCREASE_EVERY_PACKETS)
                    {
                        self.target_frames = (self.target_frames + 1).min(self.max_frames);
                        stats.adaptive_increases += 1;
                    } else if desired < self.target_frames
                        && self.stable >= Self::STABLE_PACKETS_TO_DECREASE
                    {
                        self.target_frames =
                            self.target_frames.saturating_sub(1).max(self.min_frames);
                        self.stable = 0;
                        stats.adaptive_decreases += 1;
                    }
                }
            } else {
                self.stable = 0;
            }
        }
        self.previous = Some((sequence, arrival));
        stats.adaptive_target_ms = (self.target_frames * 10) as u16;
    }
    fn note_late(&mut self, stats: &mut Stats) {
        if !self.enabled {
            return;
        }
        self.stable = 0;
        self.late_streak = self.late_streak.saturating_add(1);
        if self.late_streak >= Self::LATE_PACKETS_TO_INCREASE {
            if self.target_frames < self.max_frames {
                self.target_frames += 1;
                stats.adaptive_increases += 1;
                stats.adaptive_target_ms = (self.target_frames * 10) as u16;
            }
            self.late_streak = 0;
        }
    }
    fn discontinuity(&mut self) {
        self.previous = None;
        self.count = 0;
        self.cursor = 0;
        self.stable = 0;
        self.late_streak = 0;
    }
}

struct QueuedPacket {
    packet: Packet,
    arrived_at: Instant,
    has_lbrr: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct FeedbackRatios {
    pub loss_permille: u16,
    pub late_permille: u16,
}

struct PendingMiss {
    sequence: u64,
    expires: Instant,
}

struct FeedbackWindow {
    pending: VecDeque<PendingMiss>,
    on_time: u64,
    late: u64,
    lost: u64,
}

impl FeedbackWindow {
    const CAPACITY: usize = 64;
    const REORDER_GRACE: Duration = Duration::from_millis(120);

    fn new() -> Self {
        Self {
            pending: VecDeque::with_capacity(Self::CAPACITY),
            on_time: 0,
            late: 0,
            lost: 0,
        }
    }

    fn expire(&mut self, now: Instant) {
        while self.pending.front().is_some_and(|miss| miss.expires <= now) {
            self.pending.pop_front();
            self.lost += 1;
        }
    }

    fn miss(&mut self, sequence: u64, now: Instant) {
        self.expire(now);
        if self.pending.len() < Self::CAPACITY {
            self.pending.push_back(PendingMiss {
                sequence,
                expires: now + Self::REORDER_GRACE,
            });
        }
    }

    fn arrived_late(&mut self, sequence: u64, now: Instant) -> bool {
        self.expire(now);
        let Some(index) = self
            .pending
            .iter()
            .position(|miss| miss.sequence == sequence)
        else {
            return false;
        };
        self.pending.remove(index);
        self.late += 1;
        true
    }

    fn take(&mut self, now: Instant) -> Option<FeedbackRatios> {
        self.expire(now);
        let total = self.on_time + self.late + self.lost;
        if total < 10 {
            return None;
        }
        let ratios = FeedbackRatios {
            loss_permille: ((self.lost * 1000) / total) as u16,
            late_permille: ((self.late * 1000) / total) as u16,
        };
        self.on_time = 0;
        self.late = 0;
        self.lost = 0;
        Some(ratios)
    }
}

/// Local time alone advances playout, never packet arrival.
pub struct JitterBuffer {
    config: JitterBufferConfig,
    adaptive: AdaptiveDelay,
    applied_delay: Duration,
    packets: BTreeMap<u64, QueuedPacket>,
    feedback: FeedbackWindow,
    next: Option<u64>,
    deadline: Option<Instant>,
    clock_anchor: Option<(u64, Instant)>,
    source_ppm: f64,
    pending_discontinuity: bool,
    playout_started: bool,
    startup_floor: Option<u64>,
    last_progress: Option<(u64, Instant)>,
    late_probe: Option<(u64, Instant)>,
    pub stats: Stats,
}
impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}
impl JitterBuffer {
    pub fn new() -> Self {
        Self::with_config(JitterBufferConfig::default())
    }
    pub fn with_config(config: JitterBufferConfig) -> Self {
        let adaptive = AdaptiveDelay::new(config);
        let applied_delay = adaptive.target_delay();
        let stats = Stats {
            adaptive_target_ms: applied_delay.as_millis() as u16,
            ..Stats::default()
        };
        Self {
            config,
            adaptive,
            applied_delay,
            packets: BTreeMap::new(),
            feedback: FeedbackWindow::new(),
            next: None,
            deadline: None,
            clock_anchor: None,
            source_ppm: 0.,
            pending_discontinuity: false,
            playout_started: false,
            startup_floor: None,
            last_progress: None,
            late_probe: None,
            stats,
        }
    }
    pub fn target_ms(&self) -> u16 {
        (self.adaptive.target_frames() * 10) as u16
    }
    pub fn take_feedback(&mut self, now: Instant) -> Option<FeedbackRatios> {
        self.feedback.take(now)
    }
    pub fn is_due(&self, now: Instant) -> bool {
        self.deadline.is_some_and(|deadline| now >= deadline)
    }
    /// Discard audio queued for a previous native device while retaining diagnostics.
    pub fn reset_for_device_change(&mut self) {
        self.reset_timeline(self.config.startup_frames);
    }
    pub fn reset_playout(&mut self) {
        self.reset_timeline(self.adaptive.target_frames());
    }
    fn reset_timeline(&mut self, target_frames: usize) {
        let mut stats = std::mem::take(&mut self.stats);
        stats.resyncs += 1;
        stats.queue_frames = 0;
        let mut reset = Self::with_config(self.config);
        reset.adaptive.target_frames = target_frames;
        reset.applied_delay = reset.adaptive.target_delay();
        stats.adaptive_target_ms = reset.target_ms();
        reset.stats = stats;
        reset.pending_discontinuity = true;
        std::mem::swap(&mut self.feedback, &mut reset.feedback);
        reset.feedback.pending.clear();
        *self = reset;
    }
    pub fn insert(&mut self, packet: Packet, now: Instant) -> bool {
        self.insert_with_lbrr(packet, now, false)
    }
    pub fn insert_with_lbrr(&mut self, packet: Packet, now: Instant, has_lbrr: bool) -> bool {
        let sequence = packet.sequence;
        if self.playout_started
            && self.packets.is_empty()
            && self.next.is_some_and(|next| sequence < next)
            && self.last_progress.is_some_and(|(highest, time)| {
                sequence > highest && now.duration_since(time) >= Duration::from_millis(250)
            })
        {
            if self.late_probe.is_some_and(|(previous, time)| {
                (1..=self.config.capacity_frames as u64)
                    .contains(&sequence.saturating_sub(previous))
                    && now.duration_since(time) <= Duration::from_millis(80)
            }) {
                self.reset_playout();
            } else if self.late_probe.is_none_or(|(previous, time)| {
                sequence > previous || now.duration_since(time) > Duration::from_millis(80)
            }) {
                self.late_probe = Some((sequence, now));
            }
        }
        let next = *self.next.get_or_insert(packet.sequence);
        self.deadline
            .get_or_insert(now + self.adaptive.target_delay());
        if packet.sequence < next {
            if !self.playout_started
                || self
                    .startup_floor
                    .is_some_and(|floor| packet.sequence < floor)
            {
                self.stats.startup_discarded_packets += 1;
            } else {
                self.stats.late += 1;
                self.stats.late_arrivals += 1;
                if self.feedback.arrived_late(sequence, now) {
                    self.adaptive.note_late(&mut self.stats);
                }
            }
            return false;
        }
        if self.playout_started && packet.sequence - next >= self.config.capacity_frames as u64 {
            // A bounded queue must also make forward progress after a discontinuity.
            // Keeping the old anchor here would reject every subsequent live packet forever.
            self.stats.overflow += 1;
            self.stats.resyncs += 1;
            self.packets.clear();
            self.feedback.pending.clear();
            self.next = Some(packet.sequence);
            self.applied_delay = self.adaptive.target_delay();
            self.deadline = Some(now + self.applied_delay);
            self.clock_anchor = None;
            self.source_ppm = 0.;
            self.adaptive.discontinuity();
            self.pending_discontinuity = true;
        }
        if self.packets.contains_key(&packet.sequence) {
            self.stats.duplicates += 1;
            return false;
        }
        let received_sequence = packet.sequence;
        if self
            .last_progress
            .is_none_or(|(highest, _)| received_sequence > highest)
        {
            self.last_progress = Some((received_sequence, now));
        }
        self.late_probe = None;
        self.packets.insert(
            received_sequence,
            QueuedPacket {
                packet,
                arrived_at: now,
                has_lbrr,
            },
        );
        if !self.playout_started {
            // Device initialization can leave hundreds of milliseconds of
            // datagrams queued before the receiver runs. Nothing has played
            // yet: keep a recent startup window without repeatedly resetting
            // the deadline or counting this as a live stream discontinuity.
            let newest = *self.packets.last_key_value().unwrap().0;
            let earliest = newest.saturating_sub(self.adaptive.target_frames() as u64);
            let before = self.packets.len();
            self.packets.retain(|seq, _| *seq >= earliest);
            let discarded = before - self.packets.len();
            if discarded > 0 {
                self.stats.startup_discarded_packets += discarded as u64;
                self.next = self.packets.first_key_value().map(|(seq, _)| *seq);
                self.clock_anchor = None;
                self.source_ppm = 0.;
                self.adaptive.discontinuity();
            }
        }
        self.adaptive
            .observe(received_sequence, now, &mut self.stats);
        // Sequence-based clock estimate survives loss and reordering. Long windows reduce LAN jitter bias.
        if let Some((sequence, time)) = self.clock_anchor {
            if received_sequence > sequence && now.duration_since(time) >= Duration::from_secs(5) {
                let ratio = (received_sequence - sequence) as f64 * 0.01
                    / now.duration_since(time).as_secs_f64();
                let estimate = ((ratio - 1.0) * 1_000_000.0).clamp(-1000., 1000.);
                self.source_ppm = self.source_ppm * 0.8 + estimate * 0.2;
                self.clock_anchor = Some((received_sequence, now));
            }
        } else {
            self.clock_anchor = Some((received_sequence, now));
        }
        self.stats.received += 1;
        self.stats.queue_frames = self.packets.len();
        true
    }
    /// No result until due. An absent packet needs PLC (or FEC if next+1 has LBRR);
    /// a timeline jump also requires resetting codec/resampler history before any new output.
    pub fn pop(&mut self, now: Instant) -> Option<Playout> {
        self.pop_with_playback_headroom(now, 0, 0)
    }
    /// Preserve available frames after a bounded scheduling delay when the
    /// 48kHz native ring still has unplayed PCM (at most 40ms). The worker drains at
    /// most three frames, leaving space in its 80ms ring. This does not recover
    /// a real native underrun or permit unbounded latency growth.
    pub fn pop_with_playback_headroom(
        &mut self,
        now: Instant,
        pcm_frames: usize,
        max_callback_frames: usize,
    ) -> Option<Playout> {
        let deadline = self.deadline?;
        if now < deadline {
            return None;
        }
        let mut next = self.next?;
        let desired_delay = self.adaptive.target_delay();
        let expansion = desired_delay
            .saturating_sub(self.applied_delay)
            .min(FRAME_TIME);
        if !self.playout_started {
            self.startup_floor = Some(next);
            self.playout_started = true;
        } else if max_callback_frames > 0
            && !expansion.is_zero()
            && self.packets.contains_key(&next)
            && pcm_frames
                >= max_callback_frames.saturating_add(
                    ((expansion + PLAYBACK_POLL_INTERVAL).as_nanos() * crate::RATE as u128)
                        .div_ceil(1_000_000_000) as usize,
                )
        {
            let expanded = deadline + expansion;
            self.deadline = Some(expanded);
            self.applied_delay += expansion;
            if now < expanded {
                return None;
            }
        }
        let deadline = self.deadline?;
        // Expire any packets whose monotonic residence exceeded the 360 ms media age cap.
        let before_expire = self.packets.len();
        self.packets
            .retain(|_, queued| now.saturating_duration_since(queued.arrived_at) <= MAX_MEDIA_AGE);
        let expired = before_expire - self.packets.len();
        if expired > 0 {
            self.stats.stale_packets += expired as u64;
            self.adaptive.discontinuity();
        }
        let target = self.applied_delay.as_secs_f64() / FRAME_TIME.as_secs_f64() + 1.;
        let occupancy_gain = if self.config.adaptive { 150. } else { 100. };
        let occupancy_ppm = (self.packets.len() as f64 - target) * occupancy_gain;
        let max_ppm = if self.config.adaptive { 2000. } else { 1500. };
        let ppm = (self.source_ppm + occupancy_ppm).clamp(-max_ppm, max_ppm);
        let step = Duration::from_secs_f64(0.01 / (1.0 + ppm / 1_000_000.));
        let overdue = now.duration_since(deadline);
        let native_margin =
            (1..=crate::FRAME * 4).contains(&pcm_frames) && self.packets.contains_key(&next);
        let recover_with_headroom = native_margin
            && overdue > Duration::from_millis(20)
            && overdue <= Duration::from_millis(30);
        if recover_with_headroom {
            self.stats.headroom_recoveries += 1;
        }
        let skip = if overdue <= Duration::from_millis(20) || recover_with_headroom {
            0
        } else {
            (overdue.as_nanos() / step.as_nanos()) as u64
        };
        next = next.saturating_add(skip);
        self.stats.late += skip;
        self.stats.scheduler_skipped += skip;
        self.packets.retain(|seq, _| *seq >= next);
        let queued = self.packets.remove(&next);
        let packet = match queued {
            Some(entry) => {
                let wait_us = now.saturating_duration_since(entry.arrived_at).as_micros() as u64;
                self.stats.max_queue_wait_us = self.stats.max_queue_wait_us.max(wait_us);
                Some(entry.packet)
            }
            None => {
                self.stats.lost += 1;
                None
            }
        };
        let next_seq = next.saturating_add(1);
        let discontinuity = std::mem::take(&mut self.pending_discontinuity) || skip >= 4;
        if discontinuity {
            self.adaptive.discontinuity();
            self.feedback.pending.clear();
        }
        if packet.is_some() {
            self.feedback.on_time += 1;
        } else if !discontinuity && skip == 0 && expired == 0 {
            self.feedback.miss(next, now);
        }
        // Single-frame loss with next packet already buffered and carrying Opus LBRR:
        // expose next packet's payload for in-band FEC decoding before falling back to PLC.
        let fec_payload = if packet.is_none() && !discontinuity {
            self.packets
                .get(&next_seq)
                .filter(|entry| entry.has_lbrr)
                .map(|entry| entry.packet.payload.clone())
        } else {
            None
        };
        let next_deadline = deadline + step.mul_f64(skip as f64);
        let (step, pcm_time_adjustment) = if desired_delay > self.applied_delay {
            let change = (desired_delay - self.applied_delay).min(MAX_DELAY_GROWTH);
            self.applied_delay += change;
            (
                step + change,
                change.as_secs_f64() / FRAME_TIME.as_secs_f64(),
            )
        } else if desired_delay < self.applied_delay {
            let change = (self.applied_delay - desired_delay).min(MAX_DELAY_SHRINK);
            self.applied_delay -= change;
            (
                step - change,
                -change.as_secs_f64() / FRAME_TIME.as_secs_f64(),
            )
        } else {
            (step, 0.0)
        };
        self.next = Some(next_seq);
        self.deadline = Some(next_deadline + step);
        self.stats.queue_frames = self.packets.len();
        self.stats.adaptive_target_ms = self.target_ms();
        Some(Playout {
            packet,
            fec_payload,
            discontinuity,
            skipped_frames: skip,
            pcm_time_adjustment,
        })
    }
}
pub struct Playout {
    pub packet: Option<Packet>,
    pub fec_payload: Option<Vec<u8>>,
    pub discontinuity: bool,
    pub skipped_frames: u64,
    pub(crate) pcm_time_adjustment: f64,
}
#[cfg(test)]
mod tests {
    use super::*;
    fn packet(sequence: u64) -> Packet {
        Packet {
            session: [1; 16],
            sequence,
            timestamp: sequence * 480,
            payload: vec![1],
        }
    }
    #[test]
    fn advancing_late_burst_after_starvation_restarts_at_the_live_edge() {
        let start = Instant::now();
        let mut jitter = JitterBuffer::new();
        assert!(jitter.insert(packet(50750), start));
        for millis in (30..=2230).step_by(10) {
            jitter.pop(start + Duration::from_millis(millis));
        }
        let resumed = start + Duration::from_millis(2240);
        assert!(!jitter.insert(packet(50750), resumed));
        assert!(!jitter.insert(packet(50751), resumed));
        assert!(!jitter.insert(packet(50751), resumed));
        for sequence in 50752..=50782 {
            assert!(jitter.insert(packet(sequence), resumed));
        }
        assert_eq!(jitter.stats.resyncs, 1);
        assert!(jitter.pop(resumed).is_none());
        let playout = jitter.pop(resumed + Duration::from_millis(30)).unwrap();
        assert!(playout.discontinuity);
        assert_eq!(playout.packet.unwrap().sequence, 50779);
        assert!(!jitter.insert(packet(50750), resumed + Duration::from_secs(1)));
    }
    #[test]
    fn occasional_late_packets_do_not_rewind_playout_or_refresh_liveness() {
        let start = Instant::now();
        let mut jitter = JitterBuffer::new();
        assert!(jitter.insert(packet(100), start));
        for millis in (30..=2030).step_by(10) {
            let now = start + Duration::from_millis(millis);
            jitter.pop(now);
            if millis == 110 || millis == 120 {
                assert!(!jitter.insert(packet(100 + millis / 10 - 10), now));
            }
            if millis >= 400 && millis % 200 == 0 {
                assert!(!jitter.insert(packet(100 + millis / 200), now));
            }
        }
        assert_eq!(jitter.stats.resyncs, 0);
        assert_eq!(jitter.stats.received, 1);
    }
    #[test]
    fn device_recovery_restarts_from_fresh_packets_without_replaying_old_queue() {
        let now = Instant::now();
        let mut jitter = JitterBuffer::new();
        for seq in 10..14 {
            assert!(jitter.insert(packet(seq), now));
        }
        assert_eq!(jitter.stats.received, 4);
        jitter.reset_for_device_change();
        assert_eq!(jitter.stats.queue_frames, 0);
        assert_eq!(jitter.stats.received, 4);
        assert!(jitter.pop(now + Duration::from_millis(50)).is_none());
        let fresh = now + Duration::from_secs(1);
        assert!(jitter.insert(packet(110), fresh));
        let playout = jitter.pop(fresh + Duration::from_millis(30)).unwrap();
        assert_eq!(playout.packet.unwrap().sequence, 110);
        assert!(playout.discontinuity);
        assert_eq!(jitter.stats.resyncs, 1);
    }
    #[test]
    fn initial_burst_starts_recent_audio_without_active_stream_resyncs() {
        let now = Instant::now();
        let mut jitter = JitterBuffer::new();
        for sequence in 0..40 {
            jitter.insert(packet(sequence), now);
        }
        assert_eq!(jitter.stats.resyncs, 0);
        assert_eq!(jitter.stats.overflow, 0);
        assert_eq!(jitter.stats.startup_discarded_packets, 36);
        let first = jitter.pop(now + Duration::from_millis(30)).unwrap();
        assert_eq!(first.packet.unwrap().sequence, 36);
        assert!(!first.discontinuity);
        assert!(!jitter.insert(packet(35), now + Duration::from_millis(31)));
        assert_eq!(jitter.stats.startup_discarded_packets, 37);
        assert_eq!(jitter.stats.late, 0);
        assert!(!jitter.insert(packet(36), now + Duration::from_millis(31)));
        assert_eq!(jitter.stats.late, 1);
    }
    #[test]
    fn initial_backlog_does_not_keep_postponing_startup_deadline() {
        let now = Instant::now();
        let mut jitter = JitterBuffer::new();
        for sequence in 0..200 {
            jitter.insert(packet(sequence), now + Duration::from_micros(sequence));
        }
        let first = jitter.pop(now + Duration::from_millis(30)).unwrap();
        assert_eq!(first.packet.unwrap().sequence, 196);
        // Once playback has begun, a real live discontinuity still follows the
        // existing bounded reset policy; startup trimming must not mask it.
        jitter.insert(packet(250), now + Duration::from_millis(31));
        assert_eq!(jitter.stats.resyncs, 1);
        assert!(
            jitter
                .pop(now + Duration::from_millis(61))
                .unwrap()
                .discontinuity
        );
    }
    #[test]
    fn longer_buffer_recovers_a_delayed_packet_but_does_not_invent_a_lost_one() {
        let base = Instant::now();
        let mut short = JitterBuffer::new();
        let mut long = JitterBuffer::with_config(JitterBufferConfig::new(8, 16).unwrap());
        for time_ms in 0..300 {
            let now = base + Duration::from_millis(time_ms);
            if time_ms % 10 == 0 && time_ms < 200 {
                let seq = time_ms / 10;
                // Frame 4 arrives 55ms late; frame 12 never arrives.
                if seq != 4 && seq != 12 {
                    short.insert(packet(seq), now);
                    long.insert(packet(seq), now);
                }
            }
            if time_ms == 95 {
                short.insert(packet(4), now);
                long.insert(packet(4), now);
            }
            if time_ms % 5 == 0 {
                for jitter in [&mut short, &mut long] {
                    for _ in 0..3 {
                        let Some(playout) = jitter.pop(now) else {
                            break;
                        };
                        // Stop accounting once the twenty-frame source ends.
                        if playout.packet.as_ref().is_some_and(|p| p.sequence == 19) {
                            jitter.deadline = None;
                            break;
                        }
                    }
                }
            }
        }
        assert_eq!(short.stats.lost, 2);
        assert_eq!(long.stats.lost, 1);
        assert_eq!(short.stats.late, 1);
        assert_eq!(long.stats.late, 0);
        assert_eq!(short.stats.scheduler_skipped, 0);
        assert_eq!(long.stats.scheduler_skipped, 0);
    }
    #[test]
    fn experimental_buffer_bounds_reject_unbounded_or_unplayable_values() {
        for (startup, capacity) in [(0, 8), (13, 32), (3, 3), (3, 33)] {
            assert!(JitterBufferConfig::new(startup, capacity).is_err());
        }
    }
    #[test]
    fn eight_hours_simulated_source_clock_drift_stays_bounded() {
        for ppm in [-500.0, 500.0] {
            let base = Instant::now();
            let mut jitter = JitterBuffer::new();
            let mut sequence = 0u64;
            let step = 0.01 / (1.0 + ppm / 1_000_000.0);
            let mut arrival = 0.0;
            for tick in 0..(8 * 60 * 60 * 200) {
                let elapsed = tick as f64 * 0.005;
                let now = base + Duration::from_secs_f64(elapsed);
                while arrival <= elapsed {
                    jitter.insert(packet(sequence), base + Duration::from_secs_f64(arrival));
                    sequence += 1;
                    arrival = sequence as f64 * step;
                }
                jitter.pop(now);
                assert!(jitter.packets.len() <= 8);
            }
            assert!(
                jitter.stats.overflow < 10,
                "clock {ppm}: {:?}",
                jitter.stats
            );
            assert!(jitter.stats.lost < 10, "clock {ppm}: {:?}", jitter.stats);
        }
    }
    #[test]
    fn twenty_minutes_with_one_and_three_percent_loss_and_reordering() {
        use std::{cmp::Reverse, collections::BinaryHeap};
        for loss in [1, 3] {
            let base = Instant::now();
            let mut jitter = JitterBuffer::new();
            let mut arrivals = BinaryHeap::new();
            for tick in 0u64..240_000 {
                if tick % 2 == 0 {
                    let sequence = tick / 2;
                    if sequence % 100 >= loss {
                        arrivals.push(Reverse((tick + (sequence * 17) % 5, sequence)));
                    }
                }
                let now = base + Duration::from_millis(tick * 5);
                while arrivals
                    .peek()
                    .is_some_and(|Reverse((time, _))| *time <= tick)
                {
                    let Reverse((_, sequence)) = arrivals.pop().unwrap();
                    jitter.insert(packet(sequence), now);
                }
                jitter.pop(now);
            }
            assert!(jitter.stats.overflow < 10, "{loss}%: {:?}", jitter.stats);
            let expected = 120_000 * loss / 100;
            assert!(
                jitter.stats.lost.abs_diff(expected) < 100,
                "{loss}%: {:?}",
                jitter.stats
            );
        }
    }
    #[test]
    fn forward_discontinuity_resumes_live_audio_instead_of_permanent_plc() {
        let now = Instant::now();
        let mut jitter = JitterBuffer::new();
        jitter.insert(packet(0), now);
        jitter.pop(now + Duration::from_millis(30));
        assert!(jitter.insert(packet(40), now + Duration::from_millis(40)));
        let next = jitter.pop(now + Duration::from_millis(71)).unwrap();
        assert!(next.discontinuity);
        let next = next.packet.unwrap();
        assert_eq!(next.sequence, 40);
        assert_eq!(jitter.stats.resyncs, 1);
        assert!(!jitter.insert(packet(1), now + Duration::from_millis(72)));
    }
    #[test]
    fn brief_scheduler_delay_keeps_available_music_frames() {
        let now = Instant::now();
        let mut jitter = JitterBuffer::new();
        for sequence in 0..3 {
            assert!(jitter.insert(packet(sequence), now + Duration::from_millis(sequence * 10)));
        }
        assert_eq!(
            jitter
                .pop(now + Duration::from_millis(30))
                .unwrap()
                .packet
                .unwrap()
                .sequence,
            0
        );
        for sequence in 3..5 {
            assert!(jitter.insert(packet(sequence), now + Duration::from_millis(sequence * 10)));
        }
        // Give a 15ms scheduler delay a bounded chance to recover.
        // All packets are already available: dropping one creates a gap rather
        // than reducing network latency. A bounded two-frame drain can recover.
        let late_tick = now + Duration::from_millis(55);
        assert_eq!(jitter.pop(late_tick).unwrap().packet.unwrap().sequence, 1);
        assert_eq!(jitter.pop(late_tick).unwrap().packet.unwrap().sequence, 2);
        assert!(jitter.pop(late_tick).is_none());
        assert_eq!(jitter.stats.scheduler_skipped, 0);
        assert_eq!(jitter.stats.lost, 0);
    }
    #[test]
    fn available_native_pcm_allows_bounded_recovery_of_a_twenty_five_ms_stall() {
        let now = Instant::now();
        let mut jitter = JitterBuffer::new();
        for seq in 0..4 {
            jitter.insert(packet(seq), now + Duration::from_millis(seq * 10));
        }
        assert_eq!(
            jitter
                .pop(now + Duration::from_millis(30))
                .unwrap()
                .packet
                .unwrap()
                .sequence,
            0
        );
        for seq in 4..6 {
            jitter.insert(packet(seq), now + Duration::from_millis(seq * 10));
        }
        for expected in 1..4 {
            let p = jitter
                .pop_with_playback_headroom(now + Duration::from_millis(65), crate::FRAME * 2, 0)
                .unwrap();
            assert_eq!(p.packet.unwrap().sequence, expected);
        }
        assert_eq!(jitter.stats.scheduler_skipped, 0);
        assert_eq!(jitter.stats.lost, 0);
        assert!(jitter
            .pop_with_playback_headroom(now + Duration::from_millis(65), crate::FRAME * 2, 0)
            .is_none());
        assert_eq!(jitter.stats.headroom_recoveries, 1);
        // A real receiver trace had 120 frames left just after a callback.
        // Requiring a whole extra 10ms would still discard available music.
        let mut partial = JitterBuffer::new();
        for seq in 0..4 {
            partial.insert(packet(seq), now + Duration::from_millis(seq * 10));
        }
        partial.pop(now + Duration::from_millis(30)).unwrap();
        for seq in 4..6 {
            partial.insert(packet(seq), now + Duration::from_millis(seq * 10));
        }
        for expected in 1..4 {
            let p = partial
                .pop_with_playback_headroom(now + Duration::from_millis(65), 120, 0)
                .unwrap();
            assert_eq!(p.packet.unwrap().sequence, expected);
        }
        assert_eq!(partial.stats.scheduler_skipped, 0);
    }
    #[test]
    fn native_headroom_does_not_preserve_very_old_audio_or_overfill_the_ring() {
        let prepare = || {
            let now = Instant::now();
            let mut jitter = JitterBuffer::new();
            for seq in 0..4 {
                jitter.insert(packet(seq), now + Duration::from_millis(seq * 10));
            }
            jitter.pop(now + Duration::from_millis(30)).unwrap();
            for seq in 4..6 {
                jitter.insert(packet(seq), now + Duration::from_millis(seq * 10));
            }
            (now, jitter)
        };
        for headroom in [0, crate::FRAME * 5] {
            let (now, mut jitter) = prepare();
            let p = jitter
                .pop_with_playback_headroom(now + Duration::from_millis(65), headroom, 0)
                .unwrap();
            assert_eq!(p.skipped_frames, 2);
            assert_eq!(p.packet.unwrap().sequence, 3);
            assert_eq!(jitter.stats.headroom_recoveries, 0);
        }
        let (now, mut jitter) = prepare();
        let p = jitter
            .pop_with_playback_headroom(now + Duration::from_millis(85), crate::FRAME * 2, 0)
            .unwrap();
        assert!(p.skipped_frames >= 4 && p.discontinuity);
        assert_eq!(jitter.stats.headroom_recoveries, 0);
        let (now, mut jitter) = prepare();
        jitter.packets.remove(&1);
        let p = jitter
            .pop_with_playback_headroom(now + Duration::from_millis(65), crate::FRAME * 2, 0)
            .unwrap();
        assert_eq!(p.skipped_frames, 2);
        assert_eq!(jitter.stats.headroom_recoveries, 0);
    }
    #[test]
    fn scheduler_skips_report_missing_decoder_time_and_bound_reset_threshold() {
        let now = Instant::now();
        let mut jitter = JitterBuffer::new();
        for sequence in 0..4 {
            jitter.insert(packet(sequence), now);
        }
        assert!(
            !jitter
                .pop(now + Duration::from_millis(30))
                .unwrap()
                .discontinuity
        );
        // This is a live scheduling test; enter playout before building the
        // larger available queue, rather than testing a startup backlog.
        for sequence in 4..8 {
            jitter.insert(packet(sequence), now + Duration::from_millis(31));
        }
        let short = jitter.pop(now + Duration::from_millis(65)).unwrap();
        assert_eq!(short.skipped_frames, 2);
        assert_eq!(short.packet.unwrap().sequence, 3);
        assert!(!short.discontinuity);
        let long = jitter.pop(now + Duration::from_millis(130)).unwrap();
        assert!(long.skipped_frames >= 4 && long.discontinuity);
        assert!(jitter.stats.scheduler_skipped >= 6);
    }
    #[test]
    fn reorder_duplicate_loss_and_expiration() {
        let now = Instant::now();
        let mut j = JitterBuffer::new();
        j.insert(packet(0), now);
        j.insert(packet(2), now);
        j.insert(packet(2), now);
        assert!(j.pop(now).is_none());
        assert_eq!(
            j.pop(now + Duration::from_millis(30))
                .unwrap()
                .packet
                .unwrap()
                .sequence,
            0
        );
        assert!(j
            .pop(now + Duration::from_millis(41))
            .unwrap()
            .packet
            .is_none());
        assert_eq!(
            j.pop(now + Duration::from_millis(51))
                .unwrap()
                .packet
                .unwrap()
                .sequence,
            2
        );
        j.insert(packet(0), now);
        assert_eq!(j.stats.duplicates, 1);
        assert_eq!(j.stats.late, 1);
        for i in 3..10000 {
            j.insert(packet(i), now);
        }
        assert!(j.packets.len() <= 8);
        assert!(j
            .pop(now + Duration::from_secs(5))
            .unwrap()
            .packet
            .is_none());
        assert_eq!(j.packets.len(), 0);
    }
    #[test]
    fn adaptive_delay_expands_on_jitter_and_decays_when_clean() {
        let base = Instant::now();
        let config = JitterBufferConfig::with_adaptive(2, 2, 6, 8).unwrap();
        let mut jitter = JitterBuffer::with_config(config);
        assert_eq!(jitter.target_ms(), 20);
        // Inject 120 packets with monotonic arrivals and +/- 8 ms jitter
        // (inter-arrival deltas alternate 18 ms / 2 ms -> deviation 8 ms -> desired 40 ms).
        for seq in 0u64..120 {
            let jitter_ms = if seq % 2 == 0 { 0 } else { 8 };
            let arrival = base + Duration::from_millis(seq * 10 + jitter_ms);
            jitter.insert(packet(seq), arrival);
            let _ = jitter.pop(arrival);
        }
        assert!(
            jitter.target_ms() > 20 && jitter.target_ms() <= 60,
            "expected adaptive expansion within [30, 60] ms, got {} ms",
            jitter.target_ms()
        );
        assert!(jitter.stats.adaptive_increases > 0);
        let peak_target = jitter.target_ms();
        // Now feed 1400 steady 10 ms packets so the target decays smoothly back to 20 ms.
        for seq in 120u64..1520 {
            let arrival = base + Duration::from_millis(seq * 10);
            jitter.insert(packet(seq), arrival);
            while jitter.pop(arrival).is_some() {}
        }
        assert!(
            jitter.target_ms() < peak_target,
            "expected adaptive decay from {} ms, still {} ms",
            peak_target,
            jitter.target_ms()
        );
        assert_eq!(jitter.target_ms(), 20);
        assert_eq!(jitter.applied_delay, Duration::from_millis(20));
        assert!(jitter.stats.adaptive_decreases > 0);
    }
    #[test]
    fn adaptive_delay_expands_on_consecutive_late_arrivals() {
        let base = Instant::now();
        let config = JitterBufferConfig::with_adaptive(2, 2, 6, 8).unwrap();
        let mut jitter = JitterBuffer::with_config(config);
        jitter.insert(packet(10), base);
        jitter.pop(base + Duration::from_millis(20)).unwrap();
        jitter.pop(base + Duration::from_millis(31)).unwrap();
        jitter.pop(base + Duration::from_millis(41)).unwrap();
        assert!(!jitter.insert(packet(11), base + Duration::from_millis(44)));
        assert!(!jitter.insert(packet(11), base + Duration::from_millis(45)));
        assert_eq!(jitter.target_ms(), 20);
        assert!(!jitter.insert(packet(12), base + Duration::from_millis(46)));
        assert_eq!(jitter.target_ms(), 30);
        assert_eq!(jitter.stats.adaptive_increases, 1);
    }
    #[test]
    fn stale_packets_expire_after_max_media_age() {
        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
        jitter.insert(packet(0), base);
        jitter.insert(packet(1), base);
        // Advance past MAX_MEDIA_AGE (360 ms) before popping.
        let playout = jitter.pop(base + Duration::from_millis(400)).unwrap();
        assert!(playout.packet.is_none());
        assert_eq!(jitter.stats.stale_packets, 2);
        assert_eq!(jitter.stats.queue_frames, 0);
    }
    #[test]
    fn single_loss_exposes_lbrr_fec_payload_without_breaking_discontinuity() {
        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
        let mut p2 = packet(2);
        p2.payload = vec![0xAA, 0xBB];
        jitter.insert_with_lbrr(packet(0), base, false);
        // Packet 1 is lost; packet 2 arrives carrying LBRR.
        jitter.insert_with_lbrr(p2, base + Duration::from_millis(20), true);
        let first = jitter.pop(base + Duration::from_millis(30)).unwrap();
        assert_eq!(first.packet.unwrap().sequence, 0);
        assert!(first.fec_payload.is_none());
        let missing = jitter.pop(base + Duration::from_millis(41)).unwrap();
        assert!(missing.packet.is_none());
        assert!(!missing.discontinuity);
        assert_eq!(missing.fec_payload.as_deref(), Some(&[0xAA, 0xBB][..]));
        // Packet 2 itself still plays normally on the next tick.
        let second = jitter.pop(base + Duration::from_millis(52)).unwrap();
        assert_eq!(second.packet.unwrap().sequence, 2);
        assert!(second.fec_payload.is_none());
    }
    #[test]
    fn profiles_use_adaptive_jitter_within_mode_bounds() {
        use crate::profile::{Mode, PlaybackProfile};
        let lat = PlaybackProfile::for_mode(Mode::Latency)
            .jitter_config()
            .unwrap();
        assert!(lat.is_adaptive());
        assert_eq!((lat.min_frames(), lat.max_frames()), (2, 6));
        let compat = PlaybackProfile::for_mode(Mode::Compatibility)
            .jitter_config()
            .unwrap();
        assert!(compat.is_adaptive());
        assert_eq!((compat.min_frames(), compat.max_frames()), (3, 6));
        let cont = PlaybackProfile::for_mode(Mode::Continuity)
            .jitter_config()
            .unwrap();
        assert!(cont.is_adaptive());
        assert_eq!((cont.min_frames(), cont.max_frames()), (6, 14));
    }
    #[test]
    fn adaptive_expansion_shifts_actual_playout_deadline_and_recovers_35ms_late_frames() {
        let base = Instant::now();
        let config = JitterBufferConfig::with_adaptive(2, 2, 6, 8).unwrap();
        let mut jitter = JitterBuffer::with_config(config);
        // Step 1: Feed jittery packets until adaptive target reaches >= 40 ms.
        for seq in 0u64..120 {
            let jitter_ms = if seq % 2 == 0 { 0 } else { 8 };
            let arrival = base + Duration::from_millis(seq * 10 + jitter_ms);
            jitter.insert(packet(seq), arrival);
            while jitter
                .pop_with_playback_headroom(arrival, crate::FRAME * 4, crate::FRAME)
                .is_some()
            {}
        }
        assert!(
            jitter.target_ms() >= 40,
            "expected adaptive target >= 40 ms, got {} ms",
            jitter.target_ms()
        );
        // Step 2: Advance a few frames smoothly at 1 ms granularity, injecting
        // packets delayed by 35 ms from their nominal send time (`seq * 10 ms`).
        // With actual playout shifted to >= 40 ms, 35 ms arrivals must be recovered.
        let mut delivered_35ms = 0u32;
        let mut max_pop_delay_ms = 0u128;
        let mut inserted_up_to = 119u64;
        for ms in 1200u64..1600 {
            let now = base + Duration::from_millis(ms);
            while inserted_up_to < 155 {
                let next_seq = inserted_up_to + 1;
                let extra_delay = if next_seq >= 130 { 35 } else { 0 };
                let arrival_ms = next_seq * 10 + extra_delay;
                if arrival_ms <= ms {
                    jitter.insert(packet(next_seq), base + Duration::from_millis(arrival_ms));
                    inserted_up_to = next_seq;
                } else {
                    break;
                }
            }
            while let Some(playout) =
                jitter.pop_with_playback_headroom(now, crate::FRAME * 4, crate::FRAME)
            {
                if let Some(pkt) = playout.packet {
                    if pkt.sequence >= 130 {
                        let pop_delay = ms.saturating_sub(pkt.sequence * 10) as u128;
                        max_pop_delay_ms = max_pop_delay_ms.max(pop_delay);
                        delivered_35ms += 1;
                    }
                }
            }
        }
        assert!(
            max_pop_delay_ms >= 38,
            "actual playout deadline did not move to ~40 ms (max delay was {max_pop_delay_ms} ms)"
        );
        assert!(
            delivered_35ms >= 20,
            "expected 35 ms late frames to be recovered once target >= 40 ms, only recovered {delivered_35ms}"
        );
    }
    #[test]
    fn late_arrival_after_deadline_is_not_double_counted_as_true_wire_loss() {
        use crate::codec::{EncoderAdaptation, EncoderSettings};
        use crate::wire::FeedbackPacket;

        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
        for ms in 0u64..530 {
            let now = base + Duration::from_millis(ms);
            if ms % 10 == 0 {
                let seq = ms / 10;
                if seq < 50 && seq != 20 {
                    jitter.insert(packet(seq), now);
                }
            }
            if matches!(ms, 245 | 246) {
                assert!(!jitter.insert(packet(20), now));
            }
            while jitter.pop(now).is_some() {}
        }
        let now = base + Duration::from_millis(529);
        let ratios = jitter.take_feedback(now).unwrap();
        assert_eq!(ratios.loss_permille, 0);
        assert_eq!(ratios.late_permille, 20);
        assert_eq!(jitter.stats.lost, 1);
        let mut adapt = EncoderAdaptation::new();
        let fb = FeedbackPacket {
            session: [4; 16],
            report_seq: 1,
            loss_permille: ratios.loss_permille,
            late_permille: ratios.late_permille,
            target_ms: jitter.target_ms(),
            fec_recovered_delta: 0,
            flags: 0,
        };
        assert!(adapt.on_feedback(fb, now).is_none());
        assert_eq!(adapt.settings(), EncoderSettings::default());
    }

    #[test]
    fn feedback_keeps_cross_window_late_and_unrelated_loss_separate() {
        let base = Instant::now();
        let mut jitter = JitterBuffer::new();
        for millis in 0..1000 {
            let now = base + Duration::from_millis(millis);
            if millis % 10 == 0 && !matches!(millis, 460 | 700) {
                assert!(jitter.insert(packet(millis / 10), now));
            }
            if matches!(millis, 505 | 506) {
                assert!(!jitter.insert(packet(46), now));
            }
            while jitter.pop(now).is_some() {}
            if millis == 499 {
                assert_eq!(jitter.stats.lost, 1);
                assert_eq!(
                    jitter.take_feedback(now),
                    Some(FeedbackRatios {
                        loss_permille: 0,
                        late_permille: 0,
                    })
                );
            }
        }
        let ratios = jitter
            .take_feedback(base + Duration::from_millis(999))
            .unwrap();
        assert!((19..=20).contains(&ratios.loss_permille), "{ratios:?}");
        assert_eq!(ratios.loss_permille, ratios.late_permille);
        assert_eq!(jitter.stats.lost, 2);
    }
}
