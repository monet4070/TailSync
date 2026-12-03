//! Opt-in, metadata-only diagnostics. The media task only copies fixed-size
//! records into a preallocated bounded channel; serialization and I/O run here.
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::{BufWriter, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const QUEUE_RECORDS: usize = 512;
const FINISH_TIMEOUT: Duration = Duration::from_millis(150);
const END_RESERVE: usize = 2048;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    version: u8,
    enabled: bool,
    detail: bool,
    duration_seconds: u64,
    max_bytes: usize,
    expires_unix_ms: u64,
}
impl Config {
    fn validate(&self) -> Result<()> {
        ensure!(self.version == 1, "unsupported diagnostics config version");
        ensure!(
            (1..=900).contains(&self.duration_seconds),
            "diagnostics duration must be 1..900 seconds"
        );
        ensure!(
            (4096..=64 * 1024 * 1024).contains(&self.max_bytes),
            "diagnostics file budget must be 4096..67108864 bytes"
        );
        Ok(())
    }
}
fn unix_ms() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64)
}
pub fn config_path() -> Result<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = PathBuf::from(
        std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA unavailable"))?,
    );
    #[cfg(not(target_os = "windows"))]
    let base =
        PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME unavailable"))?)
            .join("Library/Application Support");
    Ok(base.join("TailSync/audio-diagnostics.json"))
}
fn load_config() -> Result<Option<Config>> {
    let path = config_path()?;
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(
        path.metadata()?.len() <= 4096,
        "diagnostics config too large"
    );
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    config.validate()?;
    Ok((config.enabled && config.expires_unix_ms > unix_ms()?).then_some(config))
}
/// Local, expiring configuration outside signed application bundles. Does not
/// start native audio, create network endpoints, or change worker IPC.
pub fn configure(mode: &str) -> Result<()> {
    ensure!(
        ["off", "summary", "detail"].contains(&mode),
        "expected off, summary or detail"
    );
    let path = config_path()?;
    std::fs::create_dir_all(path.parent().unwrap())?;
    let config = Config {
        version: 1,
        enabled: mode != "off",
        detail: mode == "detail",
        duration_seconds: 900,
        max_bytes: 64 * 1024 * 1024,
        expires_unix_ms: unix_ms()? + 900_000,
    };
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    serde_json::to_writer_pretty(&mut file, &config)?;
    file.write_all(b"\n")?;
    println!("{}", serde_json::json!({"config":path,"settings":config}));
    Ok(())
}
pub fn status() -> Result<()> {
    println!(
        "{}",
        serde_json::json!({"config":config_path()?,"active":load_config()?,"directory":std::env::temp_dir(),"cleanup":"remove tailsync-audio-diag-*.jsonl after export; no PCM recorded"})
    );
    Ok(())
}

// Inline storage intentionally trades a bounded ~512 KiB channel for no Box,
// JSON Value, formatting, or string allocation at the media sampling boundary.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Start {
        schema: u8,
        profile: tailsync_audio::profile::PlaybackProfile,
        admission_version: u8,
        origin: &'static str,
        us: u64,
        unix_ms: u64,
        role: tailsync_audio::worker::Role,
        native_rate: f64,
        pcm_rate: f64,
        channels: u8,
        detail: bool,
        tick_interval_us: u64,
        pcm_capacity: usize,
        startup_ms: u64,
        max_drain: u8,
        opus_version: &'static str,
    },
    Rx {
        us: u64,
        seq: u64,
        accepted: bool,
        queue: usize,
        resyncs: u64,
    },
    Tx {
        us: u64,
        seq: u64,
        bytes: usize,
        send_space_before: usize,
        send_space_after: usize,
    },
    Play {
        us: u64,
        seq: Option<u64>,
        skipped: u64,
        discontinuity: bool,
        pcm_frames: usize,
        queue: usize,
        lost: u64,
        late_arrivals: u64,
        scheduler_skipped: u64,
    },
    DeviceRecovery {
        us: u64,
        recovering: bool,
        generation: u64,
        sample_rate: f64,
    },
    DeviceReset {
        us: u64,
        generation: u64,
    },
    RouteCheck {
        us: u64,
        duration_us: u64,
    },
    BusyTick {
        us: u64,
        duration_us: u64,
    },
    StatsEmit {
        us: u64,
        duration_us: u64,
    },
    Tick(Tick),
}
impl Event {
    fn detailed(&self) -> bool {
        matches!(
            self,
            Self::Rx { .. }
                | Self::Tx { .. }
                | Self::Play { .. }
                | Self::BusyTick { .. }
                | Self::RouteCheck { .. }
                | Self::StatsEmit { .. }
        )
    }
}
#[derive(Serialize)]
pub struct Tick {
    us: u64,
    gap_us: u64,
    max_tick_gap_us: u64,
    thread_cpu_us: Option<u64>,
    thread_id: Option<u64>,
    transport: tailsync_audio::media::DatagramCounters,
    pcm_samples: usize,
    pcm_rate: f64,
    channels: u8,
    queue: usize,
    stats: tailsync_audio::jitter::Stats,
    callbacks: u64,
    capture_samples: u64,
    rendered_samples: u64,
    requested_samples: u64,
    native_underruns: Option<u64>,
    native_overflow: u64,
    last_callback_us: Option<u64>,
    max_callback_gap_us: Option<u64>,
    max_callback_samples: Option<u64>,
    last_underrun_us: Option<u64>,
    last_underrun_missing_samples: Option<u64>,
    min_playback_samples: Option<u64>,
    device_buffer_frames: Option<u64>,
    device_padding_frames: Option<u64>,
    device_empty: Option<u64>,
    last_device_empty_us: Option<u64>,
    capture_discontinuities: Option<u64>,
    synthetic_silence_samples: Option<u64>,
}
#[derive(Default)]
struct Counts {
    attempted: AtomicU64,
    dropped: AtomicU64,
    io_error: AtomicBool,
    limited: AtomicBool,
}
#[derive(Serialize)]
struct End {
    event: &'static str,
    us: u64,
    reason: String,
    native_stopped: bool,
    attempted: u64,
    written: u64,
    dropped: u64,
    limited: bool,
}
#[derive(Default)]
struct Completion {
    us: u64,
    reason: String,
    native_stopped: bool,
}
pub struct Recorder {
    sender: Option<SyncSender<Event>>,
    counts: Arc<Counts>,
    completion: Arc<Mutex<Completion>>,
    done: Receiver<()>,
    config: Config,
    start: Instant,
    next_tick_us: u64,
}
impl Recorder {
    pub fn open() -> Result<Option<Self>> {
        let Some(config) = load_config()? else {
            return Ok(None);
        };
        let path = std::env::temp_dir().join(format!(
            "tailsync-audio-diag-{}-{}.jsonl",
            std::process::id(),
            unix_ms()?
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        eprintln!("audio metadata diagnostics: {}", path.display());
        Ok(Some(Self::with_writer(file, config)?))
    }
    fn with_writer(writer: impl Write + Send + 'static, config: Config) -> Result<Self> {
        config.validate()?;
        let (sender, receiver) = sync_channel(QUEUE_RECORDS);
        let (finished, done) = sync_channel(1);
        let counts = Arc::new(Counts::default());
        let completion = Arc::new(Mutex::new(Completion::default()));
        let c = counts.clone();
        let end = completion.clone();
        let max_bytes = config.max_bytes;
        std::thread::Builder::new()
            .name("audio-diagnostics".into())
            .spawn(move || {
                if write_records(writer, receiver, &c, &end, max_bytes).is_err() {
                    c.io_error.store(true, Ordering::Release);
                }
                let _ = finished.send(());
            })?;
        Ok(Self {
            sender: Some(sender),
            counts,
            completion,
            done,
            config,
            start: Instant::now(),
            next_tick_us: 0,
        })
    }
    pub fn detail(&self) -> bool {
        self.config.detail
    }
    pub fn tick_interval_us(&self) -> u64 {
        if self.config.detail {
            5_000
        } else {
            1_000_000
        }
    }
    pub fn record(&self, event: Event) {
        if event.detailed() && !self.config.detail {
            return;
        }
        self.counts.attempted.fetch_add(1, Ordering::Relaxed);
        if self.start.elapsed() >= Duration::from_secs(self.config.duration_seconds) {
            self.counts.limited.store(true, Ordering::Relaxed);
            self.counts.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if self
            .sender
            .as_ref()
            .is_none_or(|s| s.try_send(event).is_err())
        {
            self.counts.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn tick_due(&mut self, us: u64) -> bool {
        if us < self.next_tick_us {
            return false;
        }
        self.next_tick_us = us.saturating_add(self.tick_interval_us());
        true
    }
    #[allow(clippy::too_many_arguments)]
    pub fn observe_tick(
        &self,
        us: u64,
        gap_us: u64,
        max_tick_gap_us: u64,
        pcm_samples: usize,
        pcm_rate: f64,
        receive: bool,
        stats: &tailsync_audio::jitter::Stats,
        metrics: &crate::native::Metrics,
        transport: tailsync_audio::media::DatagramCounters,
    ) {
        let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let callbacks = load(&metrics.callbacks);
        let underruns = load(&metrics.underruns);
        let device_frames = load(&metrics.device_buffer_frames);
        let windows = cfg!(target_os = "windows");
        self.record(Event::Tick(Tick {
            us,
            gap_us,
            max_tick_gap_us,
            thread_cpu_us: thread_cpu_us(),
            thread_id: thread_id(),
            transport,
            pcm_samples,
            pcm_rate,
            channels: 2,
            queue: stats.queue_frames,
            stats: stats.clone(),
            callbacks,
            capture_samples: load(&metrics.capture_samples),
            rendered_samples: load(&metrics.rendered_samples),
            requested_samples: load(&metrics.render_requested_samples),
            native_underruns: receive.then_some(underruns),
            native_overflow: load(&metrics.overflow),
            last_callback_us: (callbacks > 0).then(|| load(&metrics.last_callback_us)),
            max_callback_gap_us: (callbacks > 1).then(|| load(&metrics.max_callback_gap_us)),
            max_callback_samples: (callbacks > 0).then(|| load(&metrics.max_callback_samples)),
            last_underrun_us: (receive && underruns > 0).then(|| load(&metrics.last_underrun_us)),
            last_underrun_missing_samples: (receive && underruns > 0)
                .then(|| load(&metrics.last_underrun_missing_samples)),
            min_playback_samples: (receive && load(&metrics.min_playback_samples) != u64::MAX)
                .then(|| load(&metrics.min_playback_samples)),
            device_buffer_frames: (windows && device_frames > 0).then_some(device_frames),
            device_padding_frames: (windows && receive && device_frames > 0)
                .then(|| load(&metrics.device_padding_frames)),
            device_empty: (windows && receive && device_frames > 0)
                .then(|| load(&metrics.device_empty)),
            last_device_empty_us: (windows && receive && load(&metrics.device_empty) > 0)
                .then(|| load(&metrics.last_device_empty_us)),
            capture_discontinuities: (windows && !receive && device_frames > 0)
                .then(|| load(&metrics.capture_discontinuities)),
            synthetic_silence_samples: (windows && !receive && device_frames > 0)
                .then(|| load(&metrics.synthetic_silence_samples)),
        }));
    }
    /// Called only after native callbacks have stopped. A blocked filesystem
    /// cannot delay this caller beyond FINISH_TIMEOUT; the parent also kills a
    /// worker that misses its existing one-second shutdown deadline.
    pub fn finish(&mut self, us: u64, reason: &str, native_stopped: bool) -> bool {
        if self.sender.is_none() {
            return true;
        }
        *self.completion.lock().unwrap() = Completion {
            us,
            reason: reason.into(),
            native_stopped,
        };
        self.sender.take();
        let drained = self.done.recv_timeout(FINISH_TIMEOUT).is_ok();
        eprintln!(
            "audio diagnostics end: drained={drained} dropped={} io_error={} limited={}",
            self.counts.dropped.load(Ordering::Relaxed),
            self.counts.io_error.load(Ordering::Acquire),
            self.counts.limited.load(Ordering::Relaxed)
        );
        drained
    }
}
impl Drop for Recorder {
    fn drop(&mut self) {
        self.finish(0, "recorder_dropped", false);
    }
}
fn write_records(
    writer: impl Write,
    receiver: Receiver<Event>,
    counts: &Counts,
    completion: &Mutex<Completion>,
    max_bytes: usize,
) -> std::io::Result<()> {
    let mut file = BufWriter::new(writer);
    let mut bytes = 0;
    let mut written = 0;
    let mut flush = Instant::now();
    let mut line = Vec::with_capacity(2048);
    while let Ok(event) = receiver.recv() {
        line.clear();
        serde_json::to_writer(&mut line, &event)?;
        line.push(b'\n');
        if bytes + line.len() > max_bytes - END_RESERVE {
            counts.limited.store(true, Ordering::Relaxed);
            counts.dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        file.write_all(&line)?;
        bytes += line.len();
        written += 1;
        if flush.elapsed() >= Duration::from_secs(1) {
            file.flush()?;
            flush = Instant::now();
        }
    }
    let end = completion.lock().unwrap();
    let end = End {
        event: "diagnostics_end",
        us: end.us,
        reason: end.reason.clone(),
        native_stopped: end.native_stopped,
        attempted: counts.attempted.load(Ordering::Relaxed),
        written,
        dropped: counts.dropped.load(Ordering::Relaxed),
        limited: counts.limited.load(Ordering::Relaxed),
    };
    serde_json::to_writer(&mut file, &end)?;
    file.write_all(b"\n")?;
    file.flush()
}

fn thread_id() -> Option<u64> {
    #[cfg(target_os = "macos")]
    unsafe {
        let mut id = 0;
        (libc::pthread_threadid_np(0, &mut id) == 0).then_some(id)
    }
    #[cfg(target_os = "windows")]
    unsafe {
        Some(u64::from(
            windows::Win32::System::Threading::GetCurrentThreadId(),
        ))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    None
}

/// Cumulative CPU on the current media executor thread, never wall time.
pub fn thread_cpu_us() -> Option<u64> {
    #[cfg(target_os = "macos")]
    unsafe {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) == 0 {
            return Some(time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1000);
        }
    }
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::{
            Foundation::FILETIME,
            System::Threading::{GetCurrentThread, GetThreadTimes},
        };
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetThreadTimes(
            GetCurrentThread(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
        .is_ok()
        {
            let ticks =
                |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
            return Some((ticks(kernel) + ticks(user)) / 10);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    thread_local! {
        static TRACK_ALLOC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    struct Allocator;
    fn allocated() {
        let _ = TRACK_ALLOC.try_with(|track| {
            if track.get() {
                let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
            }
        });
    }
    unsafe impl std::alloc::GlobalAlloc for Allocator {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            allocated();
            std::alloc::GlobalAlloc::alloc(&std::alloc::System, layout)
        }
        unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
            allocated();
            std::alloc::GlobalAlloc::alloc_zeroed(&std::alloc::System, layout)
        }
        unsafe fn realloc(&self, p: *mut u8, layout: std::alloc::Layout, size: usize) -> *mut u8 {
            allocated();
            std::alloc::GlobalAlloc::realloc(&std::alloc::System, p, layout, size)
        }
        unsafe fn dealloc(&self, p: *mut u8, layout: std::alloc::Layout) {
            std::alloc::GlobalAlloc::dealloc(&std::alloc::System, p, layout)
        }
    }
    #[global_allocator]
    static ALLOCATOR: Allocator = Allocator;
    #[test]
    fn media_recording_boundary_has_no_per_event_allocations() {
        let recorder = Recorder::with_writer(std::io::sink(), config()).unwrap();
        let metrics = crate::native::Metrics::default();
        let stats = tailsync_audio::jitter::Stats::default();
        ALLOCATIONS.with(|n| n.set(0));
        TRACK_ALLOC.with(|n| n.set(true));
        for i in 0..1000 {
            recorder.record(Event::Rx {
                us: i,
                seq: i,
                accepted: true,
                queue: 0,
                resyncs: 0,
            });
            recorder.observe_tick(
                i,
                5000,
                5000,
                0,
                48000.,
                true,
                &stats,
                &metrics,
                tailsync_audio::media::DatagramCounters {
                    udp_tx: 0,
                    udp_rx: 0,
                    datagram_tx: 0,
                    datagram_rx: 0,
                    lost_packets: 0,
                    send_buffer_space_bytes: 2400,
                },
            );
        }
        TRACK_ALLOC.with(|n| n.set(false));
        assert_eq!(ALLOCATIONS.with(|n| n.get()), 0);
    }
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "18-second paced offline overhead experiment; run in isolation"]
    fn offline_overhead_report() {
        fn process_cpu_us() -> u64 {
            unsafe {
                let mut usage: libc::rusage = std::mem::zeroed();
                assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &mut usage), 0);
                (usage.ru_utime.tv_sec as u64 + usage.ru_stime.tv_sec as u64) * 1_000_000
                    + usage.ru_utime.tv_usec as u64
                    + usage.ru_stime.tv_usec as u64
            }
        }
        let mut rounds = Vec::new();
        for round in 0..3 {
            for mode in ["off", "summary", "detail"] {
                let path = std::env::temp_dir().join(format!(
                    "tailsync-diag-overhead-{}-{round}-{mode}",
                    std::process::id()
                ));
                let mut cfg = config();
                cfg.max_bytes = 64 * 1024 * 1024;
                cfg.detail = mode == "detail";
                let mut recorder = if mode == "off" {
                    None
                } else {
                    Some(Recorder::with_writer(std::fs::File::create(&path).unwrap(), cfg).unwrap())
                };
                let stats = tailsync_audio::jitter::Stats::default();
                let metrics = crate::native::Metrics::default();
                let start = Instant::now();
                let cpu = process_cpu_us();
                let media_cpu = thread_cpu_us().unwrap();
                let mut gaps = Vec::with_capacity(400);
                let mut previous = start;
                for tick in 0..400 {
                    let due = start + Duration::from_millis(tick * 5);
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    let now = Instant::now();
                    let us = now.duration_since(start).as_micros() as u64;
                    let gap = now.duration_since(previous).as_micros() as u64;
                    previous = now;
                    gaps.push(gap);
                    if let Some(d) = &mut recorder {
                        if tick % 2 == 0 {
                            d.record(Event::Rx {
                                us,
                                seq: tick / 2,
                                accepted: true,
                                queue: 4,
                                resyncs: 0,
                            });
                            d.record(Event::Play {
                                us,
                                seq: Some(tick / 2),
                                skipped: 0,
                                discontinuity: false,
                                pcm_frames: 960,
                                queue: 3,
                                lost: 0,
                                late_arrivals: 0,
                                scheduler_skipped: 0,
                            });
                        }
                        if d.tick_due(us) {
                            d.observe_tick(
                                us,
                                gap,
                                gap,
                                1920,
                                48000.,
                                true,
                                &stats,
                                &metrics,
                                tailsync_audio::media::DatagramCounters {
                                    udp_tx: tick,
                                    udp_rx: tick,
                                    datagram_tx: tick,
                                    datagram_rx: tick,
                                    lost_packets: 0,
                                    send_buffer_space_bytes: 2400,
                                },
                            );
                        }
                    }
                }
                if let Some(d) = &mut recorder {
                    assert!(d.finish(
                        start.elapsed().as_micros() as u64,
                        "offline_benchmark",
                        true
                    ));
                    assert_eq!(d.counts.dropped.load(Ordering::Relaxed), 0);
                }
                let elapsed = start.elapsed().as_micros() as f64;
                let process_cpu_percent = 100. * (process_cpu_us() - cpu) as f64 / elapsed;
                let media_cpu_percent =
                    100. * (thread_cpu_us().unwrap() - media_cpu) as f64 / elapsed;
                gaps.sort_unstable();
                rounds.push(serde_json::json!({"round":round+1,"mode":mode,"seconds":elapsed/1e6,"process_single_core_percent":process_cpu_percent,"media_single_core_percent":media_cpu_percent,"tick_gap_p99_ms":gaps[395] as f64/1000.,"tick_gap_max_ms":gaps[399] as f64/1000.}));
                if path.exists() {
                    std::fs::remove_file(path).unwrap();
                }
            }
        }
        let report = serde_json::json!({"scope":"paced offline recorder only; real temp-file writes, no codec load, device, network or audibility acceptance","profile":if cfg!(debug_assertions) { "debug" } else { "release" },"record_bytes":std::mem::size_of::<Event>(),"queue_records":QUEUE_RECORDS,"rounds":rounds});
        if let Some(path) = std::env::var_os("TAILSYNC_AUDIO_OVERHEAD_OUTPUT") {
            std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        }
        println!("OVERHEAD_REPORT {report}");
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    #[ignore = "isolated fake Mac adapter or controlled silent Windows output"]
    fn native_stop_precedes_blocked_diagnostic_drain() {
        struct Blocked(Receiver<()>);
        impl Write for Blocked {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        #[cfg(target_os = "macos")]
        let marker = std::env::var_os("TAILSYNC_AUDIO_NATIVE_FIXTURE").unwrap();
        let (release, block) = sync_channel(1);
        let (native, stream) = crate::native::Native::open(false).unwrap();
        let metrics = native.metrics.clone();
        let mut recorder = Recorder::with_writer(Blocked(block), config()).unwrap();
        for _ in 0..2000 {
            recorder.record(event());
        }
        std::thread::sleep(Duration::from_millis(30));
        assert!(metrics.callbacks.load(Ordering::Relaxed) > 0);
        drop(stream);
        let stop = Instant::now();
        drop(native);
        let native_ms = stop.elapsed().as_secs_f64() * 1000.;
        #[cfg(target_os = "macos")]
        assert!(std::path::Path::new(&marker).exists());
        let callbacks = metrics.callbacks.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(metrics.callbacks.load(Ordering::Relaxed), callbacks);
        let drain = Instant::now();
        assert!(!recorder.finish(2000, "fixture_stop", true));
        assert!(stop.elapsed() < Duration::from_secs(1));
        println!(
            "STOP_PROOF {}",
            serde_json::json!({"native_closed":true,"callbacks_stopped":true,"native_stop_ms":native_ms,"drain_ms":drain.elapsed().as_secs_f64()*1000.,"parent_watchdog_ms":1000})
        );
        drop(release);
    }
    fn config() -> Config {
        Config {
            version: 1,
            enabled: true,
            detail: true,
            duration_seconds: 900,
            max_bytes: 65536,
            expires_unix_ms: u64::MAX,
        }
    }
    #[derive(Clone, Default)]
    struct Memory(Arc<Mutex<Vec<u8>>>);
    impl Write for Memory {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    fn event() -> Event {
        Event::BusyTick {
            us: 1000,
            duration_us: 3000,
        }
    }
    #[test]
    fn capped_file_and_drops_are_visible_in_terminal_record() {
        let memory = Memory::default();
        let mut cfg = config();
        cfg.max_bytes = 4096;
        let mut recorder = Recorder::with_writer(memory.clone(), cfg).unwrap();
        for _ in 0..2000 {
            recorder.record(event());
        }
        assert!(recorder.finish(5000, "stop", true));
        let bytes = memory.0.lock().unwrap();
        assert!(bytes.len() <= 4096);
        let rows: Vec<serde_json::Value> = bytes
            .split(|c| *c == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).unwrap())
            .collect();
        let end = rows.last().unwrap();
        assert_eq!(end["event"], "diagnostics_end");
        assert_eq!(end["native_stopped"], true);
        assert!(end["dropped"].as_u64().unwrap() > 0);
        assert_eq!(
            end["attempted"].as_u64().unwrap(),
            end["written"].as_u64().unwrap() + end["dropped"].as_u64().unwrap()
        );
    }
    #[test]
    fn blocked_disk_never_blocks_producer_or_shutdown() {
        struct Blocked(Receiver<()>);
        impl Write for Blocked {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                let _ = self.0.recv();
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (release, blocked) = sync_channel(1);
        let mut recorder = Recorder::with_writer(Blocked(blocked), config()).unwrap();
        let start = Instant::now();
        for _ in 0..20_000 {
            recorder.record(event());
        }
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(!recorder.finish(2000, "stop", true));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(recorder.counts.dropped.load(Ordering::Relaxed) > 0);
        drop(release);
    }
    #[test]
    fn disk_error_is_reported_without_blocking_shutdown() {
        struct Failed;
        impl Write for Failed {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
        }
        let mut recorder = Recorder::with_writer(Failed, config()).unwrap();
        recorder.record(event());
        assert!(recorder.finish(2000, "stop", true));
        assert!(recorder.counts.io_error.load(Ordering::Acquire));
    }
    #[test]
    fn summary_samples_once_per_second_and_config_is_strict() {
        let mut cfg = config();
        cfg.detail = false;
        let mut recorder = Recorder::with_writer(std::io::sink(), cfg.clone()).unwrap();
        assert!(recorder.tick_due(0));
        assert!(!recorder.tick_due(5000));
        assert!(recorder.tick_due(1_000_000));
        recorder.record(event());
        assert_eq!(recorder.counts.attempted.load(Ordering::Relaxed), 0);
        cfg.duration_seconds = 901;
        assert!(cfg.validate().is_err());
        cfg.duration_seconds = 900;
        cfg.version = 2;
        assert!(cfg.validate().is_err());
        assert!(serde_json::from_str::<Config>(r#"{"version":1,"enabled":true,"detail":true,"duration_seconds":10,"max_bytes":4096,"expires_unix_ms":1,"unknown":true}"#).is_err());
    }
    #[test]
    fn supported_cpu_clock_has_a_valid_monotonic_value() {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let first = thread_cpu_us().unwrap();
            for i in 0..10000 {
                std::hint::black_box(i * i);
            }
            assert!(thread_cpu_us().unwrap() >= first);
        }
    }
    #[test]
    fn production_fault_fixture_distinguishes_deadline_late_skip_and_native_underrun() {
        use tailsync_audio::{
            codec::{OpusEncoder, PlayoutDecoder},
            jitter::JitterBuffer,
            wire::Packet,
            worker::Role,
            SAMPLES,
        };
        let memory = Memory::default();
        let mut recorder = Recorder::with_writer(memory.clone(), config()).unwrap();
        recorder.record(Event::Start {
            schema: 2,
            profile: Default::default(),
            admission_version: 1,
            origin: "offline_fault_fixture",
            us: 0,
            unix_ms: 0,
            role: Role::Receive,
            native_rate: 48000.,
            pcm_rate: 48000.,
            channels: 2,
            detail: true,
            tick_interval_us: 5000,
            pcm_capacity: tailsync_audio::PCM_CAPACITY,
            startup_ms: 30,
            max_drain: 3,
            opus_version: tailsync_audio::codec::opus_version(),
        });
        let metrics = Arc::new(crate::native::Metrics::default());
        let mut jitter = JitterBuffer::new();
        let transport = || tailsync_audio::media::DatagramCounters {
            udp_tx: 0,
            udp_rx: 0,
            datagram_tx: 0,
            datagram_rx: 0,
            lost_packets: 0,
            send_buffer_space_bytes: 2400,
        };
        recorder.observe_tick(
            0,
            0,
            0,
            0,
            48000.,
            true,
            &jitter.stats,
            &metrics,
            transport(),
        );
        let mut encoder = OpusEncoder::new().unwrap();
        let payload = encoder.encode(&[0.1; SAMPLES]).unwrap();
        let packet = |sequence| Packet {
            session: [1; 16],
            sequence,
            timestamp: sequence * 480,
            payload: payload.clone(),
        };
        let start = Instant::now();
        assert!(jitter.insert(packet(0), start));
        assert!(jitter.insert(packet(2), start));
        let mut decoder = PlayoutDecoder::new().unwrap();
        for us in (1_000..=200_000).step_by(1000) {
            if [31_000, 41_000, 130_000].contains(&us) {
                let playout = jitter.pop(start + Duration::from_micros(us)).unwrap();
                recorder.record(Event::Play {
                    us,
                    seq: playout.packet.as_ref().map(|p| p.sequence),
                    skipped: playout.skipped_frames,
                    discontinuity: playout.discontinuity,
                    pcm_frames: 0,
                    queue: jitter.stats.queue_frames,
                    lost: jitter.stats.lost,
                    late_arrivals: jitter.stats.late_arrivals,
                    scheduler_skipped: jitter.stats.scheduler_skipped,
                });
                decoder.render(playout, 0, &mut jitter.stats).unwrap();
            }
            if us == 42_000 {
                assert!(!jitter.insert(packet(1), start + Duration::from_micros(us)));
                recorder.record(Event::Rx {
                    us,
                    seq: 1,
                    accepted: false,
                    queue: jitter.stats.queue_frames,
                    resyncs: jitter.stats.resyncs,
                });
            }
            if us == 195_000 {
                crate::native::offline_underrun_fixture(metrics.clone());
            }
            if us % 5000 == 0 && !(45_000..130_000).contains(&us) {
                let gap = if us == 130_000 { 90_000 } else { 5000 };
                recorder.observe_tick(
                    us,
                    gap,
                    gap,
                    0,
                    48000.,
                    true,
                    &jitter.stats,
                    &metrics,
                    transport(),
                );
            }
        }
        assert_eq!(jitter.stats.lost, 2);
        assert_eq!(jitter.stats.late_arrivals, 1);
        assert!(jitter.stats.scheduler_skipped > 0);
        assert_eq!(jitter.stats.plc_frames, 2);
        assert_eq!(metrics.underruns.load(Ordering::Relaxed), 1);
        assert!(recorder.finish(200_000, "offline_fixture_finished", true));
        if let Some(path) = std::env::var_os("TAILSYNC_AUDIO_FIXTURE_OUTPUT") {
            std::fs::write(path, &*memory.0.lock().unwrap()).unwrap();
        }
    }
}
