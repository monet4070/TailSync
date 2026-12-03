use anyhow::{ensure, Context, Result};
use std::ffi::c_void;
type Callback = unsafe extern "C" fn(*mut c_void, *mut f32, u32) -> u32;
struct DeviceStream {
    pointer: *mut c_void,
    rate: unsafe extern "C" fn(*mut c_void) -> f64,
    close: unsafe extern "C" fn(*mut c_void),
    poll: unsafe extern "C" fn(*mut c_void) -> i32,
    recover: Option<unsafe extern "C" fn(*mut c_void)>,
    _library: libloading::Library,
}
impl DeviceStream {
    pub fn open(
        capture: bool,
        callback: Callback,
        context: *mut c_void,
        output_uid: Option<&str>,
    ) -> Result<Self> {
        unsafe {
            let path = std::env::current_exe()?
                .parent()
                .context("worker directory")?
                .join("libtailsync_audio.dylib");
            let library =
                libloading::Library::new(path).context("load bundled native audio adapter")?;
            let abi = library
                .get::<unsafe extern "C" fn() -> u32>(b"ts_audio_abi_version")
                .context(
                    "native audio component version missing; update the complete app bundle",
                )?;
            ensure!(
                abi() == 2,
                "native audio component version mismatch; update the complete app bundle"
            );
            let open = library
                .get::<unsafe extern "C" fn(i32, Callback, *mut c_void) -> *mut c_void>(
                    b"ts_audio_open",
                )?;
            let close = *library.get::<unsafe extern "C" fn(*mut c_void)>(b"ts_audio_close")?;
            let poll =
                *library.get::<unsafe extern "C" fn(*mut c_void) -> i32>(b"ts_audio_poll")?;
            let recover = library
                .get::<unsafe extern "C" fn(*mut c_void)>(b"ts_audio_recover")
                .ok()
                .map(|symbol| *symbol);
            let rate_fn =
                library.get::<unsafe extern "C" fn(*mut c_void) -> f64>(b"ts_audio_rate")?;
            let pointer = if let Some(uid) = output_uid {
                ensure!(!capture, "custom audio output is receive-only");
                let uid = std::ffi::CString::new(uid)?;
                let open_output = library
                    .get::<unsafe extern "C" fn(
                        *const std::ffi::c_char,
                        Callback,
                        *mut c_void,
                    ) -> *mut c_void>(b"ts_audio_open_output")
                    .context(
                        "update the bundled native audio adapter for output device selection",
                    )?;
                open_output(uid.as_ptr(), callback, context)
            } else {
                open(i32::from(capture), callback, context)
            };
            if output_uid.is_some() {
                ensure!(
                    !pointer.is_null(),
                    "selected audio output device is unavailable"
                );
            }
            ensure!(!pointer.is_null(),"cannot open native audio: check system audio permission and device (Mac sending requires 14.2+)");
            let rate = *rate_fn;
            Ok(Self {
                pointer,
                rate,
                close,
                poll,
                recover,
                _library: library,
            })
        }
    }
    pub fn rate(&self) -> f64 {
        unsafe { (self.rate)(self.pointer) }
    }
    pub fn poll(&self) -> Result<bool> {
        match unsafe { (self.poll)(self.pointer) } {
            0 | 2 => Ok(false),
            1 => Ok(true),
            -14 => anyhow::bail!(
                "audio device recovery timed out; reconnect or select an available output device"
            ),
            status => anyhow::bail!("audio device changed or stopped ({status})"),
        }
    }
    fn recover_stalled_capture(&self) -> bool {
        if let Some(recover) = self.recover {
            unsafe { recover(self.pointer) };
            true
        } else {
            false
        }
    }
}
impl Drop for DeviceStream {
    fn drop(&mut self) {
        unsafe { (self.close)(self.pointer) }
    }
}

// All Swift/CoreAudio object creation, polling and destruction remain on one control thread.
// The outer handle is Send without asserting that a raw Objective-C pointer is thread-safe.
pub struct Native {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    status: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    rate: std::sync::Arc<std::sync::atomic::AtomicU64>,
    error: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}
impl Native {
    pub fn open(
        capture: bool,
        callback: Callback,
        context: *mut c_void,
        metrics: std::sync::Arc<super::Metrics>,
        output_uid: Option<String>,
    ) -> Result<Self> {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(AtomicBool::new(true));
        let thread_stop = stop.clone();
        let thread_status = status.clone();
        let rate = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let thread_rate = rate.clone();
        let error = Arc::new(std::sync::Mutex::new(None));
        let thread_error = error.clone();
        let context = context as usize;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let thread = std::thread::spawn(move || {
            let result = (|| -> Result<()> {
                let io = DeviceStream::open(
                    capture,
                    callback,
                    context as *mut c_void,
                    output_uid.as_deref(),
                )?;
                thread_rate.store(io.rate().to_bits(), Ordering::Release);
                if tx.send(Ok(())).is_err() {
                    return Ok(());
                }
                let mut was_recovering = false;
                let mut captured = metrics.capture_samples.load(Ordering::Relaxed);
                let mut last_progress = std::time::Instant::now();
                while !thread_stop.load(Ordering::Acquire) {
                    let recovering = io.poll()?;
                    if recovering {
                        metrics.device_recovering.store(true, Ordering::Release);
                        was_recovering = true;
                    } else if was_recovering {
                        thread_rate.store(io.rate().to_bits(), Ordering::Release);
                        metrics.device_generation.fetch_add(1, Ordering::AcqRel);
                        metrics.device_recovering.store(false, Ordering::Release);
                        was_recovering = false;
                        last_progress = std::time::Instant::now();
                    }
                    let observed = metrics.capture_samples.load(Ordering::Relaxed);
                    if observed != captured {
                        captured = observed;
                        last_progress = std::time::Instant::now();
                    } else if capture
                        && !was_recovering
                        && last_progress.elapsed() >= std::time::Duration::from_millis(750)
                    {
                        // A display transition may stop the process tap while
                        // the output clock still reports itself as running.
                        metrics.device_recovering.store(true, Ordering::Release);
                        if io.recover_stalled_capture() {
                            was_recovering = true;
                        } else {
                            metrics.device_recovering.store(false, Ordering::Release);
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(())
            })();
            if let Err(error) = result {
                *thread_error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(format!("{error:#}"));
                thread_status.store(false, Ordering::Release);
                let _ = tx.send(Err(format!("{error:#}")));
            }
        });
        match rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                status,
                thread: Some(thread),
                rate,
                error,
            }),
            error => {
                stop.store(true, Ordering::Release);
                let _ = thread.join();
                anyhow::bail!("native audio initialization failed: {error:?}");
            }
        }
    }
    pub fn rate(&self) -> f64 {
        f64::from_bits(self.rate.load(std::sync::atomic::Ordering::Acquire))
    }
    pub fn poll(&self) -> Result<()> {
        if !self.status.load(std::sync::atomic::Ordering::Acquire) {
            anyhow::bail!(
                "{}",
                self.error
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_deref()
                    .unwrap_or("audio device changed or stopped")
            );
        }
        Ok(())
    }
}
impl Drop for Native {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Load and resolve the bundled adapter without opening a device or asking for capture permission.
pub fn verify_library() -> Result<()> {
    let path = std::env::current_exe()?
        .parent()
        .context("worker directory")?
        .join("libtailsync_audio.dylib");
    unsafe {
        let library =
            libloading::Library::new(path).context("load bundled native audio adapter")?;
        let abi = library
            .get::<unsafe extern "C" fn() -> u32>(b"ts_audio_abi_version")
            .context("native audio component version missing; update the complete app bundle")?;
        ensure!(
            abi() == 2,
            "native audio component version mismatch; update the complete app bundle"
        );
        for symbol in [
            b"ts_audio_open".as_slice(),
            b"ts_audio_close",
            b"ts_audio_rate",
            b"ts_audio_poll",
        ] {
            let _ = library.get::<*const c_void>(symbol)?;
        }
    }
    Ok(())
}
