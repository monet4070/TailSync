use anyhow::Result;
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use tailsync_audio::PCM_CAPACITY;
#[cfg(target_os = "macos")]
#[path = "native_mac.rs"]
mod platform;
#[cfg(target_os = "windows")]
#[path = "native_windows.rs"]
mod platform;
pub struct Metrics {
    #[cfg(all(target_os = "windows", feature = "wasapi-event-experiment"))]
    pub io_experiment: crate::wasapi_experiment::IoMetrics,
    pub unsupported_callback_samples: AtomicU64,
    pub device_recovering: AtomicBool,
    pub device_generation: AtomicU64,
    pub clock: std::time::Instant,
    pub overflow: AtomicU64,
    pub underruns: AtomicU64,
    pub callbacks: AtomicU64,
    pub rendered_samples: AtomicU64,
    pub capture_samples: AtomicU64,
    pub render_requested_samples: AtomicU64,
    pub last_callback_us: AtomicU64,
    pub max_callback_gap_us: AtomicU64,
    pub max_callback_samples: AtomicU64,
    pub last_underrun_us: AtomicU64,
    pub last_underrun_missing_samples: AtomicU64,
    pub min_playback_samples: AtomicU64,
    pub device_buffer_frames: AtomicU64,
    pub device_mix_rate: AtomicU64,
    pub device_default_period_100ns: AtomicU64,
    pub device_minimum_period_100ns: AtomicU64,
    pub device_padding_frames: AtomicU64,
    pub device_empty: AtomicU64,
    pub last_device_empty_us: AtomicU64,
    pub capture_discontinuities: AtomicU64,
    pub synthetic_silence_samples: AtomicU64,
}
impl Default for Metrics {
    fn default() -> Self {
        Self {
            #[cfg(all(target_os = "windows", feature = "wasapi-event-experiment"))]
            io_experiment: Default::default(),
            unsupported_callback_samples: AtomicU64::new(0),
            device_recovering: AtomicBool::new(false),
            device_generation: AtomicU64::new(0),
            clock: std::time::Instant::now(),
            overflow: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            callbacks: AtomicU64::new(0),
            rendered_samples: AtomicU64::new(0),
            capture_samples: AtomicU64::new(0),
            render_requested_samples: AtomicU64::new(0),
            last_callback_us: AtomicU64::new(0),
            max_callback_gap_us: AtomicU64::new(0),
            max_callback_samples: AtomicU64::new(0),
            last_underrun_us: AtomicU64::new(0),
            last_underrun_missing_samples: AtomicU64::new(0),
            min_playback_samples: AtomicU64::new(u64::MAX),
            device_buffer_frames: AtomicU64::new(0),
            device_mix_rate: AtomicU64::new(0),
            device_default_period_100ns: AtomicU64::new(0),
            device_minimum_period_100ns: AtomicU64::new(0),
            device_padding_frames: AtomicU64::new(0),
            device_empty: AtomicU64::new(0),
            last_device_empty_us: AtomicU64::new(0),
            capture_discontinuities: AtomicU64::new(0),
            synthetic_silence_samples: AtomicU64::new(0),
        }
    }
}
enum Side {
    Capture(Producer<f32>),
    Playback {
        consumer: Consumer<f32>,
        primed: bool,
        envelope: tailsync_audio::pcm::RenderEnvelope,
    },
}
pub struct Callback {
    side: Side,
    metrics: Arc<Metrics>,
    generation: u64,
    profile: tailsync_audio::profile::PlaybackProfile,
}
/// Invoked on exactly one native callback thread per stream. No allocation, locks, codec or logging.
unsafe extern "C" fn pcm(context: *mut std::ffi::c_void, buffer: *mut f32, count: u32) -> u32 {
    if context.is_null() || buffer.is_null() {
        return 0;
    }
    let callback = &mut *context.cast::<Callback>();
    callback.metrics.callbacks.fetch_add(1, Ordering::Relaxed);
    let now = callback.metrics.clock.elapsed().as_micros() as u64;
    let previous = callback
        .metrics
        .last_callback_us
        .swap(now, Ordering::Relaxed);
    if previous != 0 {
        callback
            .metrics
            .max_callback_gap_us
            .fetch_max(now.saturating_sub(previous), Ordering::Relaxed);
    }
    callback
        .metrics
        .max_callback_samples
        .fetch_max(count as u64, Ordering::Relaxed);
    let data = std::slice::from_raw_parts_mut(buffer, count as usize);
    if callback.metrics.device_recovering.load(Ordering::Acquire) {
        data.fill(0.);
        return if matches!(&callback.side, Side::Capture(_)) {
            0
        } else {
            count
        };
    }
    let generation = callback.metrics.device_generation.load(Ordering::Acquire);
    if generation != callback.generation {
        if let Side::Playback {
            consumer,
            primed,
            envelope,
        } = &mut callback.side
        {
            // A new endpoint must never play PCM queued for the previous device.
            let queued = consumer.slots();
            if queued > 0 {
                if let Ok(chunk) = consumer.read_chunk(queued) {
                    chunk.commit_all();
                }
            }
            *primed = false;
            *envelope = Default::default();
        }
        callback.generation = generation;
    }
    match &mut callback.side {
        Side::Capture(producer) => {
            let writable = (producer.slots().min(data.len()) / 2) * 2;
            callback
                .metrics
                .capture_samples
                .fetch_add(writable as u64, Ordering::Relaxed);
            if writable > 0 {
                if let Ok(chunk) = producer.write_chunk_uninit(writable) {
                    chunk.fill_from_iter(data[..writable].iter().map(|&value| {
                        if value.is_finite() {
                            value
                        } else {
                            0.
                        }
                    }));
                }
            }
            if writable < data.len() {
                callback.metrics.overflow.fetch_add(1, Ordering::Relaxed);
            }
            writable as u32
        }
        Side::Playback {
            consumer,
            primed,
            envelope,
        } => {
            // Prime enough PCM for the native shared engine's first buffer plus a 10ms margin.
            // This is startup silence, not a render underrun; no samples are consumed before priming.
            let Some(prime_samples) = callback.profile.priming_samples(
                callback
                    .metrics
                    .max_callback_samples
                    .load(Ordering::Relaxed) as usize,
            ) else {
                callback
                    .metrics
                    .unsupported_callback_samples
                    .store(data.len() as u64, Ordering::Release);
                data.fill(0.);
                return data.len() as u32;
            };
            let Some(readable) = tailsync_audio::pcm::playback_readable(
                consumer.slots(),
                data.len(),
                prime_samples,
                primed,
            ) else {
                data.fill(0.);
                return data.len() as u32;
            };
            callback
                .metrics
                .min_playback_samples
                .fetch_min(consumer.slots() as u64, Ordering::Relaxed);
            callback
                .metrics
                .render_requested_samples
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            if readable > 0 {
                if let Ok(chunk) = consumer.read_chunk(readable) {
                    let (first, second) = chunk.as_slices();
                    data[..first.len()].copy_from_slice(first);
                    data[first.len()..first.len() + second.len()].copy_from_slice(second);
                    chunk.commit_all();
                } else {
                    data[..readable].fill(0.);
                }
            }
            callback
                .metrics
                .rendered_samples
                .fetch_add(readable as u64, Ordering::Relaxed);
            data[readable..].fill(0.);
            envelope.apply(data, readable);
            if readable < data.len() {
                callback.metrics.underruns.fetch_add(1, Ordering::Relaxed);
                callback
                    .metrics
                    .last_underrun_us
                    .store(now, Ordering::Relaxed);
                callback
                    .metrics
                    .last_underrun_missing_samples
                    .store((data.len() - readable) as u64, Ordering::Relaxed);
            }
            data.len() as u32
        }
    }
}
pub enum Stream {
    Capture(Consumer<f32>),
    Playback(Producer<f32>),
}
pub struct Native {
    // Drop platform first: it must quiesce all callbacks before reclaiming callback memory.
    io: platform::Native,
    _callback: Box<Callback>,
    pub rate: f64,
    pub metrics: Arc<Metrics>,
}
impl Native {
    pub fn open(capture: bool) -> Result<(Self, Stream)> {
        Self::open_with_output(capture, None)
    }
    pub fn open_with_output(capture: bool, output_uid: Option<String>) -> Result<(Self, Stream)> {
        Self::open_with_profile(
            capture,
            output_uid,
            tailsync_audio::profile::PlaybackProfile::default(),
        )
    }
    pub fn open_with_profile(
        capture: bool,
        output_uid: Option<String>,
        profile: tailsync_audio::profile::PlaybackProfile,
    ) -> Result<(Self, Stream)> {
        profile.validate()?;
        let (producer, consumer) = RingBuffer::new(PCM_CAPACITY);
        let metrics = Arc::new(Metrics::default());
        let (side, stream) = if capture {
            (Side::Capture(producer), Stream::Capture(consumer))
        } else {
            (
                Side::Playback {
                    consumer,
                    primed: false,
                    envelope: Default::default(),
                },
                Stream::Playback(producer),
            )
        };
        let mut callback = Box::new(Callback {
            side,
            metrics: metrics.clone(),
            generation: 0,
            profile,
        });
        let io = platform::Native::open(
            capture,
            pcm,
            (&mut *callback as *mut Callback).cast(),
            metrics.clone(),
            output_uid,
        )?;
        let rate = io.rate();
        Ok((
            Self {
                io,
                _callback: callback,
                rate,
                metrics,
            },
            stream,
        ))
    }
    pub fn poll(&self) -> Result<()> {
        anyhow::ensure!(self.metrics.unsupported_callback_samples.load(Ordering::Acquire)==0,
            "output callback exceeds this audio mode; stop and select a compatible mode or output device");
        self.io.poll()
    }
    pub fn current_rate(&self) -> f64 {
        self.io.rate()
    }
}

pub fn self_check() -> Result<()> {
    #[cfg(target_os = "macos")]
    platform::verify_library()?;
    Ok(())
}

/// Exercise the actual callback without loading a native device or audio library.
#[cfg(test)]
pub(crate) fn offline_underrun_fixture(metrics: Arc<Metrics>) {
    let (mut producer, consumer) = RingBuffer::new(tailsync_audio::SAMPLES * 4);
    for _ in 0..tailsync_audio::SAMPLES * 3 {
        producer.push(0.1).unwrap();
    }
    let mut callback = Callback {
        side: Side::Playback {
            consumer,
            primed: false,
            envelope: Default::default(),
        },
        metrics,
        generation: 0,
        profile: Default::default(),
    };
    let mut buffer = [0.; tailsync_audio::SAMPLES];
    for _ in 0..4 {
        unsafe {
            pcm(
                (&mut callback as *mut Callback).cast(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn device_recovery_outputs_silence_and_new_generation_discards_previous_device_pcm() {
        use tailsync_audio::profile::{Mode, PlaybackProfile};
        for mode in [Mode::Compatibility, Mode::Latency, Mode::Continuity] {
            let profile = PlaybackProfile::for_mode(mode);
            let (mut producer, consumer) = RingBuffer::new(PCM_CAPACITY);
            let metrics = Arc::new(Metrics::default());
            for _ in 0..tailsync_audio::SAMPLES * 3 {
                producer.push(0.9).unwrap();
            }
            let mut callback = Callback {
                side: Side::Playback {
                    consumer,
                    primed: true,
                    envelope: Default::default(),
                },
                metrics: metrics.clone(),
                generation: 0,
                profile,
            };
            let mut samples = [1.; 960];
            metrics.device_recovering.store(true, Ordering::Release);
            unsafe {
                pcm(
                    (&mut callback as *mut Callback).cast(),
                    samples.as_mut_ptr(),
                    960,
                );
            }
            assert!(samples.iter().all(|v| *v == 0.));
            metrics.device_generation.store(1, Ordering::Release);
            metrics.device_recovering.store(false, Ordering::Release);
            unsafe {
                pcm(
                    (&mut callback as *mut Callback).cast(),
                    samples.as_mut_ptr(),
                    960,
                );
            }
            assert!(samples.iter().all(|v| *v == 0.));
            assert_eq!(producer.slots(), PCM_CAPACITY);
            for _ in 0..profile.priming_samples(960).unwrap() {
                producer.push(0.2).unwrap();
            }
            unsafe {
                pcm(
                    (&mut callback as *mut Callback).cast(),
                    samples.as_mut_ptr(),
                    960,
                );
            }
            assert!(samples.iter().all(|v| *v >= 0. && *v <= 0.2));
            assert!(samples.last().unwrap() > &0.19);
        }
    }
    #[test]
    fn callback_overflow_keeps_stereo_pairs_and_playback_underflow_fades_output() {
        let (producer, mut consumer) = RingBuffer::new(4);
        let metrics = Arc::new(Metrics::default());
        let mut callback = Callback {
            side: Side::Capture(producer),
            metrics: metrics.clone(),
            generation: 0,
            profile: Default::default(),
        };
        let mut samples = [1., 2., 3., 4., 5., 6.];
        assert_eq!(
            unsafe {
                pcm(
                    (&mut callback as *mut Callback).cast(),
                    samples.as_mut_ptr(),
                    6,
                )
            },
            4
        );
        assert_eq!(metrics.overflow.load(Ordering::Relaxed), 1);
        assert_eq!(consumer.pop().unwrap(), 1.);
        assert_eq!(consumer.pop().unwrap(), 2.);
        assert_eq!(consumer.pop().unwrap(), 3.);
        assert_eq!(consumer.pop().unwrap(), 4.);
        let (mut producer, consumer) = RingBuffer::new(4);
        producer.push(0.2).unwrap();
        producer.push(-0.2).unwrap();
        let mut callback = Callback {
            side: Side::Playback {
                consumer,
                primed: true,
                envelope: Default::default(),
            },
            metrics: metrics.clone(),
            generation: 0,
            profile: Default::default(),
        };
        assert_eq!(
            unsafe {
                pcm(
                    (&mut callback as *mut Callback).cast(),
                    samples.as_mut_ptr(),
                    6,
                )
            },
            6
        );
        assert!(samples[0] > 0. && samples[0] <= 0.2);
        assert!(samples[0] > samples[2] && samples[2] > samples[4]);
        for pair in samples.chunks_exact(2) {
            assert_eq!(pair[0], -pair[1]);
        }
        assert_eq!(metrics.underruns.load(Ordering::Relaxed), 1);
    }
}
