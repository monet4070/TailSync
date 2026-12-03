use anyhow::{ensure, Result};
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, OnceLock,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use tailsync_audio::pcm::{self, SampleFormat};
use windows::Win32::{Media::Audio::*, System::Com::*};
type Callback = unsafe extern "C" fn(*mut c_void, *mut f32, u32) -> u32;
struct Status {
    failure: OnceLock<String>,
    rate: AtomicU32,
    clock: Instant,
    reopen_deadline_ms: AtomicU64,
}

#[derive(Debug)]
enum EndpointFault {
    Changed,
    Inactive,
}
impl std::fmt::Display for EndpointFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Changed => "default_changed",
            Self::Inactive => "endpoint_inactive",
        })
    }
}
impl std::error::Error for EndpointFault {}

fn failure(error: &anyhow::Error, stage: &str) -> (String, bool) {
    if let Some(fault) = error.downcast_ref::<EndpointFault>() {
        return (format!("wasapi {stage} {fault}"), true);
    }
    if let Some(error) = error.downcast_ref::<windows::core::Error>() {
        let code = error.code();
        let transient = matches!(
            code,
            AUDCLNT_E_DEVICE_INVALIDATED
                | AUDCLNT_E_RESOURCES_INVALIDATED
                | AUDCLNT_E_SERVICE_NOT_RUNNING
        ) || code == windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult();
        return (format!("wasapi {stage} 0x{:08x}", code.0 as u32), transient);
    }
    (format!("WASAPI {stage} device error: {error}"), false)
}

pub struct Native {
    #[cfg(feature = "wasapi-event-experiment")]
    events: Option<Arc<crate::wasapi_experiment::WakeEvents>>,
    stop: Arc<AtomicBool>,
    status: Arc<Status>,
    thread: Option<JoinHandle<()>>,
}
impl Native {
    pub fn open(
        capture: bool,
        callback: Callback,
        context: *mut c_void,
        metrics: Arc<super::Metrics>,
        output_uid: Option<String>,
    ) -> Result<Self> {
        ensure!(
            !capture || output_uid.is_none(),
            "capture follows the system output"
        );
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(feature = "wasapi-event-experiment")]
        let events = crate::wasapi_experiment::WakeEvents::selected(capture)?.map(Arc::new);
        #[cfg(feature = "wasapi-event-experiment")]
        let thread_events = events.clone();
        let status = Arc::new(Status {
            failure: OnceLock::new(),
            rate: AtomicU32::new(0),
            clock: Instant::now(),
            reopen_deadline_ms: AtomicU64::new(0),
        });
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let stop_thread = stop.clone();
        let status_thread = status.clone();
        let context = context as usize;
        let thread = std::thread::spawn(move || {
            #[cfg(feature = "wasapi-event-experiment")]
            let _cpu = crate::wasapi_experiment::IoCpu::start(&metrics.io_experiment);
            let mut ready = Some(tx);
            let mut budget = crate::windows_recovery::ReopenBudget::default();
            while !stop_thread.load(Ordering::Acquire) {
                let mut running_since = None;
                let result = unsafe {
                    run(
                        capture,
                        callback,
                        context as *mut c_void,
                        &stop_thread,
                        &metrics,
                        StreamConfig {
                            output_uid: output_uid.as_deref(),
                            #[cfg(feature = "wasapi-event-experiment")]
                            events: thread_events.as_deref(),
                        },
                        |rate| {
                            running_since = Some(Instant::now());
                            status_thread.rate.store(rate, Ordering::Release);
                            if let Some(tx) = ready.take() {
                                let _ = tx.send(Ok(()));
                            } else {
                                metrics.max_callback_samples.store(0, Ordering::Relaxed);
                                metrics.device_generation.fetch_add(1, Ordering::Release);
                                status_thread.reopen_deadline_ms.store(0, Ordering::Release);
                                metrics.device_recovering.store(false, Ordering::Release);
                            }
                        },
                    )
                };
                let Err(error) = result else { break };
                if stop_thread.load(Ordering::Acquire) {
                    break;
                }
                let stage = match (running_since, capture) {
                    (None, _) => "open",
                    (_, true) => "capture",
                    (_, false) => "render",
                };
                let (reason, transient) = failure(&error, stage);
                let Some(delay) = budget.next(
                    output_uid.is_none(),
                    ready.is_none(),
                    transient,
                    running_since.map(|at| at.elapsed()),
                ) else {
                    if let Some(tx) = ready.take() {
                        let _ = tx.send(Err(reason));
                    } else {
                        let _ = status_thread.failure.set(reason);
                    }
                    break;
                };
                if !metrics.device_recovering.swap(true, Ordering::AcqRel) {
                    status_thread.reopen_deadline_ms.store(
                        status_thread.clock.elapsed().as_millis() as u64 + 4000,
                        Ordering::Release,
                    );
                }
                std::thread::park_timeout(delay);
            }
        });
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                #[cfg(feature = "wasapi-event-experiment")]
                events,
                stop,
                status,
                thread: Some(thread),
            }),
            result => {
                stop.store(true, Ordering::Release);
                #[cfg(feature = "wasapi-event-experiment")]
                if let Some(events) = &events {
                    events.stop();
                }
                let _ = thread.join();
                match result {
                    Ok(Err(reason)) => anyhow::bail!(reason),
                    _ => anyhow::bail!("WASAPI device initialization did not complete"),
                }
            }
        }
    }
    pub fn rate(&self) -> f64 {
        self.status.rate.load(Ordering::Acquire) as f64
    }
    pub fn poll(&self) -> Result<()> {
        if let Some(reason) = self.status.failure.get() {
            anyhow::bail!("{reason}");
        }
        let deadline = self.status.reopen_deadline_ms.load(Ordering::Acquire);
        ensure!(
            deadline == 0 || self.status.clock.elapsed().as_millis() < deadline as u128,
            "wasapi open recovery_timeout"
        );
        Ok(())
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        #[cfg(feature = "wasapi-event-experiment")]
        if let Some(events) = &self.events {
            events.stop();
        }
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}
struct Com;
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
struct AudioScheduling {
    timer: bool,
    mmcss: Option<windows::Win32::Foundation::HANDLE>,
}
impl AudioScheduling {
    unsafe fn enter() -> Self {
        let timer = windows::Win32::Media::timeBeginPeriod(1) == 0;
        let mut index = 0;
        let mmcss = windows::Win32::System::Threading::AvSetMmThreadCharacteristicsW(
            windows::core::w!("Audio"),
            &mut index,
        )
        .ok();
        Self { timer, mmcss }
    }
}
impl Drop for AudioScheduling {
    fn drop(&mut self) {
        unsafe {
            if let Some(handle) = self.mmcss {
                let _ = windows::Win32::System::Threading::AvRevertMmThreadCharacteristics(handle);
            }
            if self.timer {
                let _ = windows::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}
unsafe fn device_id(device: &IMMDevice) -> Result<Vec<u16>> {
    let id = device.GetId()?;
    let string = id.as_wide().to_vec();
    CoTaskMemFree(Some(id.0.cast()));
    Ok(string)
}
struct StreamConfig<'a> {
    output_uid: Option<&'a str>,
    #[cfg(feature = "wasapi-event-experiment")]
    events: Option<&'a crate::wasapi_experiment::WakeEvents>,
}
unsafe fn run(
    capture: bool,
    callback: Callback,
    context: *mut c_void,
    stop: &AtomicBool,
    metrics: &super::Metrics,
    config: StreamConfig<'_>,
    ready: impl FnOnce(u32),
) -> Result<()> {
    let StreamConfig {
        output_uid,
        #[cfg(feature = "wasapi-event-experiment")]
        events,
    } = config;
    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    let _com = Com;
    let _scheduling = AudioScheduling::enter();
    let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
    let device = match output_uid {
        Some(uid) => enumerator.GetDevice(&windows::core::HSTRING::from(uid))?,
        None => enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?,
    };
    if device.GetState()? != DEVICE_STATE_ACTIVE {
        return Err(EndpointFault::Inactive.into());
    }
    let original = device_id(&device)?;
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    // Loopback uses the endpoint's actual shared-engine mix format, avoiding unsupported conversion flags.
    let mix = client.GetMixFormat()?;
    let format = *mix;
    metrics
        .device_mix_rate
        .store(format.nSamplesPerSec as u64, Ordering::Relaxed);
    let mut tag = format.wFormatTag;
    if tag == 0xfffe && format.cbSize >= 22 {
        let extended = *mix.cast::<WAVEFORMATEXTENSIBLE>();
        let subformat = extended.SubFormat;
        if subformat == windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            tag = 3;
        } else if subformat == windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM {
            tag = 1;
        }
    }
    let requested = WAVEFORMATEX {
        wFormatTag: 3,
        nChannels: 2,
        nSamplesPerSec: 48000,
        nAvgBytesPerSec: 384000,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let flags = if capture {
        AUDCLNT_STREAMFLAGS_LOOPBACK
    } else {
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
    };
    #[cfg(feature = "wasapi-event-experiment")]
    let flags = flags
        | if events.is_some() {
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        } else {
            0
        };
    let initialized = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        flags,
        200_000,
        0,
        if capture { mix } else { &requested },
        None,
    );
    CoTaskMemFree(Some(mix.cast()));
    initialized?;
    #[cfg(feature = "wasapi-event-experiment")]
    if let Some(events) = events {
        client.SetEventHandle(events.audio())?;
    }
    let rate = if capture {
        format.nSamplesPerSec
    } else {
        48000
    };
    let channels = if capture {
        format.nChannels as usize
    } else {
        2
    };
    let sample_format = if capture {
        match (tag, format.wBitsPerSample) {
            (3, 32) => SampleFormat::Float32,
            (1, 16) => SampleFormat::Pcm16,
            (1, 24) => SampleFormat::Pcm24,
            (1, 32) => SampleFormat::Pcm32,
            _ => anyhow::bail!("unsupported WASAPI mix format"),
        }
    } else {
        SampleFormat::Float32
    };
    ensure!(
        matches!(channels, 1 | 2),
        "MVP capture requires mono or stereo default output"
    );
    ensure!(
        (8000..=192000).contains(&rate),
        "unsupported WASAPI mix rate"
    );
    ensure!(
        !capture || format.nBlockAlign as usize == channels * sample_format.bytes(),
        "unsupported WASAPI PCM alignment"
    );
    let mut default_period = 0;
    let mut minimum_period = 0;
    if client
        .GetDevicePeriod(Some(&mut default_period), Some(&mut minimum_period))
        .is_ok()
    {
        metrics
            .device_default_period_100ns
            .store(default_period.max(0) as u64, Ordering::Relaxed);
        metrics
            .device_minimum_period_100ns
            .store(minimum_period.max(0) as u64, Ordering::Relaxed);
    }
    let buffer_frames = client.GetBufferSize()?;
    metrics
        .device_buffer_frames
        .store(buffer_frames as u64, Ordering::Relaxed);
    ensure!(buffer_frames <= 16384, "WASAPI buffer too large");
    let input: Option<IAudioCaptureClient> = if capture {
        Some(client.GetService()?)
    } else {
        None
    };
    let output: Option<IAudioRenderClient> = if capture {
        None
    } else {
        Some(client.GetService()?)
    };
    let mut scratch = vec![0f32; 32768];
    client.Start()?;
    ready(rate);
    let mut checked = Instant::now();
    let mut loopback = crate::windows_recovery::LoopbackClock::new(Instant::now());
    let mut output_written = false;
    #[cfg(feature = "wasapi-event-experiment")]
    let mut consecutive_timeouts = 0;
    let result = (|| -> Result<()> {
        while !stop.load(Ordering::Acquire) {
            #[cfg(feature = "wasapi-event-experiment")]
            metrics
                .io_experiment
                .iterations
                .fetch_add(1, Ordering::Relaxed);
            if checked.elapsed() > Duration::from_millis(50) {
                if output_uid.is_none() {
                    let current = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                    if device_id(&current)? != original {
                        return Err(EndpointFault::Changed.into());
                    }
                } else if device.GetState()? != DEVICE_STATE_ACTIVE {
                    return Err(EndpointFault::Inactive.into());
                }
                checked = Instant::now();
            }
            if let Some(input) = &input {
                while input.GetNextPacketSize()? > 0 {
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0;
                    let mut flags = 0;
                    let mut position = 0;
                    input.GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        Some(&mut position),
                        None,
                    )?;
                    if frames as usize * 2 > scratch.len() {
                        input.ReleaseBuffer(frames)?;
                        anyhow::bail!("WASAPI capture buffer too large");
                    }
                    let count = frames as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 {
                        metrics
                            .capture_discontinuities
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        scratch[..count].fill(0.);
                    } else {
                        let bytes = std::slice::from_raw_parts(
                            data,
                            frames as usize * channels * sample_format.bytes(),
                        );
                        if let Err(error) =
                            pcm::stereo(bytes, channels, sample_format, &mut scratch[..count])
                        {
                            input.ReleaseBuffer(frames)?;
                            return Err(error);
                        }
                    }
                    input.ReleaseBuffer(frames)?;
                    let plan = loopback.packet(
                        Instant::now(),
                        position,
                        frames as usize,
                        rate as usize / 10,
                    )?;
                    if plan.silence > 0 {
                        metrics
                            .synthetic_silence_samples
                            .fetch_add((plan.silence * 2) as u64, Ordering::Relaxed);
                        let mut remaining = plan.silence * 2;
                        let mut zeros = [0f32; 960];
                        while remaining > 0 {
                            let count = remaining.min(zeros.len());
                            callback(context, zeros.as_mut_ptr(), count as u32);
                            remaining -= count;
                        }
                    }
                    if plan.skip < frames as usize {
                        callback(
                            context,
                            scratch.as_mut_ptr().add(plan.skip * 2),
                            (count - plan.skip * 2) as u32,
                        );
                    }
                }
                // Loopback stops delivering buffers when all applications are silent. Preserve a live audio clock.
                let block = rate as usize / 100;
                for _ in 0..loopback.idle_blocks(Instant::now(), block) {
                    let count = block * 2;
                    metrics
                        .synthetic_silence_samples
                        .fetch_add(count as u64, Ordering::Relaxed);
                    scratch[..count].fill(0.);
                    callback(context, scratch.as_mut_ptr(), count as u32);
                }
            }
            if let Some(output) = &output {
                let padding = client.GetCurrentPadding()?;
                metrics
                    .device_padding_frames
                    .store(padding as u64, Ordering::Relaxed);
                if output_written && padding == 0 {
                    metrics.device_empty.fetch_add(1, Ordering::Relaxed);
                    metrics.last_device_empty_us.store(
                        metrics.clock.elapsed().as_micros() as u64,
                        Ordering::Relaxed,
                    );
                }
                let frames = buffer_frames - padding;
                if frames > 0 {
                    let count = frames as usize * 2;
                    callback(context, scratch.as_mut_ptr(), count as u32);
                    let data = output.GetBuffer(frames)?;
                    std::ptr::copy_nonoverlapping(scratch.as_ptr(), data.cast::<f32>(), count);
                    output.ReleaseBuffer(frames, 0)?;
                    output_written = true;
                }
            }
            #[cfg(feature = "wasapi-event-experiment")]
            if let Some(events) = events {
                use crate::wasapi_experiment::Wake;
                match events.wait()? {
                    Wake::Stop => break,
                    Wake::Audio => {
                        consecutive_timeouts = 0;
                        metrics
                            .io_experiment
                            .signals
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    Wake::Timeout => {
                        metrics
                            .io_experiment
                            .timeouts
                            .fetch_add(1, Ordering::Relaxed);
                        consecutive_timeouts += 1;
                        ensure!(
                            consecutive_timeouts < 3,
                            "experimental WASAPI audio event stalled"
                        );
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
            #[cfg(not(feature = "wasapi-event-experiment"))]
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    })();
    let _ = client.Stop();
    result
}

#[cfg(test)]
mod output_selection_tests {
    use super::*;

    #[test]
    fn retries_only_endpoint_errors_without_exporting_system_messages() {
        for (code, transient) in [
            (AUDCLNT_E_DEVICE_INVALIDATED, true),
            (AUDCLNT_E_RESOURCES_INVALIDATED, true),
            (AUDCLNT_E_SERVICE_NOT_RUNNING, true),
            (
                windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult(),
                true,
            ),
            (windows::Win32::Foundation::E_ACCESSDENIED, false),
            (AUDCLNT_E_UNSUPPORTED_FORMAT, false),
        ] {
            let error = windows::core::Error::from_hresult(code).into();
            assert_eq!(
                failure(&error, "render"),
                (format!("wasapi render 0x{:08x}", code.0 as u32), transient)
            );
        }
        assert_eq!(
            failure(&EndpointFault::Changed.into(), "render"),
            ("wasapi render default_changed".into(), true)
        );
    }

    // Opt-in real WASAPI check. The UID is read from independently enumerated WPF
    // endpoints; only zero samples are rendered, without changing system output.
    #[test]
    #[ignore = "requires an interactive Windows audio endpoint and TAILSYNC_TEST_OUTPUT_UID"]
    fn explicit_output_opens_real_endpoint_and_rejects_missing_device() {
        unsafe extern "C" fn silence(_: *mut c_void, samples: *mut f32, count: u32) -> u32 {
            std::slice::from_raw_parts_mut(samples, count as usize).fill(0.);
            count
        }
        let uid = std::env::var("TAILSYNC_TEST_OUTPUT_UID").expect("endpoint UID required");
        let metrics = Arc::new(super::super::Metrics::default());
        let output = Native::open(
            false,
            silence,
            std::ptr::null_mut(),
            metrics.clone(),
            Some(uid),
        )
        .expect("explicit render endpoint must open");
        assert_eq!(output.rate(), 48000.);
        std::thread::sleep(Duration::from_millis(200));
        output.poll().unwrap();
        assert!(metrics.device_buffer_frames.load(Ordering::Relaxed) > 0);
        drop(output);
        assert!(Native::open(
            false,
            silence,
            std::ptr::null_mut(),
            metrics,
            Some("tailsync-missing-output".into())
        )
        .is_err());
    }
}
