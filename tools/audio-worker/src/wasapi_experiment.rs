//! Opt-in output-only experiment. Never enable in a product package. The only
//! runtime variable is shared-mode event notification versus the existing sleep.
use anyhow::{ensure, Result};
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    System::Threading::{
        CreateEventW, GetCurrentProcess, GetProcessTimes, SetEvent, WaitForMultipleObjects,
    },
};

#[derive(Default)]
pub struct IoMetrics {
    pub iterations: AtomicU64,
    pub signals: AtomicU64,
    pub timeouts: AtomicU64,
    cpu_us: AtomicU64,
    wall_us: AtomicU64,
    cpu_valid: AtomicBool,
}
pub struct IoCpu<'a> {
    metrics: &'a IoMetrics,
    start: Option<u64>,
    clock: Instant,
}
impl<'a> IoCpu<'a> {
    pub fn start(metrics: &'a IoMetrics) -> Self {
        Self {
            metrics,
            start: crate::diagnostics::thread_cpu_us(),
            clock: Instant::now(),
        }
    }
}
impl Drop for IoCpu<'_> {
    fn drop(&mut self) {
        self.metrics
            .wall_us
            .store(self.clock.elapsed().as_micros() as u64, Ordering::Relaxed);
        if let (Some(start), Some(end)) = (self.start, crate::diagnostics::thread_cpu_us()) {
            self.metrics
                .cpu_us
                .store(end.saturating_sub(start), Ordering::Relaxed);
            self.metrics.cpu_valid.store(true, Ordering::Release);
        }
    }
}
// Kernel event handles may be signalled from another thread. Store the opaque
// value, keep one owner, and share only via Arc; CloseHandle runs after joining.
struct Event(usize);
impl Event {
    fn new() -> Result<Self> {
        Ok(Self(
            unsafe { CreateEventW(None, false, false, None)? }.0 as usize,
        ))
    }
    fn handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut std::ffi::c_void)
    }
}
impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle());
        }
    }
}
pub struct WakeEvents {
    stop: Event,
    audio: Event,
}
#[derive(Debug, PartialEq)]
pub enum Wake {
    Stop,
    Audio,
    Timeout,
}
impl WakeEvents {
    pub fn selected(capture: bool) -> Result<Option<Self>> {
        match std::env::var("TAILSYNC_AUDIO_EXPERIMENT_WASAPI_WAKE").as_deref() {
            Err(std::env::VarError::NotPresent) | Ok("poll") => Ok(None),
            Ok("event") => {
                ensure!(!capture, "WASAPI event experiment is output-only");
                Ok(Some(Self::new()?))
            }
            _ => anyhow::bail!("unknown experimental WASAPI wake mode"),
        }
    }
    fn new() -> Result<Self> {
        Ok(Self {
            stop: Event::new()?,
            audio: Event::new()?,
        })
    }
    pub fn audio(&self) -> HANDLE {
        self.audio.handle()
    }
    pub fn stop(&self) {
        unsafe {
            let _ = SetEvent(self.stop.handle());
        }
    }
    pub fn wait(&self) -> Result<Wake> {
        let result = unsafe {
            WaitForMultipleObjects(&[self.stop.handle(), self.audio.handle()], false, 50)
        };
        if result == WAIT_OBJECT_0 {
            Ok(Wake::Stop)
        } else if result.0 == WAIT_OBJECT_0.0 + 1 {
            Ok(Wake::Audio)
        } else if result == WAIT_TIMEOUT {
            Ok(Wake::Timeout)
        } else {
            anyhow::bail!("experimental WASAPI event wait failed ({})", result.0)
        }
    }
}
fn process_cpu_us() -> Option<u64> {
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
        .ok()?;
    }
    let ticks = |t: FILETIME| ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    Some((ticks(kernel) + ticks(user)) / 10)
}
pub async fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() == 5,
        "usage: --probe-wasapi-io poll|event seconds profile"
    );
    ensure!(
        matches!(args[2].as_str(), "poll" | "event"),
        "unknown wake mode"
    );
    let seconds: u64 = args[3].parse()?;
    ensure!(
        (5..=60).contains(&seconds),
        "experiment duration must be 5..60 seconds"
    );
    let mode = serde_json::from_value(serde_json::Value::String(args[4].clone()))?;
    let profile = tailsync_audio::profile::PlaybackProfile::for_mode(mode);
    std::env::set_var("TAILSYNC_AUDIO_EXPERIMENT_WASAPI_WAKE", &args[2]);
    let (native, stream) = crate::native::Native::open_with_profile(false, None, profile)?;
    let crate::native::Stream::Playback(mut producer) = stream else {
        unreachable!()
    };
    let metrics = native.metrics.clone();
    let process_cpu = process_cpu_us();
    let clock = Instant::now();
    let mut sample = Instant::now();
    let mut timeline = Vec::new();
    let mut timer = tokio::time::interval(Duration::from_millis(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    while clock.elapsed() < Duration::from_secs(seconds) {
        timer.tick().await;
        native.poll()?;
        let requested = metrics.max_callback_samples.load(Ordering::Relaxed) as usize;
        let target = profile
            .priming_samples(requested)
            .ok_or_else(|| anyhow::anyhow!("callback exceeds profile"))?
            .max(tailsync_audio::SAMPLES * 5);
        while tailsync_audio::PCM_CAPACITY - producer.slots() < target {
            producer
                .push(0.)
                .map_err(|_| anyhow::anyhow!("silent experiment queue full"))?;
        }
        if sample.elapsed() >= Duration::from_secs(1) {
            timeline.push(serde_json::json!({"elapsed_ms":clock.elapsed().as_millis(),"io_iterations":metrics.io_experiment.iterations.load(Ordering::Relaxed),"callbacks":metrics.callbacks.load(Ordering::Relaxed),"rendered_samples":metrics.rendered_samples.load(Ordering::Relaxed),"underruns":metrics.underruns.load(Ordering::Relaxed),"device_empty":metrics.device_empty.load(Ordering::Relaxed)}));
            sample = Instant::now();
        }
    }
    let wall_us = clock.elapsed().as_micros() as u64;
    let process_cpu_us = process_cpu
        .zip(process_cpu_us())
        .map(|(a, b)| b.saturating_sub(a));
    let stop = Instant::now();
    drop(native);
    let stop_us = stop.elapsed().as_micros() as u64;
    let after = metrics.callbacks.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(60)).await;
    ensure!(
        metrics.callbacks.load(Ordering::Relaxed) == after,
        "callbacks continued after native close"
    );
    ensure!(
        metrics.rendered_samples.load(Ordering::Relaxed) > 9600,
        "no PCM consumed"
    );
    let io = &metrics.io_experiment;
    let load = |v: &AtomicU64| v.load(Ordering::Relaxed);
    let native_cpu_us = io
        .cpu_valid
        .load(Ordering::Acquire)
        .then(|| load(&io.cpu_us));
    println!(
        "{}",
        serde_json::json!({"schema":1,"scope":"silent real Windows output, no capture/codec/network; experimental build only","wake":args[2],"profile":profile,"requested_seconds":seconds,"wall_us":wall_us,"native_thread_wall_us":load(&io.wall_us),"native_thread_cpu_us":native_cpu_us,"process_cpu_us":process_cpu_us,"io_iterations":load(&io.iterations),"event_signals":load(&io.signals),"event_timeouts":load(&io.timeouts),"callbacks":after,"callbacks_stopped":true,"stop_us":stop_us,"rendered_samples":load(&metrics.rendered_samples),"underruns":load(&metrics.underruns),"device_empty":load(&metrics.device_empty),"max_callback_samples":load(&metrics.max_callback_samples),"max_callback_gap_us":load(&metrics.max_callback_gap_us),"unsupported_callback_samples":load(&metrics.unsupported_callback_samples),"device_buffer_frames":load(&metrics.device_buffer_frames),"device_mix_rate":load(&metrics.device_mix_rate),"device_default_period_100ns":load(&metrics.device_default_period_100ns),"device_minimum_period_100ns":load(&metrics.device_minimum_period_100ns),"timeline":timeline})
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auto_reset_audio_event_and_explicit_stop_are_distinct() {
        let events = WakeEvents::new().unwrap();
        unsafe {
            SetEvent(events.audio()).unwrap();
        }
        assert_eq!(events.wait().unwrap(), Wake::Audio);
        assert_eq!(events.wait().unwrap(), Wake::Timeout);
        events.stop();
        assert_eq!(events.wait().unwrap(), Wake::Stop);
    }
    #[test]
    fn stop_interrupts_wait_without_an_audio_signal() {
        let events = std::sync::Arc::new(WakeEvents::new().unwrap());
        let waiter = events.clone();
        let thread = std::thread::spawn(move || waiter.wait().unwrap());
        std::thread::sleep(Duration::from_millis(5));
        let start = Instant::now();
        events.stop();
        assert_eq!(thread.join().unwrap(), Wake::Stop);
        assert!(start.elapsed() < Duration::from_millis(250));
    }
}
