//! PCM normalization for native WASAPI mix formats. Conversion runs on the I/O thread, with caller-owned output.
use anyhow::{ensure, Result};

/// Shared callback accounting for production I/O and the closed-loop experiment.
/// None means startup silence without consuming PCM. Counts are interleaved
/// stereo samples; priming and steady-state underruns remain separate.
pub fn playback_readable(
    queued_samples: usize,
    requested_samples: usize,
    priming_samples: usize,
    primed: &mut bool,
) -> Option<usize> {
    if !*primed {
        if queued_samples < priming_samples {
            return None;
        }
        *primed = true;
    }
    Some((queued_samples.min(requested_samples) / 2) * 2)
}

/// Allocation-free shared-output envelope. Missing native PCM fades to zero in
/// 1ms instead of cutting a nonzero sample; recovery eases in over 5ms. It never
/// repeats an oscillation or invents a prolonged voiced tail.
pub struct RenderEnvelope {
    last: [f32; 2],
    gap_origin: [f32; 2],
    recovery_from: [f32; 2],
    gap_frames: usize,
    gain: f32,
}
impl Default for RenderEnvelope {
    fn default() -> Self {
        Self {
            last: [0.; 2],
            gap_origin: [0.; 2],
            recovery_from: [0.; 2],
            gap_frames: 48,
            gain: 0.,
        }
    }
}
impl RenderEnvelope {
    pub fn apply(&mut self, output: &mut [f32], readable: usize) {
        debug_assert!(readable <= output.len() && readable.is_multiple_of(2));
        for (index, pair) in output.chunks_exact_mut(2).enumerate() {
            if index * 2 < readable {
                if self.gap_frames > 0 {
                    self.gain = 0.;
                    self.recovery_from = self.last;
                }
                self.gap_frames = 0;
                self.gain = (self.gain + 1. / 240.).min(1.);
                for (channel, value) in pair.iter_mut().enumerate() {
                    *value = *value * self.gain + self.recovery_from[channel] * (1. - self.gain);
                    self.last[channel] = *value;
                }
            } else {
                if self.gap_frames == 0 {
                    self.gap_origin = self.last;
                }
                self.gap_frames = self.gap_frames.saturating_add(1);
                let gain = (1. - self.gap_frames as f32 / 48.).max(0.);
                for (channel, value) in pair.iter_mut().enumerate() {
                    *value = self.gap_origin[channel] * gain;
                    self.last[channel] = *value;
                }
            }
        }
    }
}
/// Linear stereo gain envelope (20 ms ramp at 48 kHz; instant mute on 0.0).
/// Prevents audible zipper/click artifacts when adjusting remote volume while
/// keeping left/right gain locked per stereo frame.
pub struct GainEnvelope {
    ramp_frames: usize,
    current: f32,
    target: f32,
    step: f32,
    remaining: usize,
}
impl GainEnvelope {
    pub fn new(initial: f32) -> Self {
        Self::with_sample_rate(initial, crate::RATE)
    }
    pub fn with_sample_rate(initial: f32, sample_rate: usize) -> Self {
        let ramp_frames = ((sample_rate as f64 * 0.020).round() as usize).max(1);
        let gain = if initial.is_finite() {
            initial.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self {
            ramp_frames,
            current: gain,
            target: gain,
            step: 0.0,
            remaining: 0,
        }
    }
    pub fn set_target(&mut self, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if clamped == 0.0 {
            self.current = 0.0;
            self.target = 0.0;
            self.step = 0.0;
            self.remaining = 0;
        } else if (clamped - self.target).abs() > f32::EPSILON {
            self.target = clamped;
            self.remaining = self.ramp_frames;
            self.step = (clamped - self.current) / self.ramp_frames as f32;
        }
    }
    pub fn reset_to(&mut self, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.current = clamped;
        self.target = clamped;
        self.step = 0.0;
        self.remaining = 0;
    }
    pub fn current(&self) -> f32 {
        self.current
    }
    pub fn apply(&mut self, interleaved_stereo: &mut [f32]) {
        debug_assert!(interleaved_stereo.len().is_multiple_of(2));
        if self.remaining == 0 {
            if self.current == 1.0 {
                return;
            }
            if self.current == 0.0 {
                interleaved_stereo.fill(0.0);
                return;
            }
            let gain = self.current;
            for sample in interleaved_stereo.iter_mut() {
                *sample *= gain;
            }
            return;
        }
        for pair in interleaved_stereo.chunks_exact_mut(2) {
            if self.remaining > 0 {
                self.remaining -= 1;
                self.current = if self.remaining == 0 {
                    self.target
                } else {
                    self.current + self.step
                };
            }
            let gain = self.current;
            pair[0] *= gain;
            pair[1] *= gain;
        }
    }
}

/// Zero-latency linked-stereo peak limiter with -1 dBFS ceiling, 5 ms hold,
/// and 80 ms exponential release. Prevents harsh hard-clipping distortion on
/// Opus/resampler transient overshoots without adding algorithmic delay or
/// shifting stereo imaging.
pub struct StereoLimiter {
    release_coeff: f64,
    hold_frames: usize,
    gain: f64,
    hold_remaining: usize,
}
impl Default for StereoLimiter {
    fn default() -> Self {
        Self::new(crate::RATE)
    }
}
impl StereoLimiter {
    /// -1.0 dBFS ceiling (10^(-1/20) ≈ 0.89125).
    pub const CEILING: f64 = 0.891_250_938_133_745_6;

    pub fn new(sample_rate: usize) -> Self {
        let rate = sample_rate.max(1) as f64;
        Self {
            release_coeff: (-1.0 / (rate * 0.080)).exp(),
            hold_frames: ((rate * 0.005).round() as usize).max(1),
            gain: 1.0,
            hold_remaining: 0,
        }
    }
    pub fn reset(&mut self) {
        self.gain = 1.0;
        self.hold_remaining = 0;
    }
    pub fn advance_silence(&mut self, frames: usize) {
        let held = frames.min(self.hold_remaining);
        self.hold_remaining -= held;
        let released = frames - held;
        if released > 0 {
            self.gain = 1.0
                - (1.0 - self.gain)
                    * self
                        .release_coeff
                        .powi(released.min(i32::MAX as usize) as i32);
        }
    }
    /// Processes interleaved stereo Float32 samples in-place. Returns the
    /// number of stereo frames where peak limiting attenuated the signal.
    pub fn process(&mut self, interleaved_stereo: &mut [f32]) -> u64 {
        debug_assert!(interleaved_stereo.len().is_multiple_of(2));
        let mut engaged = 0u64;
        for pair in interleaved_stereo.chunks_exact_mut(2) {
            let l = if pair[0].is_finite() { pair[0] } else { 0.0 };
            let r = if pair[1].is_finite() { pair[1] } else { 0.0 };
            let peak = f64::from(l.abs().max(r.abs()));
            let required = if peak > Self::CEILING {
                Self::CEILING / peak
            } else {
                1.0
            };
            if required <= self.gain {
                self.gain = required;
                self.hold_remaining = self.hold_frames;
            } else if self.hold_remaining > 0 {
                self.hold_remaining -= 1;
            } else {
                self.gain = 1.0 - (1.0 - self.gain) * self.release_coeff;
                if 1.0 - self.gain < 1e-6 {
                    self.gain = 1.0;
                }
                self.gain = self.gain.min(required);
            }
            if self.gain < 0.999_999 {
                engaged += 1;
            }
            let gain = self.gain as f32;
            pair[0] = (l * gain).clamp(-1.0, 1.0);
            pair[1] = (r * gain).clamp(-1.0, 1.0);
        }
        engaged
    }
}

#[derive(Clone, Copy)]
pub enum SampleFormat {
    Float32,
    Pcm16,
    Pcm24,
    Pcm32,
}
impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            Self::Float32 | Self::Pcm32 => 4,
            Self::Pcm16 => 2,
            Self::Pcm24 => 3,
        }
    }
}
pub fn stereo(
    input: &[u8],
    channels: usize,
    format: SampleFormat,
    output: &mut [f32],
) -> Result<usize> {
    ensure!(
        matches!(channels, 1 | 2),
        "MVP capture requires a mono or stereo default output"
    );
    let bytes = format.bytes();
    let stride = bytes * channels;
    ensure!(
        input.len().is_multiple_of(stride),
        "incomplete native PCM frame"
    );
    let frames = input.len() / stride;
    ensure!(output.len() >= frames * 2, "native PCM output capacity");
    let read = |sample: &[u8]| -> f32 {
        match format {
            SampleFormat::Float32 => {
                let value = f32::from_le_bytes(sample.try_into().unwrap());
                if value.is_finite() {
                    value
                } else {
                    0.
                }
            }
            SampleFormat::Pcm16 => i16::from_le_bytes(sample.try_into().unwrap()) as f32 / 32768.,
            SampleFormat::Pcm24 => {
                let value = i32::from_le_bytes([0, sample[0], sample[1], sample[2]]);
                value as f32 / 2147483648.
            }
            SampleFormat::Pcm32 => {
                i32::from_le_bytes(sample.try_into().unwrap()) as f32 / 2147483648.
            }
        }
    };
    for (index, frame) in input.chunks_exact(stride).enumerate() {
        let left = read(&frame[..bytes]);
        let right = if channels == 1 {
            left
        } else {
            read(&frame[bytes..bytes * 2])
        };
        output[index * 2] = left;
        output[index * 2 + 1] = right;
    }
    Ok(frames * 2)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn underrun_and_recovery_preserve_stereo_and_have_bounded_edges() {
        let mut envelope = RenderEnvelope::default();
        let signal: Vec<_> = (0..480).flat_map(|_| [0.8, -0.4]).collect();
        let mut warm = signal.clone();
        envelope.apply(&mut warm, 960);
        assert_eq!(&warm[958..], &[0.8, -0.4]);
        let mut gap = vec![0.; 960];
        envelope.apply(&mut gap, 0);
        assert!((gap[0] - 0.8).abs() <= 0.8 / 48. + 0.00001);
        assert!(gap[96..].iter().all(|v| *v == 0.));
        for pair in gap.chunks_exact(2) {
            assert_eq!(pair[0], -2. * pair[1]);
        }
        let mut recovered = signal;
        envelope.apply(&mut recovered, 960);
        assert!(recovered[0] <= 0.8 / 240. + 0.00001);
        assert_eq!(&recovered[958..], &[0.8, -0.4]);
        assert!(recovered
            .chunks_exact(2)
            .map(|p| p[0])
            .collect::<Vec<_>>()
            .windows(2)
            .all(|w| (w[1] - w[0]).abs() <= 0.8 / 240. + 0.00001));
        let mut short_gap = [0.; 2];
        envelope.apply(&mut short_gap, 0);
        let mut resumed = [0.8, -0.4];
        envelope.apply(&mut resumed, 2);
        assert!((resumed[0] - short_gap[0]).abs() < 0.8 / 240. + 0.00001);
    }
    #[test]
    fn pcm_sign_extension_mono_duplication_and_stereo_order() {
        let mut output = [0.; 4];
        assert_eq!(
            stereo(&[0, 128, 255, 127], 1, SampleFormat::Pcm16, &mut output).unwrap(),
            4
        );
        assert_eq!(output[0], -1.);
        assert_eq!(output[1], -1.);
        assert!(output[2] > 0.99 && output[2] == output[3]);
        stereo(
            &[0, 0, 128, 255, 255, 127],
            2,
            SampleFormat::Pcm24,
            &mut output,
        )
        .unwrap();
        assert_eq!(output[0], -1.);
        assert!(output[1] > 0.99);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0.25f32.to_le_bytes());
        bytes.extend_from_slice(&(-0.5f32).to_le_bytes());
        stereo(&bytes, 2, SampleFormat::Float32, &mut output).unwrap();
        assert_eq!(&output[..2], &[0.25, -0.5]);
        assert!(stereo(&[0; 3], 2, SampleFormat::Pcm32, &mut output).is_err());
    }
    #[test]
    fn gain_envelope_ramps_smoothly_and_mutes_immediately() {
        let mut env = GainEnvelope::new(0.2);
        env.set_target(1.0);
        // 20 ms at 48 kHz = 960 stereo frames = 1920 interleaved samples
        let mut buf = vec![1.0f32; 960 * 2];
        env.apply(&mut buf);
        assert!((buf[0] - buf[1]).abs() < 1e-6);
        assert!(buf[0] > 0.2 && buf[0] < 0.21);
        assert!((buf[959 * 2] - 1.0).abs() < 1e-5);
        assert!((buf[959 * 2 + 1] - 1.0).abs() < 1e-5);
        // Verify monotonicity and bounded per-frame delta.
        let left: Vec<f32> = buf.chunks_exact(2).map(|p| p[0]).collect();
        assert!(left
            .windows(2)
            .all(|w| w[1] >= w[0] && (w[1] - w[0]) <= 0.002));
        // Instant mute on 0.0.
        env.set_target(0.0);
        let mut muted = vec![0.5f32; 16];
        env.apply(&mut muted);
        assert!(muted.iter().all(|&v| v == 0.0));
        // NaN target is treated as safe mute.
        env.set_target(f32::NAN);
        assert_eq!(env.current(), 0.0);
    }
    #[test]
    fn stereo_limiter_caps_peaks_preserves_stereo_image_and_releases() {
        let mut limiter = StereoLimiter::default();
        // Hot stereo burst: left = 2.0, right = -1.0 -> peak = 2.0 (> ceiling ~0.89125).
        let mut burst: Vec<f32> = (0..480).flat_map(|_| [2.0f32, -1.0]).collect();
        let engaged = limiter.process(&mut burst);
        assert_eq!(engaged, 480);
        for pair in burst.chunks_exact(2) {
            assert!(pair[0].abs() <= StereoLimiter::CEILING as f32 + 1e-5);
            assert!(pair[1].abs() <= StereoLimiter::CEILING as f32 + 1e-5);
            // Linked stereo gain preserves the 2:-1 channel ratio.
            assert!((pair[0] + 2.0 * pair[1]).abs() < 1e-5);
        }
        // Hold phase (5 ms = 240 frames) keeps gain pinned before release.
        let mut hold = vec![0.2f32; 240 * 2];
        let hold_engaged = limiter.process(&mut hold);
        assert_eq!(hold_engaged, 240);
        assert!((hold[0] - hold[478]).abs() < 1e-5);
        // Release over 1.2 s (15 time constants) brings gain cleanly back to unity.
        limiter.advance_silence(48_000 + 9_600);
        let mut clean = vec![0.5f32, -0.5];
        assert_eq!(limiter.process(&mut clean), 0);
        assert!((clean[0] - 0.5).abs() < 1e-5);
        // Reset restores unity immediately.
        let mut hot = vec![3.0f32, 3.0];
        assert_eq!(limiter.process(&mut hot), 1);
        limiter.reset();
        let mut quiet = vec![0.4f32, -0.4];
        assert_eq!(limiter.process(&mut quiet), 0);
        assert!((quiet[0] - 0.4).abs() < 1e-6);
    }
}

/// Align loopback packets with silence already emitted while the engine was idle.
/// Device positions prevent a delayed packet from replaying a period filled with synthetic silence.
#[derive(Default)]
pub struct CaptureTimeline {
    next: Option<u64>,
}
pub struct CapturePlan {
    pub silence: usize,
    pub skip: usize,
}
impl CaptureTimeline {
    pub fn packet(&mut self, position: u64, frames: usize, max_gap: usize) -> Result<CapturePlan> {
        let end = position
            .checked_add(frames as u64)
            .ok_or_else(|| anyhow::anyhow!("capture clock overflow"))?;
        let plan = if let Some(next) = self.next {
            let gap = position.saturating_sub(next);
            ensure!(gap <= max_gap as u64, "capture clock discontinuity");
            CapturePlan {
                silence: gap as usize,
                skip: next.saturating_sub(position).min(frames as u64) as usize,
            }
        } else {
            CapturePlan {
                silence: 0,
                skip: 0,
            }
        };
        self.next = Some(self.next.unwrap_or(end).max(end));
        Ok(plan)
    }
    pub fn silence(&mut self, frames: usize) {
        if let Some(next) = self.next.as_mut() {
            *next = next.saturating_add(frames as u64);
        }
    }
}
#[cfg(test)]
mod timeline_tests {
    use super::*;
    #[test]
    fn delayed_loopback_does_not_duplicate_synthetic_silence() {
        let mut clock = CaptureTimeline::default();
        let first = clock.packet(1000, 480, 4800).unwrap();
        assert_eq!(first.skip, 0);
        clock.silence(480);
        let delayed = clock.packet(1480, 480, 4800).unwrap();
        assert_eq!(delayed.skip, 480);
        let fresh = clock.packet(1960, 480, 4800).unwrap();
        assert_eq!(fresh.skip, 0);
        assert_eq!(fresh.silence, 0);
        let gap = clock.packet(2560, 480, 4800).unwrap();
        assert_eq!(gap.silence, 120);
        assert!(clock.packet(100000, 480, 4800).is_err());
    }
}
