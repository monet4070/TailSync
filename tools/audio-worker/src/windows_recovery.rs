use std::time::{Duration, Instant};

pub const BRIDGE_AFTER: Duration = Duration::from_millis(250);
pub const MEDIA_STALL: Duration = Duration::from_secs(2);

#[cfg(windows)]
pub fn suspend_bias() -> Duration {
    use windows::Win32::System::WindowsProgramming::{
        QueryInterruptTimePrecise, QueryUnbiasedInterruptTimePrecise,
    };
    let elapsed = unsafe { QueryInterruptTimePrecise() };
    let awake = unsafe { QueryUnbiasedInterruptTimePrecise() };
    Duration::from_nanos(elapsed.saturating_sub(awake).saturating_mul(100))
}

pub fn can_recover_capture_tick(
    tick_gap: Duration,
    media_age: Duration,
    suspended: Duration,
    capture_advanced: bool,
    callback_age: Option<Duration>,
) -> bool {
    let limit = Duration::from_millis(2900);
    (MEDIA_STALL..limit).contains(&tick_gap)
        && media_age < limit
        && suspended < Duration::from_millis(50)
        && capture_advanced
        && callback_age.is_some_and(|age| age < Duration::from_millis(100))
}

pub struct LoopbackClock {
    last_pcm: Instant,
    last_packet: Instant,
    timeline: tailsync_audio::pcm::CaptureTimeline,
}

impl LoopbackClock {
    pub fn new(now: Instant) -> Self {
        Self {
            last_pcm: now,
            last_packet: now,
            timeline: Default::default(),
        }
    }

    pub fn packet(
        &mut self,
        now: Instant,
        position: u64,
        frames: usize,
        max_gap: usize,
    ) -> anyhow::Result<tailsync_audio::pcm::CapturePlan> {
        if now.duration_since(self.last_pcm) >= BRIDGE_AFTER {
            self.timeline = Default::default();
        }
        let plan = self.timeline.packet(position, frames, max_gap)?;
        if plan.skip < frames {
            self.last_pcm = now;
        }
        self.last_packet = now;
        Ok(plan)
    }

    pub fn idle_blocks(&mut self, now: Instant, frames_per_block: usize) -> usize {
        if now.duration_since(self.last_packet) < Duration::from_millis(30) {
            return 0;
        }
        let idle = now.duration_since(self.last_pcm);
        let blocks = if idle >= BRIDGE_AFTER {
            self.timeline = Default::default();
            self.last_pcm = now;
            1
        } else {
            let blocks = idle.as_millis() as u64 / 10;
            self.last_pcm += Duration::from_millis(10 * blocks);
            blocks as usize
        };
        self.timeline.silence(blocks * frames_per_block);
        blocks
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureState {
    Live,
    Bridge,
    Resumed,
}

pub struct CaptureWatch {
    samples: u64,
    progress: Instant,
    bridging: bool,
}

impl CaptureWatch {
    pub fn new(now: Instant) -> Self {
        Self {
            samples: 0,
            progress: now,
            bridging: false,
        }
    }

    #[cfg(any(windows, test))]
    pub fn has_new_samples(&self, samples: u64) -> bool {
        self.samples != 0 && samples > self.samples
    }

    pub fn observe(&mut self, now: Instant, samples: u64) -> anyhow::Result<CaptureState> {
        let idle = now.duration_since(self.progress);
        let limit = Duration::from_secs(if self.samples == 0 { 2 } else { 4 });
        anyhow::ensure!(idle < limit, "wasapi_capture_stalled");
        if samples != self.samples {
            self.samples = samples;
            self.progress = now;
            return Ok(if std::mem::take(&mut self.bridging) {
                CaptureState::Resumed
            } else {
                CaptureState::Live
            });
        }
        self.bridging = self.samples != 0 && idle >= BRIDGE_AFTER;
        Ok(if self.bridging {
            CaptureState::Bridge
        } else {
            CaptureState::Live
        })
    }
}

#[derive(Default)]
pub struct ReopenBudget(usize);

impl ReopenBudget {
    pub fn next(
        &mut self,
        follows_default: bool,
        started: bool,
        transient: bool,
        uptime: Option<Duration>,
    ) -> Option<Duration> {
        if !(follows_default && started && transient) {
            return None;
        }
        if uptime.is_some_and(|age| age >= Duration::from_secs(30)) {
            self.0 = 0;
        }
        let delay = *[100, 250, 500, 1000, 1000].get(self.0)?;
        self.0 += 1;
        Some(Duration::from_millis(delay))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_tick_recovery_requires_recent_progress_and_an_awake_machine() {
        let start = Instant::now();
        let mut watch = CaptureWatch::new(start);
        assert!(!watch.has_new_samples(960));
        assert_eq!(watch.observe(start, 960).unwrap(), CaptureState::Live);
        assert!(!watch.has_new_samples(960));
        assert!(watch.has_new_samples(1920));

        let gap = Duration::from_millis(2750);
        let fresh = Some(Duration::from_millis(8));
        assert!(can_recover_capture_tick(
            gap,
            gap,
            Duration::ZERO,
            true,
            fresh
        ));
        for (tick_ms, media_ms, suspended_ms, advanced, callback_ms) in [
            (1999, 2750, 0, true, Some(8)),
            (2900, 2750, 0, true, Some(8)),
            (2750, 2900, 0, true, Some(8)),
            (2750, 2750, 2000, true, Some(8)),
            (2750, 2750, 0, false, Some(8)),
            (2750, 2750, 0, true, None),
            (2750, 2750, 0, true, Some(100)),
        ] {
            assert!(!can_recover_capture_tick(
                Duration::from_millis(tick_ms),
                Duration::from_millis(media_ms),
                Duration::from_millis(suspended_ms),
                advanced,
                callback_ms.map(Duration::from_millis),
            ));
        }
    }

    #[test]
    fn long_live_tick_gap_sends_one_fresh_bridge_frame_before_receiver_timeout() {
        use tailsync_audio::{jitter::JitterBuffer, wire::Packet, FRAME};

        let start = Instant::now();
        let gap = Duration::from_millis(2756);
        let resumed = start + gap;
        let packet = |sequence| Packet {
            session: [1; 16],
            sequence,
            timestamp: sequence * FRAME as u64,
            payload: vec![1],
        };
        let mut jitter = JitterBuffer::new();
        assert!(jitter.insert(packet(0), start));
        for millis in (5..2756).step_by(5) {
            jitter.pop(start + Duration::from_millis(millis));
        }
        let mut bridge_deadline = None;
        let skipped = crate::recovery_silence_due(&mut bridge_deadline, start, resumed).unwrap();
        let bridge_sequence = 1 + skipped;
        assert_eq!(bridge_sequence, 275);
        assert!(crate::recovery_silence_due(&mut bridge_deadline, resumed, resumed).is_none());
        assert!(jitter.insert(packet(bridge_sequence), resumed));
        for millis in (0..100).step_by(5) {
            let now = resumed + Duration::from_millis(millis);
            if millis == 10 {
                assert!(jitter.insert(packet(bridge_sequence + 1), now));
            }
            while let Some(playout) = jitter.pop(now) {
                if playout
                    .packet
                    .is_some_and(|pkt| pkt.sequence == bridge_sequence + 1)
                {
                    assert!(now.duration_since(start) < Duration::from_secs(3));
                    return;
                }
            }
        }
        panic!("fresh capture was not played before the media deadline");
    }

    #[test]
    fn native_resume_neither_replays_two_seconds_of_silence_nor_rejects_the_new_position() {
        let start = Instant::now();
        let resumed = start + Duration::from_millis(1970);
        for idle_on_resume in [false, true] {
            let mut clock = LoopbackClock::new(start);
            assert_eq!(clock.packet(start, 1000, 480, 4800).unwrap().skip, 0);
            if idle_on_resume {
                assert_eq!(clock.idle_blocks(resumed, 480), 1);
                assert_eq!(clock.idle_blocks(resumed, 480), 0);
            }
            let plan = clock.packet(resumed, 100_000, 480, 4800).unwrap();
            assert_eq!((plan.skip, plan.silence), (0, 0));
            assert_eq!(
                clock.idle_blocks(resumed + Duration::from_millis(30), 480),
                3
            );
            assert_eq!(
                clock
                    .packet(resumed + Duration::from_millis(32), 100_480, 480, 4800)
                    .unwrap()
                    .skip,
                480
            );
        }
    }

    #[test]
    fn sender_bridges_callback_gaps_without_burst_or_extending_the_deadline() {
        for gap in [1970, 2350, 4000] {
            let start = Instant::now();
            let mut watch = CaptureWatch::new(start);
            let mut sent = start;
            let mut deadline = None;
            let mut sequence = 1;
            assert_eq!(watch.observe(start, 960).unwrap(), CaptureState::Live);
            for ms in (5..gap).step_by(5) {
                let now = start + Duration::from_millis(ms);
                let state = watch.observe(now, 960).unwrap();
                if ms < 250 {
                    assert_eq!(state, CaptureState::Live);
                    continue;
                }
                assert_eq!(state, CaptureState::Bridge);
                if let Some(skipped) = crate::recovery_silence_due(&mut deadline, sent, now) {
                    sequence += skipped + 1;
                    assert_eq!(sequence, ms / 10 + 1);
                    sent = now;
                }
            }
            let now = start + Duration::from_millis(gap);
            if gap == 4000 {
                assert!(watch.observe(now, 960).is_err());
            } else {
                assert_eq!(watch.observe(now, 1920).unwrap(), CaptureState::Resumed);
                assert_eq!(watch.observe(now, 1920).unwrap(), CaptureState::Live);
            }
        }
    }

    #[test]
    fn no_silence_before_the_first_callback() {
        let start = Instant::now();
        let mut watch = CaptureWatch::new(start);
        assert_eq!(
            watch.observe(start + Duration::from_secs(1), 0).unwrap(),
            CaptureState::Live
        );
        assert!(watch.observe(start + Duration::from_secs(2), 0).is_err());
    }

    #[test]
    fn only_started_default_streams_retry_and_flapping_exhausts_the_budget() {
        let mut budget = ReopenBudget::default();
        assert!(budget.next(false, true, true, None).is_none());
        assert!(budget.next(true, false, true, None).is_none());
        assert!(budget.next(true, true, false, None).is_none());
        for delay in [100, 250, 500, 1000, 1000] {
            assert_eq!(
                budget.next(true, true, true, Some(Duration::from_millis(60))),
                Some(Duration::from_millis(delay))
            );
        }
        assert!(budget.next(true, true, true, None).is_none());
        assert_eq!(
            budget.next(true, true, true, Some(Duration::from_secs(30))),
            Some(Duration::from_millis(100))
        );
    }
}
