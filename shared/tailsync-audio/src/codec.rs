use crate::{wire::HEADER, FRAME, MAX_DATAGRAM, RATE, SAMPLES};
use anyhow::{ensure, Result};
use rubato::{
    Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use tailsync_opus::{Application, Bitrate, Channels, Decoder, Encoder};
/// Reports the statically linked libopus version (e.g. "libopus 1.6.1").
pub fn opus_version() -> &'static str {
    tailsync_opus::version()
}

/// Validated metadata extracted from an Opus packet before jitter-buffer admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpusPacketInfo {
    pub samples_per_channel: usize,
    pub frames: usize,
    pub has_lbrr: bool,
}

/// Validates Opus packet framing and 10 ms duration before admitting it to the
/// jitter buffer, and queries libopus 1.6.1's native `opus_packet_has_lbrr`
/// so single-frame loss can use in-band FEC when the next packet carries it.
pub fn inspect_opus_packet(payload: &[u8]) -> Result<OpusPacketInfo> {
    ensure!(
        !payload.is_empty() && payload.len() <= MAX_DATAGRAM - HEADER,
        "invalid Opus packet length"
    );
    let frames = tailsync_opus::packet_parse_nb_frames(payload)?;
    let samples_per_channel = tailsync_opus::packet_get_nb_samples(payload, RATE as u32)?;
    ensure!(
        samples_per_channel == FRAME,
        "unexpected Opus packet duration"
    );
    let has_lbrr = tailsync_opus::packet_has_lbrr(payload)?;
    Ok(OpusPacketInfo {
        samples_per_channel,
        frames,
        has_lbrr,
    })
}

/// Active sender encoder parameters selected by `EncoderAdaptation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSettings {
    pub bitrate_kbps: u16,
    pub loss_hint_pct: u8,
}

impl Default for EncoderSettings {
    fn default() -> Self {
        Self {
            bitrate_kbps: 192,
            loss_hint_pct: 0,
        }
    }
}

/// Closed-loop receiver-feedback controller that keeps pristine 192 kbit/s CELT
/// on healthy links, steps bitrate down and activates Opus LBRR in-band FEC under
/// sustained packet loss, and recovers slowly with hysteresis.
pub struct EncoderAdaptation {
    bitrate_index: usize,
    loss_hint_pct: u8,
    last_report_seq: Option<u16>,
    last_feedback_at: Option<std::time::Instant>,
    healthy_streak: u8,
}

impl Default for EncoderAdaptation {
    fn default() -> Self {
        Self::new()
    }
}

impl EncoderAdaptation {
    const BITRATES_KBPS: [u16; 4] = [96, 128, 160, 192];
    const HEALTHY_WINDOWS_TO_RECOVER: u8 = 6; // 3.0 s at 500 ms feedback cadence
    const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(4);

    pub fn new() -> Self {
        Self {
            bitrate_index: Self::BITRATES_KBPS.len() - 1,
            loss_hint_pct: 0,
            last_report_seq: None,
            last_feedback_at: None,
            healthy_streak: 0,
        }
    }

    pub fn settings(&self) -> EncoderSettings {
        EncoderSettings {
            bitrate_kbps: Self::BITRATES_KBPS[self.bitrate_index],
            loss_hint_pct: self.loss_hint_pct,
        }
    }

    pub fn on_feedback(
        &mut self,
        fb: crate::wire::FeedbackPacket,
        now: std::time::Instant,
    ) -> Option<EncoderSettings> {
        if let Some(prev) = self.last_report_seq {
            let delta = fb.report_seq.wrapping_sub(prev);
            if delta == 0 || delta >= 32_768 {
                return None;
            }
        }
        self.last_report_seq = Some(fb.report_seq);
        self.last_feedback_at = Some(now);

        let before = self.settings();
        if fb.loss_permille >= 10 || fb.late_permille >= 30 {
            self.healthy_streak = 0;
            if fb.loss_permille >= 10 {
                // Opus Hybrid/LBRR needs packet_loss_perc >= 10 to reliably emit LBRR.
                let hint = ((fb.loss_permille / 10).clamp(10, 20)) as u8;
                self.loss_hint_pct = self.loss_hint_pct.max(hint);
            }
            if (fb.loss_permille >= 20 || fb.late_permille >= 30) && self.bitrate_index > 0 {
                self.bitrate_index -= 1;
            }
        } else if fb.loss_permille <= 5 && fb.late_permille <= 10 {
            self.healthy_streak = self.healthy_streak.saturating_add(1);
            if self.healthy_streak >= Self::HEALTHY_WINDOWS_TO_RECOVER {
                self.healthy_streak = 0;
                if self.loss_hint_pct > 0 {
                    self.loss_hint_pct = 0;
                } else if self.bitrate_index + 1 < Self::BITRATES_KBPS.len() {
                    self.bitrate_index += 1;
                }
            }
        } else {
            self.healthy_streak = 0;
        }
        let after = self.settings();
        (after != before).then_some(after)
    }

    /// If feedback stops arriving (e.g. talking to a legacy peer), smoothly return
    /// to baseline 192 kbit/s with 0% loss hint so quality never stays degraded.
    pub fn poll_stale(&mut self, now: std::time::Instant) -> Option<EncoderSettings> {
        let last = self.last_feedback_at?;
        if now.saturating_duration_since(last) < Self::STALE_AFTER {
            return None;
        }
        self.last_feedback_at = None;
        self.healthy_streak = 0;
        let before = self.settings();
        self.bitrate_index = Self::BITRATES_KBPS.len() - 1;
        self.loss_hint_pct = 0;
        let after = self.settings();
        (after != before).then_some(after)
    }
}

pub struct OpusEncoder(Encoder);
impl OpusEncoder {
    pub fn new() -> Result<Self> {
        let mut encoder = Encoder::new(RATE as u32, Channels::Stereo, Application::Audio)?;
        encoder.set_bitrate(Bitrate::Bits(192_000))?;
        encoder.set_vbr(true)?;
        encoder.set_inband_fec(true)?;
        Ok(Self(encoder))
    }
    pub fn apply_adaptation(&mut self, settings: EncoderSettings) -> Result<()> {
        self.0
            .set_bitrate(Bitrate::Bits(i32::from(settings.bitrate_kbps) * 1000))?;
        self.0
            .set_packet_loss_perc(i32::from(settings.loss_hint_pct))?;
        Ok(())
    }
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>> {
        let mut packet = Vec::with_capacity(MAX_DATAGRAM - HEADER);
        self.encode_into(pcm, &mut packet)?;
        Ok(packet)
    }
    pub fn encode_into(&mut self, pcm: &[f32], out: &mut Vec<u8>) -> Result<usize> {
        ensure!(
            pcm.len() == SAMPLES && pcm.iter().all(|v| v.is_finite()),
            "invalid PCM frame"
        );
        out.resize(MAX_DATAGRAM - HEADER, 0);
        let len = self.0.encode_float(pcm, out)?;
        out.truncate(len);
        Ok(len)
    }
}
pub struct OpusDecoder {
    inner: Decoder,
    losses: u32,
    gain: f32,
    /// True only after decoding a SILK or Hybrid packet (RFC 6716 TOC bit 7 == 0).
    /// Per libopus `opus_decode_native`, `decode_fec=1` silently falls back to PLC
    /// whenever the decoder is currently in CELT-only mode (`st->mode == MODE_CELT_ONLY`).
    last_mode_supports_fec: bool,
}

/// One receiver pipeline owns all codec/filter history across jitter decisions.
/// Keeping this boundary together prevents sequence skips from accidentally
/// feeding a new timeline through old PLC or resampler state.
pub struct PlayoutDecoder {
    decoder: OpusDecoder,
    resampler: RateConverter,
}
impl PlayoutDecoder {
    pub fn max_output_samples(&self) -> usize {
        self.resampler.max_output_samples()
    }
    pub fn new() -> Result<Self> {
        Self::with_pcm_target_frames(FRAME * 2)
    }
    /// Offline profile experiments share the exact production occupancy controller.
    /// The deployed worker continues to call new() with its existing 20ms target.
    pub fn with_pcm_target_frames(target_frames: usize) -> Result<Self> {
        Ok(Self {
            decoder: OpusDecoder::new()?,
            resampler: RateConverter::with_target_frames(RATE as f64, FRAME, target_frames)?,
        })
    }
    pub fn render(
        &mut self,
        playout: crate::jitter::Playout,
        occupancy: usize,
        stats: &mut crate::jitter::Stats,
    ) -> Result<Vec<f32>> {
        let mut out = Vec::with_capacity(self.max_output_samples());
        self.render_into(playout, occupancy, stats, &mut out)?;
        Ok(out)
    }
    pub fn render_into(
        &mut self,
        playout: crate::jitter::Playout,
        occupancy: usize,
        stats: &mut crate::jitter::Stats,
        out: &mut Vec<f32>,
    ) -> Result<()> {
        if playout.discontinuity {
            stats.decoder_resets += 1;
            self.decoder.reset()?;
            self.resampler.reset();
        } else {
            ensure!(
                playout.skipped_frames < 4,
                "unmarked audio timeline discontinuity"
            );
            for _ in 0..playout.skipped_frames {
                let _ = self.decoder.decode(&[])?;
                stats.scheduler_plc_frames += 1;
            }
        }
        let pcm = if let Some(packet) = playout.packet.as_ref() {
            match self.decoder.decode(&packet.payload) {
                Ok(pcm) => pcm,
                Err(_) => {
                    stats.decode_errors += 1;
                    stats.plc_frames += 1;
                    self.decoder.decode(&[])?
                }
            }
        } else if let Some(fec_payload) = playout
            .fec_payload
            .as_ref()
            .filter(|payload| self.decoder.can_decode_fec(payload))
        {
            match self.decoder.decode_fec(fec_payload) {
                Ok(pcm) => {
                    stats.fec_recovered += 1;
                    pcm
                }
                Err(_) => {
                    stats.fec_failures += 1;
                    stats.plc_frames += 1;
                    self.decoder.decode(&[])?
                }
            }
        } else {
            stats.plc_frames += 1;
            self.decoder.decode(&[])?
        };
        stats.decoded_samples += pcm.len() as u64;
        stats.decoded_peak = pcm
            .iter()
            .map(|v| v.abs())
            .fold(stats.decoded_peak, f32::max);
        self.resampler.convert_into_with_timing(
            &pcm,
            Some(occupancy),
            playout.pcm_time_adjustment,
            out,
        )
    }
}
impl OpusDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            inner: Decoder::new(RATE as u32, Channels::Stereo)?,
            losses: 0,
            gain: 1.,
            last_mode_supports_fec: false,
        })
    }
    /// A deliberate timeline jump must not reuse PLC/overlap history from old audio.
    pub fn reset(&mut self) -> Result<()> {
        self.inner.reset_state()?;
        self.losses = 0;
        self.gain = 0.;
        self.last_mode_supports_fec = false;
        Ok(())
    }
    /// Returns true only when libopus will actually execute SILK/Hybrid LBRR FEC
    /// instead of silently falling back to PLC (`opus_decoder.c`: both previous
    /// decoder mode and incoming packet must be non-CELT-only).
    pub fn can_decode_fec(&self, next_packet: &[u8]) -> bool {
        self.last_mode_supports_fec && !next_packet.is_empty() && (next_packet[0] & 0x80) == 0
    }
    /// Decode in-band LBRR FEC for one missing 10 ms frame from the next packet.
    pub fn decode_fec(&mut self, next_packet: &[u8]) -> Result<[f32; SAMPLES]> {
        ensure!(
            self.can_decode_fec(next_packet),
            "decoder state or packet cannot perform Opus LBRR FEC"
        );
        let mut out = [0.0; SAMPLES];
        ensure!(
            self.inner.decode_float(next_packet, &mut out, true)? == FRAME,
            "unexpected Opus FEC duration"
        );
        self.losses = 0;
        let from = self.gain;
        if from < 1.0 {
            for (i, pair) in out.chunks_exact_mut(2).enumerate() {
                let gain = from + (1. - from) * ((i + 1) as f32 / 240.).min(1.);
                for value in pair {
                    *value *= gain;
                }
            }
        }
        self.gain = 1.;
        Ok(out)
    }
    /// Empty input invokes libopus packet-loss concealment for exactly one 10ms frame.
    pub fn decode(&mut self, packet: &[u8]) -> Result<[f32; SAMPLES]> {
        let mut out = [0.0; SAMPLES];
        ensure!(
            self.inner.decode_float(packet, &mut out, false)? == FRAME,
            "unexpected Opus duration"
        );
        if packet.is_empty() {
            self.losses = self.losses.saturating_add(1);
            // Preserve Opus concealment for isolated 10/20ms holes. A burst must
            // not extend a voiced syllable into a metallic tail: fade the next
            // 20ms to silence, while still advancing the codec's loss state.
            let target = (1. - self.losses.saturating_sub(2) as f32 / 2.).max(0.);
            let from = self.gain;
            for (i, pair) in out.chunks_exact_mut(2).enumerate() {
                let gain = from + (target - from) * (i + 1) as f32 / FRAME as f32;
                for value in pair {
                    *value *= gain;
                }
            }
            self.gain = target;
        } else {
            self.losses = 0;
            self.last_mode_supports_fec = (packet[0] & 0x80) == 0;
            // After a muted hole or timeline reset, ease in over 5ms. Isolated
            // loss recovery at unit gain keeps libopus' own transition intact.
            let from = self.gain;
            for (i, pair) in out.chunks_exact_mut(2).enumerate() {
                let gain = from + (1. - from) * ((i + 1) as f32 / 240.).min(1.);
                for value in pair {
                    *value *= gain;
                }
            }
            self.gain = 1.;
        }
        Ok(out)
    }
}
/// Rubato runs outside the callback. The controller uses output occupancy to correct independent clocks.
pub struct RateConverter {
    inner: SincFixedIn<f32>,
    input: Vec<Vec<f32>>,
    output: Vec<Vec<f32>>,
    base_ratio: f64,
    integral: f64,
    target_frames: usize,
}
impl RateConverter {
    pub fn max_output_samples(&self) -> usize {
        self.inner.output_frames_max() * 2
    }
    pub fn reset(&mut self) {
        self.inner.reset();
        self.integral = 0.;
    }
    pub fn new(input_rate: f64, input_frames: usize) -> Result<Self> {
        Self::with_target_frames(input_rate, input_frames, FRAME * 2)
    }
    pub fn with_target_frames(
        input_rate: f64,
        input_frames: usize,
        target_frames: usize,
    ) -> Result<Self> {
        ensure!(
            (1..=crate::PCM_CAPACITY / crate::CHANNELS).contains(&target_frames),
            "invalid PCM target frames"
        );
        ensure!(
            (8000.0..=192000.0).contains(&input_rate),
            "unsupported sample rate"
        );
        let ratio = RATE as f64 / input_rate;
        let parameters = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: 0.95,
            interpolation: SincInterpolationType::Linear,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };
        let inner = SincFixedIn::new(ratio, 1.01, parameters, input_frames, 2)?;
        let input = inner.input_buffer_allocate(true);
        let output = inner.output_buffer_allocate(true);
        Ok(Self {
            inner,
            input,
            output,
            base_ratio: ratio,
            integral: 0.0,
            target_frames,
        })
    }
    pub fn convert(&mut self, input: &[f32], occupancy_frames: Option<usize>) -> Result<Vec<f32>> {
        let mut out = Vec::with_capacity(self.max_output_samples());
        self.convert_into(input, occupancy_frames, &mut out)?;
        Ok(out)
    }
    pub fn convert_into(
        &mut self,
        input: &[f32],
        occupancy_frames: Option<usize>,
        out: &mut Vec<f32>,
    ) -> Result<()> {
        self.convert_into_with_timing(input, occupancy_frames, 0.0, out)
    }
    fn convert_into_with_timing(
        &mut self,
        input: &[f32],
        occupancy_frames: Option<usize>,
        pcm_time_adjustment: f64,
        out: &mut Vec<f32>,
    ) -> Result<()> {
        ensure!(
            input.len() == self.input[0].len() * 2,
            "resampler input length"
        );
        if let Some(occupancy) = occupancy_frames {
            let error = occupancy as f64 - self.target_frames as f64;
            self.integral = (self.integral + error * 0.000002).clamp(-0.0008, 0.0008);
            let correction = (error * 0.0000005 + self.integral).clamp(-0.001, 0.001);
            self.inner.set_resample_ratio(
                self.base_ratio * (1.0 + pcm_time_adjustment - correction),
                true,
            )?;
        }
        for (i, pair) in input.chunks_exact(2).enumerate() {
            self.input[0][i] = pair[0];
            self.input[1][i] = pair[1];
        }
        let (_, frames) = self
            .inner
            .process_into_buffer(&self.input, &mut self.output, None)?;
        out.clear();
        if out.capacity() < frames * 2 {
            out.reserve(frames * 2 - out.capacity());
        }
        for i in 0..frames {
            out.push(self.output[0][i]);
            out.push(self.output[1][i]);
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn experimental_target_preserves_default_pcm_and_bounds() {
        let mut old_default = RateConverter::new(48000., FRAME).unwrap();
        let mut explicit = RateConverter::with_target_frames(48000., FRAME, 960).unwrap();
        for n in 0..50 {
            let pcm: Vec<_> = (0..SAMPLES)
                .map(|i| ((i + n * SAMPLES) as f32 * 0.03).sin() * 0.1)
                .collect();
            assert_eq!(
                old_default.convert(&pcm, Some(800 + n * 4)).unwrap(),
                explicit.convert(&pcm, Some(800 + n * 4)).unwrap()
            );
        }
        assert!(RateConverter::with_target_frames(48000., FRAME, 0).is_err());
        assert!(RateConverter::with_target_frames(48000., FRAME, crate::PCM_CAPACITY).is_err());
    }
    #[test]
    fn receiver_pipeline_recovers_after_loss_and_resync_without_old_tone() {
        use crate::{
            jitter::{JitterBuffer, Playout, Stats},
            wire::Packet,
        };
        use std::time::{Duration, Instant};
        let mut encoder = OpusEncoder::new().unwrap();
        let mut pipeline = PlayoutDecoder::new().unwrap();
        let mut jitter = JitterBuffer::new();
        let start = Instant::now();
        let mut output_energy = 0.;
        for sequence in 0..100u64 {
            let pcm: Vec<_> = (0..FRAME)
                .flat_map(|i| {
                    let x = ((sequence as usize * FRAME + i) as f32 * 220. * std::f32::consts::TAU
                        / RATE as f32)
                        .sin()
                        * 0.3;
                    [x, -x]
                })
                .collect();
            let payload = encoder.encode(&pcm).unwrap();
            if !(40..48).contains(&sequence) {
                jitter.insert(
                    Packet {
                        session: [1; 16],
                        sequence,
                        timestamp: sequence * FRAME as u64,
                        payload,
                    },
                    start + Duration::from_millis(sequence * 10),
                );
            }
            if let Some(playout) = jitter.pop(start + Duration::from_millis(sequence * 10)) {
                let samples = pipeline.render(playout, 960, &mut jitter.stats).unwrap();
                if sequence > 60 {
                    output_energy += samples.iter().map(|v| v * v).sum::<f32>();
                }
                assert!(samples.iter().all(|v| v.is_finite()));
            }
        }
        assert!(output_energy > 1. && jitter.stats.decode_errors == 0);
        let mut silent_encoder = OpusEncoder::new().unwrap();
        let clean_silence = Packet {
            session: [1; 16],
            sequence: 500,
            timestamp: 500 * FRAME as u64,
            payload: silent_encoder.encode(&[0.; SAMPLES]).unwrap(),
        };
        let output = pipeline
            .render(
                Playout {
                    packet: Some(clean_silence),
                    fec_payload: None,
                    discontinuity: true,
                    skipped_frames: 400,
                    pcm_time_adjustment: 0.0,
                },
                960,
                &mut Stats::default(),
            )
            .unwrap();
        assert!(output.iter().all(|v| v.abs() < 0.000001));
    }
    #[test]
    fn burst_loss_fades_voiced_tails_without_changing_healthy_or_isolated_loss() {
        let mut encoder = OpusEncoder::new().unwrap();
        let mut decoder = OpusDecoder::new().unwrap();
        let mut reference = Decoder::new(RATE as u32, Channels::Stereo).unwrap();
        for frame in 0..110 {
            let pcm: Vec<_> = (0..FRAME)
                .flat_map(|i| {
                    let t = (frame * FRAME + i) as f32 / RATE as f32;
                    let x = (t * 220. * std::f32::consts::TAU).sin() * 0.3;
                    [x, -x]
                })
                .collect();
            let encoded = encoder.encode(&pcm).unwrap();
            let lost = (80..90).contains(&frame);
            let packet = if lost { &[][..] } else { &encoded };
            let output = decoder.decode(packet).unwrap();
            let mut raw = [0.; SAMPLES];
            reference.decode_float(packet, &mut raw, false).unwrap();
            if frame < 82 {
                assert_eq!(output, raw);
            }
            if (84..90).contains(&frame) {
                assert_eq!(output, [0.; SAMPLES]);
            }
            if frame == 90 {
                assert!(output[0].abs() <= raw[0].abs() / 200.);
                assert_eq!(&output[480..], &raw[480..]);
            }
            assert!(output.iter().all(|v| v.is_finite() && v.abs() <= 1.));
        }
        decoder.reset().unwrap();
        assert_eq!(decoder.decode(&[]).unwrap(), [0.; SAMPLES]);
    }
    #[test]
    fn resampler_reset_does_not_leak_previous_tone_into_new_timeline() {
        let mut converter = RateConverter::new(48000., FRAME).unwrap();
        for _ in 0..10 {
            converter.convert(&[0.5; SAMPLES], Some(960)).unwrap();
        }
        converter.reset();
        assert!(converter
            .convert(&[0.; SAMPLES], Some(960))
            .unwrap()
            .iter()
            .all(|v| *v == 0.));
    }
    #[test]
    fn stereo_signal_roundtrip_and_plc() {
        let mut enc = OpusEncoder::new().unwrap();
        let mut dec = OpusDecoder::new().unwrap();
        let mut left = 0.;
        let mut right = 0.;
        for frame in 0..100 {
            let pcm: Vec<_> = (0..FRAME)
                .flat_map(|i| {
                    let t = (frame * FRAME + i) as f32 / RATE as f32;
                    [(t * 440. * std::f32::consts::TAU).sin() * 0.3, 0.]
                })
                .collect();
            let packet = enc.encode(&pcm).unwrap();
            let out = dec.decode(&packet).unwrap();
            for p in out.chunks_exact(2) {
                left += p[0] * p[0];
                right += p[1] * p[1];
            }
        }
        assert!(left > 100. && right < left * 0.01);
        assert!(dec.decode(&[]).unwrap().iter().all(|v| v.is_finite()));
    }
    #[test]
    fn downsampling_filters_ultrasonic_aliases() {
        fn energy(frequency: f32) -> f64 {
            let mut converter = RateConverter::new(96000., 960).unwrap();
            let mut total = 0.;
            for block in 0..50 {
                let input: Vec<_> = (0..960)
                    .flat_map(|i| {
                        let t = (block * 960 + i) as f32 / 96000.;
                        let v = (std::f32::consts::TAU * frequency * t).sin() * 0.25;
                        [v, v]
                    })
                    .collect();
                let output = converter.convert(&input, None).unwrap();
                if block > 2 {
                    total += output.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>();
                }
            }
            total
        }
        assert!(energy(30000.) < energy(1000.) * 0.001);
    }
    #[test]
    fn normalizes_44100_and_bounds_clock_correction() {
        let mut r = RateConverter::new(44100., 441).unwrap();
        let mut frames = 0;
        for _ in 0..1000 {
            frames += r.convert(&vec![0.; 882], None).unwrap().len() / 2;
        }
        assert!((479_900..480_100).contains(&frames));
        let mut r = RateConverter::new(48000., 480).unwrap();
        for _ in 0..1000 {
            let out = r.convert(&[0.; SAMPLES], Some(8000)).unwrap();
            assert!(out.len() < SAMPLES + 8);
            assert!(out.len() <= r.max_output_samples());
        }
        assert!(r.max_output_samples() < crate::PCM_CAPACITY);
    }
    #[test]
    fn inspect_opus_packet_validates_framing_and_detects_lbrr_for_fec_recovery() {
        use crate::jitter::{Playout, Stats};
        let mut music_enc = OpusEncoder::new().unwrap();
        let tone: Vec<f32> = (0..FRAME)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let s = (t * 330. * std::f32::consts::TAU).sin() * 0.3;
                [s, -s]
            })
            .collect();
        let music_pkt = music_enc.encode(&tone).unwrap();
        let info = inspect_opus_packet(&music_pkt).unwrap();
        assert_eq!(opus_version(), "libopus 1.6.1");
        assert_eq!(info.samples_per_channel, FRAME);
        assert!(info.frames >= 1);
        // Empty, truncated, or wrong-duration (20 ms) packets must be rejected before admission.
        assert!(inspect_opus_packet(&[]).is_err());
        assert!(inspect_opus_packet(&[0xFF]).is_err());
        let mut enc_20ms = Encoder::new(RATE as u32, Channels::Stereo, Application::Audio).unwrap();
        let mut pkt_20ms = vec![0u8; 512];
        let len_20ms = enc_20ms
            .encode_float(&vec![0.0f32; FRAME * 4], &mut pkt_20ms)
            .unwrap();
        pkt_20ms.truncate(len_20ms);
        assert!(inspect_opus_packet(&pkt_20ms).is_err());

        // Generate SILK/Hybrid VoIP 10 ms packets with in-band FEC enabled and verify
        // LBRR detection plus PlayoutDecoder FEC recovery and corrupt-FEC PLC fallback.
        let mut voip_enc = Encoder::new(RATE as u32, Channels::Stereo, Application::Voip).unwrap();
        voip_enc.set_bitrate(Bitrate::Bits(48_000)).unwrap();
        voip_enc.set_inband_fec(true).unwrap();
        voip_enc.set_packet_loss_perc(20).unwrap();
        let mut packets = Vec::new();
        for frame in 0..25 {
            let pcm: Vec<f32> = (0..FRAME)
                .flat_map(|i| {
                    let t = (frame * FRAME + i) as f32 / RATE as f32;
                    let s = ((t * 240. * std::f32::consts::TAU).sin()
                        + 0.5 * (t * 520. * std::f32::consts::TAU).sin())
                        * 0.25;
                    [s, s]
                })
                .collect();
            let mut buf = vec![0u8; 512];
            let len = voip_enc.encode_float(&pcm, &mut buf).unwrap();
            buf.truncate(len);
            packets.push(buf);
        }
        let lbrr_idx = packets
            .iter()
            .position(|pkt| inspect_opus_packet(pkt).unwrap().has_lbrr)
            .expect("expected VoIP Hybrid 10 ms stream with 20% loss hint to carry LBRR");
        assert!(lbrr_idx >= 1);

        let mut playout_decoder = PlayoutDecoder::new().unwrap();
        let mut stats = Stats::default();
        let mut render_buf = Vec::new();
        // Decode preceding packet normally, then recover a single lost frame via LBRR FEC.
        playout_decoder
            .render_into(
                Playout {
                    packet: Some(crate::wire::Packet {
                        session: [1; 16],
                        sequence: 0,
                        timestamp: 0,
                        payload: packets[lbrr_idx - 1].clone(),
                    }),
                    fec_payload: None,
                    discontinuity: false,
                    skipped_frames: 0,
                    pcm_time_adjustment: 0.0,
                },
                960,
                &mut stats,
                &mut render_buf,
            )
            .unwrap();
        playout_decoder
            .render_into(
                Playout {
                    packet: None,
                    fec_payload: Some(packets[lbrr_idx].clone()),
                    discontinuity: false,
                    skipped_frames: 0,
                    pcm_time_adjustment: 0.0,
                },
                960,
                &mut stats,
                &mut render_buf,
            )
            .unwrap();
        assert_eq!(stats.fec_recovered, 1);
        assert_eq!(stats.fec_failures, 0);
        assert_eq!(stats.plc_frames, 0);
        assert!(render_buf.iter().all(|v| v.is_finite()));
        assert!(render_buf.iter().map(|v| v * v).sum::<f32>() > 0.01);

        // Corrupted non-CELT FEC payload must fall back cleanly to PLC without failing the stream.
        playout_decoder
            .render_into(
                Playout {
                    packet: None,
                    fec_payload: Some(vec![0x03]),
                    discontinuity: false,
                    skipped_frames: 0,
                    pcm_time_adjustment: 0.0,
                },
                960,
                &mut stats,
                &mut render_buf,
            )
            .unwrap();
        assert_eq!(stats.fec_failures, 1);
        assert_eq!(stats.plc_frames, 1);
        assert!(render_buf.iter().all(|v| v.is_finite()));
    }
    #[test]
    fn celt_to_hybrid_boundary_loss_is_not_miscounted_as_fec_recovery() {
        use crate::jitter::{Playout, Stats};

        let mut encoder = OpusEncoder::new().unwrap();
        let make_pcm = |frame: usize| -> Vec<f32> {
            (0..FRAME)
                .flat_map(|i| {
                    let t = (frame * FRAME + i) as f32 / RATE as f32;
                    let s = ((t * 240. * std::f32::consts::TAU).sin()
                        + 0.4 * (t * 480. * std::f32::consts::TAU).sin())
                        * 0.25;
                    [s, s]
                })
                .collect()
        };

        // Warm up decoder in pure CELT mode (192 kbps, 0% loss hint).
        let mut playout_decoder = PlayoutDecoder::new().unwrap();
        let mut stats = Stats::default();
        let mut render_buf = Vec::new();
        for frame in 0..10 {
            let pkt = encoder.encode(&make_pcm(frame)).unwrap();
            assert_ne!(
                pkt[0] & 0x80,
                0,
                "expected CELT-only packet at 192 kbps / 0%"
            );
            playout_decoder
                .render_into(
                    Playout {
                        packet: Some(crate::wire::Packet {
                            session: [1; 16],
                            sequence: frame as u64,
                            timestamp: frame as u64 * FRAME as u64,
                            payload: pkt,
                        }),
                        fec_payload: None,
                        discontinuity: false,
                        skipped_frames: 0,
                        pcm_time_adjustment: 0.0,
                    },
                    960,
                    &mut stats,
                    &mut render_buf,
                )
                .unwrap();
        }

        // Switch encoder to Hybrid + LBRR (160 kbps, 10% loss hint) and collect packets.
        encoder
            .apply_adaptation(EncoderSettings {
                bitrate_kbps: 160,
                loss_hint_pct: 10,
            })
            .unwrap();
        let mut hybrid_packets = Vec::new();
        for frame in 10..40 {
            hybrid_packets.push(encoder.encode(&make_pcm(frame)).unwrap());
        }
        let first_lbrr = hybrid_packets
            .iter()
            .position(|p| inspect_opus_packet(p).unwrap().has_lbrr)
            .expect("expected Hybrid LBRR packet after adaptation");
        let second_lbrr = hybrid_packets[first_lbrr + 1..]
            .iter()
            .position(|p| inspect_opus_packet(p).unwrap().has_lbrr)
            .map(|offset| first_lbrr + 1 + offset)
            .expect("expected subsequent Hybrid LBRR packet");

        // Case 1: Loss right while decoder is STILL in CELT mode. Even though the
        // next packet carries LBRR, libopus would silently fall back to PLC — so
        // PlayoutDecoder must route to PLC and MUST NOT increment `fec_recovered`.
        playout_decoder
            .render_into(
                Playout {
                    packet: None,
                    fec_payload: Some(hybrid_packets[first_lbrr].clone()),
                    discontinuity: false,
                    skipped_frames: 0,
                    pcm_time_adjustment: 0.0,
                },
                960,
                &mut stats,
                &mut render_buf,
            )
            .unwrap();
        assert_eq!(stats.fec_recovered, 0);
        assert_eq!(stats.plc_frames, 1);

        // Case 2: Decode the Hybrid packet normally so decoder leaves CELT mode.
        // Then drop a frame followed by another LBRR packet: now real FEC executes
        // and differs from plain PLC.
        let mut plc_reference = OpusDecoder::new().unwrap();
        for pkt in hybrid_packets.iter().take(first_lbrr + 1) {
            let _ = plc_reference.decode(pkt).unwrap();
        }
        playout_decoder
            .render_into(
                Playout {
                    packet: Some(crate::wire::Packet {
                        session: [1; 16],
                        sequence: 100,
                        timestamp: 100 * FRAME as u64,
                        payload: hybrid_packets[first_lbrr].clone(),
                    }),
                    fec_payload: None,
                    discontinuity: false,
                    skipped_frames: 0,
                    pcm_time_adjustment: 0.0,
                },
                960,
                &mut stats,
                &mut render_buf,
            )
            .unwrap();
        let mut fec_probe = OpusDecoder::new().unwrap();
        for pkt in hybrid_packets.iter().take(first_lbrr + 1) {
            let _ = fec_probe.decode(pkt).unwrap();
        }
        let fec_pcm = fec_probe.decode_fec(&hybrid_packets[second_lbrr]).unwrap();
        let plc_pcm = plc_reference.decode(&[]).unwrap();
        assert_ne!(
            fec_pcm, plc_pcm,
            "expected Hybrid-mode decode_fec output to differ from plain PLC"
        );

        playout_decoder
            .render_into(
                Playout {
                    packet: None,
                    fec_payload: Some(hybrid_packets[second_lbrr].clone()),
                    discontinuity: false,
                    skipped_frames: 0,
                    pcm_time_adjustment: 0.0,
                },
                960,
                &mut stats,
                &mut render_buf,
            )
            .unwrap();
        assert_eq!(stats.fec_recovered, 1);
        assert_eq!(stats.plc_frames, 1);
    }
    #[test]
    fn buffer_reusing_encode_and_convert_match_allocating_paths() {
        let mut enc_a = OpusEncoder::new().unwrap();
        let mut enc_b = OpusEncoder::new().unwrap();
        let mut conv_a = RateConverter::new(48000., FRAME).unwrap();
        let mut conv_b = RateConverter::new(48000., FRAME).unwrap();
        let mut opus_buf = Vec::with_capacity(MAX_DATAGRAM);
        let mut pcm_buf = Vec::with_capacity(conv_b.max_output_samples());
        let initial_opus_cap = opus_buf.capacity();
        let initial_pcm_cap = pcm_buf.capacity();
        for frame in 0..20 {
            let pcm: Vec<f32> = (0..FRAME)
                .flat_map(|i| {
                    let t = (frame * FRAME + i) as f32 / RATE as f32;
                    let s = (t * 440. * std::f32::consts::TAU).sin() * 0.2;
                    [s, -s]
                })
                .collect();
            let a = enc_a.encode(&pcm).unwrap();
            enc_b.encode_into(&pcm, &mut opus_buf).unwrap();
            assert_eq!(a, opus_buf);
            let ra = conv_a.convert(&pcm, Some(960)).unwrap();
            conv_b.convert_into(&pcm, Some(960), &mut pcm_buf).unwrap();
            assert_eq!(ra, pcm_buf);
        }
        assert_eq!(opus_buf.capacity(), initial_opus_cap);
        assert_eq!(pcm_buf.capacity(), initial_pcm_cap);
    }
    #[test]
    fn encoder_adaptation_steps_down_activates_real_lbrr_fec_and_recovers_cleanly() {
        use crate::wire::FeedbackPacket;
        use std::time::{Duration, Instant};

        let start = Instant::now();
        let mut adapt = EncoderAdaptation::new();
        assert_eq!(
            adapt.settings(),
            EncoderSettings {
                bitrate_kbps: 192,
                loss_hint_pct: 0,
            }
        );

        let make_fb = |seq, loss_permille, late_permille| FeedbackPacket {
            session: [3; 16],
            report_seq: seq,
            loss_permille,
            late_permille,
            target_ms: 40,
            fec_recovered_delta: 0,
            flags: 0,
        };

        // Duplicate / out-of-order report_seq is ignored.
        let degraded = adapt
            .on_feedback(make_fb(1, 30, 0), start)
            .expect("3% loss should lower bitrate and enable FEC hint");
        assert_eq!(degraded.bitrate_kbps, 160);
        assert_eq!(degraded.loss_hint_pct, 10);
        assert!(adapt.on_feedback(make_fb(1, 50, 0), start).is_none());
        assert!(adapt.on_feedback(make_fb(0, 50, 0), start).is_none());

        // Verify that applying these adapted settings to the production Application::Audio
        // OpusEncoder on libopus 1.6.1 produces valid 10 ms packets carrying real LBRR FEC.
        let mut encoder = OpusEncoder::new().unwrap();
        encoder.apply_adaptation(degraded).unwrap();
        let mut saw_lbrr = false;
        for frame in 0..30 {
            let pcm: Vec<f32> = (0..FRAME)
                .flat_map(|i| {
                    let t = (frame * FRAME + i) as f32 / RATE as f32;
                    let s = ((t * 240. * std::f32::consts::TAU).sin()
                        + 0.4 * (t * 480. * std::f32::consts::TAU).sin())
                        * 0.25;
                    [s, s]
                })
                .collect();
            let pkt = encoder.encode(&pcm).unwrap();
            let info = inspect_opus_packet(&pkt).unwrap();
            assert_eq!(info.samples_per_channel, FRAME);
            if info.has_lbrr {
                saw_lbrr = true;
            }
        }
        assert!(
            saw_lbrr,
            "expected adapted Audio encoder on libopus 1.6.1 to emit LBRR under 10% loss hint"
        );

        // Six clean windows clear FEC hint first, next six clean windows restore 192 kbit/s.
        let mut seq = 2u16;
        let mut t = start;
        let mut cleared_fec = None;
        for _ in 0..6 {
            t += Duration::from_millis(500);
            cleared_fec = adapt.on_feedback(make_fb(seq, 0, 0), t);
            seq += 1;
        }
        assert_eq!(
            cleared_fec,
            Some(EncoderSettings {
                bitrate_kbps: 160,
                loss_hint_pct: 0,
            })
        );
        let mut restored = None;
        for _ in 0..6 {
            t += Duration::from_millis(500);
            restored = adapt.on_feedback(make_fb(seq, 0, 0), t);
            seq += 1;
        }
        assert_eq!(
            restored,
            Some(EncoderSettings {
                bitrate_kbps: 192,
                loss_hint_pct: 0,
            })
        );

        // Stale feedback timeout returns a degraded encoder back to baseline 192/0.
        assert!(adapt.on_feedback(make_fb(seq, 50, 0), t).is_some());
        assert!(adapt.poll_stale(t + Duration::from_secs(2)).is_none());
        assert_eq!(
            adapt.poll_stale(t + Duration::from_secs(5)),
            Some(EncoderSettings::default())
        );
    }
}
