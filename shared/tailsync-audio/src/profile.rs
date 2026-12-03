//! Versioned fixed experimental profiles. Runtime changes require a new session;
//! neither peer nor IPC may silently substitute different parameters.
use crate::{jitter::JitterBufferConfig, CHANNELS, PCM_CAPACITY, SAMPLES};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
pub const PROFILE_VERSION: u8 = 1;
pub const WORKER_PROTOCOL: u16 = 4;
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Compatibility,
    Latency,
    Continuity,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlaybackProfile {
    pub version: u8,
    pub mode: Mode,
    pub network_wait_ms: u16,
    pub jitter_capacity_frames: u8,
    pub pcm_target_ms: u16,
    pub max_callback_frames: u16,
}
impl PlaybackProfile {
    pub const fn for_mode(mode: Mode) -> Self {
        let (wait, capacity, pcm, callback) = match mode {
            Mode::Compatibility => (30, 8, 20, 3840),
            Mode::Latency => (20, 8, 20, 1440),
            Mode::Continuity => (80, 16, 40, 2048),
        };
        Self {
            version: PROFILE_VERSION,
            mode,
            network_wait_ms: wait,
            jitter_capacity_frames: capacity,
            pcm_target_ms: pcm,
            max_callback_frames: callback,
        }
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            *self == Self::for_mode(self.mode),
            "unsupported audio profile version or parameters"
        );
        Ok(())
    }
    pub fn jitter_config(&self) -> Result<JitterBufferConfig> {
        self.validate()?;
        let startup = self.network_wait_ms as usize / 10;
        let capacity = self.jitter_capacity_frames as usize;
        let (min_frames, max_frames) = match self.mode {
            Mode::Latency => (2, 6),
            Mode::Compatibility => (3, 6),
            Mode::Continuity => (6, 14),
        };
        JitterBufferConfig::with_adaptive(startup, min_frames, max_frames, capacity)
    }
    pub fn pcm_target_frames(&self) -> usize {
        self.pcm_target_ms as usize * 48
    }
    /// No allocation or error formatting on the callback. None means the device
    /// request cannot fit this profile; callback returns silence and worker fails.
    pub fn priming_samples(&self, requested_samples: usize) -> Option<usize> {
        if !requested_samples.is_multiple_of(CHANNELS)
            || requested_samples / CHANNELS > self.max_callback_frames as usize
        {
            return None;
        }
        let threshold = if self.mode == Mode::Compatibility {
            SAMPLES * 3
        } else {
            (self.pcm_target_frames() * CHANNELS).max(requested_samples + SAMPLES)
        };
        (threshold <= PCM_CAPACITY).then_some(threshold)
    }
}
impl Default for PlaybackProfile {
    fn default() -> Self {
        Self::for_mode(Mode::Compatibility)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_exact_versioned_presets_cross_the_boundary() {
        for mode in [Mode::Compatibility, Mode::Latency, Mode::Continuity] {
            let profile = PlaybackProfile::for_mode(mode);
            assert!(profile.validate().is_ok());
            let json = serde_json::to_value(profile).unwrap();
            assert_eq!(
                serde_json::from_value::<PlaybackProfile>(json).unwrap(),
                profile
            );
            let mut bad = profile;
            bad.pcm_target_ms += 1;
            assert!(bad.validate().is_err());
            bad = profile;
            bad.version += 1;
            assert!(bad.validate().is_err());
        }
        let mut value = serde_json::to_value(PlaybackProfile::default()).unwrap();
        value["unknown"] = 1.into();
        assert!(serde_json::from_value::<PlaybackProfile>(value).is_err());
    }
    #[test]
    fn callback_bounds_and_priming_preserve_baseline_and_reject_impossible_modes() {
        let baseline = PlaybackProfile::default();
        assert_eq!(baseline.priming_samples(960), Some(2880));
        let low = PlaybackProfile::for_mode(Mode::Latency);
        assert_eq!(low.priming_samples(2112), Some(3072));
        assert!(low.priming_samples(4096).is_none());
        let continuity = PlaybackProfile::for_mode(Mode::Continuity);
        assert_eq!(continuity.priming_samples(4096), Some(5056));
        assert!(continuity.priming_samples(8192).is_none());
        assert!(low.priming_samples(13).is_none());
    }
}
