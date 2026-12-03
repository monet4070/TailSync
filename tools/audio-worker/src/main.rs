mod active_route;
mod capture;
mod diagnostics;
mod native;
mod runtime;
#[cfg(all(target_os = "windows", feature = "wasapi-event-experiment"))]
mod wasapi_experiment;
#[cfg(any(windows, test))]
mod windows_recovery;
use anyhow::{bail, ensure, Result};
use diagnostics::Event;
use std::{
    collections::VecDeque,
    io::Write,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tailsync_audio::{
    codec::{
        inspect_opus_packet, EncoderAdaptation, OpusDecoder, OpusEncoder, PlayoutDecoder,
        RateConverter,
    },
    incident::RouteTrace,
    jitter::{JitterBuffer, PLAYBACK_POLL_INTERVAL},
    media::{MediaConnection, MediaPath, MediaSession, PreparedMedia},
    pcm::{GainEnvelope, StereoLimiter},
    profile::{PlaybackProfile, PROFILE_VERSION, WORKER_PROTOCOL},
    quality, transport,
    wire::{FeedbackPacket, Packet, FEEDBACK_LEN},
    worker::{Input, Output, Purpose, Role},
    CHANNELS, MAX_DATAGRAM, SAMPLES,
};
type IpcReader = tailsync_audio::ipc::JsonLines<tokio::io::Stdin>;
fn emit(event: &Output) -> Result<()> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, event)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
fn report_terminal_error(error: &anyhow::Error, route_events: RouteTrace) -> bool {
    static REPORTED: std::sync::Once = std::sync::Once::new();
    let mut reported = false;
    REPORTED.call_once(|| {
        reported = emit(&Output::Stopped {
            reason: error.to_string(),
            setup: error
                .downcast_ref::<tailsync_audio::media::SetupFailure>()
                .map(|e| e.setup.clone()),
            route_events,
        })
        .is_ok();
    });
    reported
}
async fn await_host_stop<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tailsync_audio::ipc::JsonLines<R>,
    limit: Duration,
) {
    let _ = tokio::time::timeout(limit, async {
        while let Ok(command) = reader.read::<Input>().await {
            if matches!(command, Input::Stop) {
                break;
            }
        }
    })
    .await;
}
fn main() {
    let result = runtime::build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(run()));
    if let Err(error) = result {
        report_terminal_error(&error, RouteTrace::default());
        eprintln!("audio worker: {error:#}");
        std::process::exit(1);
    }
}
async fn run() -> Result<()> {
    if let Some(argument) = std::env::args().nth(1) {
        match argument.as_str() {
            "--probe-lan" => {
                let remote = std::env::args()
                    .nth(2)
                    .ok_or_else(|| anyhow::anyhow!("IPv4 peer required"))?
                    .parse()?;
                println!(
                    "{}",
                    serde_json::to_string(&tailsync_audio::lan::LanPath::select(remote)?)?
                );
                return Ok(());
            }
            "--probe-route" => {
                let args: Vec<_> = std::env::args().collect();
                ensure!(args.len() == 4, "interface and route address required");
                println!(
                    "{}",
                    serde_json::to_string(&MediaPath::select(&args[2], &args[3])?)?
                );
                return Ok(());
            }
            "--diagnostics-configure" => {
                return diagnostics::configure(&std::env::args().nth(2).unwrap_or_default());
            }
            "--diagnostics-status" => return diagnostics::status(),
            "--self-check" => {
                native::self_check()?;
                let _ = OpusEncoder::new()?;
                let _ = OpusDecoder::new()?;
                let _ = transport::Identity::generate()?;
                println!(
                    "{}",
                    serde_json::json!({"protocol":WORKER_PROTOCOL,"profile_version":PROFILE_VERSION,"native_abi":2,"test_support":cfg!(feature="test-support"),"wasapi_event_experiment":cfg!(feature="wasapi-event-experiment"),"codec":"opus","rate":48000,"channels":2,"network_preflight":true,"transports":["lan","tailscale","iroh"],"diagnostics_schema":2,"opus_version":tailsync_audio::codec::opus_version()})
                );
                return Ok(());
            }
            "--probe-capture" | "--probe-playback" => {
                return probe(argument == "--probe-capture", None).await
            }
            "--probe-playback-profile" => {
                let mode = std::env::args()
                    .nth(2)
                    .ok_or_else(|| anyhow::anyhow!("playback mode required"))?;
                let mode = serde_json::from_value(serde_json::Value::String(mode))?;
                return probe(false, Some(PlaybackProfile::for_mode(mode))).await;
            }
            #[cfg(all(target_os = "windows", feature = "wasapi-event-experiment"))]
            "--probe-wasapi-io" => return wasapi_experiment::run().await,
            _ => bail!("unknown worker option"),
        }
    }
    let mut reader = IpcReader::new(tokio::io::stdin());
    let Input::Prepare { path, role } =
        tokio::time::timeout(Duration::from_secs(5), reader.read::<Input>()).await??
    else {
        bail!("expected prepare");
    };
    native::self_check()?;
    let (prepared, endpoint) = {
        let mut preparation = Box::pin(PreparedMedia::prepare(path.clone()));
        loop {
            tokio::select! {
                result=&mut preparation=>break result?,
                input=reader.read::<Input>()=>match input?{Input::Stop=>return Ok(()),Input::KeepAlive=>{},_=>bail!("unexpected worker command during endpoint preparation")},
            }
        }
    };
    emit(&Output::Prepared {
        endpoint,
        protocol: WORKER_PROTOCOL,
        profile_version: PROFILE_VERSION,
    })?;
    let mut output_uid = None;
    let authorization_deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    let (session, remote, purpose, profile, authorized_volume, fast_start) = loop {
        match tokio::time::timeout_at(authorization_deadline, reader.read::<Input>()).await?? {
            Input::Authorize {
                session,
                remote,
                purpose,
                profile,
                initial_volume,
                fast_start,
            } => {
                profile.validate()?;
                ensure!(
                    initial_volume.is_finite() && (0.0..=1.0).contains(&initial_volume),
                    "invalid initial volume"
                );
                break (
                    session,
                    remote,
                    purpose,
                    profile,
                    initial_volume,
                    fast_start,
                );
            }
            Input::SelectOutput { uid } => {
                ensure!(
                    cfg!(any(target_os = "macos", target_os = "windows")) && role == Role::Receive,
                    "custom audio output requires a supported receiving device"
                );
                ensure!(
                    !uid.is_empty() && uid.len() <= 512 && !uid.contains('\0'),
                    "invalid audio output device UID"
                );
                output_uid = Some(uid);
                emit(&Output::OutputSelected)?;
            }
            Input::Stop => return Ok(()),
            Input::KeepAlive => {}
            _ => bail!("expected session authorization"),
        }
    };
    ensure!(session != [0; 16], "invalid audio authorization generation");
    path.validate()?;
    emit(&Output::Configured)?;
    let receiver = role == Role::Receive;
    let mut initial_volume = authorized_volume;
    let media = {
        let mut connecting = Box::pin(prepared.connect(remote, receiver, session));
        loop {
            tokio::select! {
                result=&mut connecting=>break result?,
                input=reader.read::<Input>()=>match input?{Input::Stop=>return Ok(()),Input::KeepAlive=>{},Input::Volume{value}=>{ensure!(value.is_finite()&&(0.0..=1.0).contains(&value),"invalid volume");initial_volume=value;},_=>bail!("unexpected worker command during media connection")},
            }
        }
    };
    let report = {
        let probe = if fast_start && purpose == Purpose::Audio {
            quality::ProbeKind::Fast
        } else {
            quality::ProbeKind::Full
        };
        let mut measurement = Box::pin(quality::measure_with_probe(
            &media.connection,
            session,
            probe,
        ));
        let mut parent = Instant::now();
        let mut timer = tokio::time::interval(Duration::from_millis(250));
        loop {
            tokio::select! {
                result=&mut measurement=>break result?,
                input=reader.read::<Input>()=>{parent=Instant::now();match input?{Input::Stop=>return Ok(()),Input::KeepAlive=>{},Input::Volume{value}=>{ensure!(value.is_finite()&&(0.0..=1.0).contains(&value),"invalid volume");initial_volume=value;},_=>bail!("unexpected worker command during network evaluation")}},
                _=timer.tick()=>{ensure!(parent.elapsed()<Duration::from_secs(3),"audio parent heartbeat lost during network evaluation");path.validate()?;},
            }
        }
    };
    let passed = report.assess_for(&profile).passed;
    let marker = media.connection.path_marker();
    emit(&Output::Measured {
        report,
        transport: marker.clone(),
        setup: Some(media.setup.clone()),
    })?;
    let decision_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        tokio::select! {
            input=reader.read::<Input>()=>match input?{
                Input::Start{session:accepted}=>{ensure!(accepted==session && purpose==Purpose::Audio && passed,"audio requires a successful network evaluation and host authorization");break;},
                Input::Stop=>{media.close().await;return Ok(());},Input::KeepAlive=>{},
                Input::Volume{value}=>{ensure!(value.is_finite()&&(0.0..=1.0).contains(&value),"invalid volume");initial_volume=value;},
                _=>bail!("unexpected worker command after network evaluation"),
            },
            // A completed probe waits for host cleanup. A peer that has already
            // exchanged reports may close without invalidating our measurement.
            reason=media.connection.closed(),if purpose==Purpose::Audio=>bail!("media path closed after network evaluation: {reason}"),
            _=tokio::time::sleep_until(decision_deadline)=>bail!("network evaluation approval expired"),
        }
    }
    let active_marker = media.connection.path_marker();
    path.validate_selected_route(&marker, &active_marker)?;
    media.lock_selected_route(&active_marker);
    let mut initialization = tokio::task::spawn_blocking(move || {
        native::Native::open_with_profile(!receiver, output_uid, profile)
    });
    let initialization_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let (native, stream) = loop {
        tokio::select! {
            result=&mut initialization=>break result??,
            input=reader.read::<Input>()=>match input?{Input::Stop=>{emit(&Output::Stopped{reason:"stopped".into(),setup:None,route_events:RouteTrace::default()})?;std::process::exit(0);},Input::KeepAlive=>{},Input::Volume{value}=>{ensure!(value.is_finite()&&(0.0..=1.0).contains(&value),"invalid volume");initial_volume=value;},_=>bail!("unexpected worker command during audio initialization")},
            reason=media.connection.closed()=>bail!("media connection closed during permission or device initialization: {reason}"),
            _=tokio::time::sleep_until(initialization_deadline)=>bail!("native audio permission or device initialization timed out"),
        }
    };
    native.poll()?;
    emit(&Output::Active { profile })?;
    let mut diagnostics = match diagnostics::Recorder::open() {
        Ok(recorder) => recorder,
        Err(error) => {
            eprintln!("audio metadata diagnostics disabled: {error}");
            None
        }
    };
    let clock = native.metrics.clock;
    let mut route_events = RouteTrace::default();
    let result = media_loop(
        &mut reader,
        &media,
        &native,
        stream,
        &mut diagnostics,
        MediaConfig {
            session,
            role,
            path: &path,
            path_marker: &active_marker,
            initial_volume,
            profile,
            route_events: &mut route_events,
        },
    )
    .await;
    let reported = result
        .as_ref()
        .err()
        .is_some_and(|error| report_terminal_error(error, std::mem::take(&mut route_events)));
    drop(native);
    if let Some(d) = &mut diagnostics {
        d.finish(
            clock.elapsed().as_micros() as u64,
            if result.is_ok() {
                "stop"
            } else {
                "media_error"
            },
            true,
        );
    }
    if reported {
        await_host_stop(&mut reader, Duration::from_millis(750)).await;
    }
    media.close().await;
    result?;
    emit(&Output::Stopped {
        reason: "stopped".into(),
        setup: None,
        route_events,
    })?;
    Ok(())
}
struct MediaConfig<'a> {
    session: [u8; 16],
    role: Role,
    path: &'a MediaPath,
    path_marker: &'a str,
    initial_volume: f32,
    profile: PlaybackProfile,
    route_events: &'a mut RouteTrace,
}
async fn media_loop(
    reader: &mut IpcReader,
    media: &MediaSession,
    native: &native::Native,
    mut stream: native::Stream,
    diagnostics: &mut Option<diagnostics::Recorder>,
    config: MediaConfig<'_>,
) -> Result<()> {
    let connection = &media.connection;
    let MediaConfig {
        session,
        role,
        path,
        path_marker,
        initial_volume,
        profile,
        route_events,
    } = config;
    let mut encoder = OpusEncoder::new()?;
    let mut decoder = PlayoutDecoder::with_pcm_target_frames(profile.pcm_target_frames())?;
    let mut capture_frames = (native.rate / 100.).round() as usize;
    let mut capture_converter = RateConverter::new(native.rate, capture_frames)?;
    let mut capture_envelope = tailsync_audio::pcm::RenderEnvelope::default();
    let mut gain_envelope = GainEnvelope::new(initial_volume);
    let mut limiter = StereoLimiter::default();
    let mut capture = VecDeque::with_capacity(SAMPLES * 4);
    let mut normalized = VecDeque::with_capacity(SAMPLES * 4);
    let mut capture_frame = Vec::with_capacity(capture_frames * 2);
    let mut resampled_frame = Vec::with_capacity(capture_converter.max_output_samples());
    let mut encode_pcm = Vec::with_capacity(SAMPLES);
    let mut opus_buf = Vec::with_capacity(MAX_DATAGRAM);
    let mut wire_buf = Vec::with_capacity(MAX_DATAGRAM);
    let mut feedback_buf = Vec::with_capacity(FEEDBACK_LEN);
    let mut render_buf = Vec::with_capacity(decoder.max_output_samples());
    let mut jitter = JitterBuffer::with_config(profile.jitter_config()?);
    let mut encoder_adaptation = EncoderAdaptation::new();
    if role == Role::Send {
        let initial = encoder_adaptation.settings();
        jitter.stats.tx_bitrate_kbps = initial.bitrate_kbps;
        jitter.stats.tx_loss_hint_pct = initial.loss_hint_pct;
    }
    let mut sequence = 0;
    let mut volume = initial_volume;
    let mut last_parent = Instant::now();
    let mut last_audio = Instant::now();
    let mut last_tick = Instant::now();
    let mut last_stats = Instant::now();
    let mut last_feedback = Instant::now();
    let mut feedback_seq = 0u16;
    let mut fb_prev_fec = 0u64;
    let mut route = active_route::ActiveRoute::new(path_marker, Instant::now());
    let mut first_audio = false;
    let mut rx_sequence = None;
    let mut device_generation = 0;
    let mut was_recovering = false;
    let mut silence_deadline = None;
    #[cfg(windows)]
    let mut capture_watch = windows_recovery::CaptureWatch::new(last_audio);
    #[cfg(windows)]
    let mut suspend_bias = windows_recovery::suspend_bias();
    let clock = native.metrics.clock;
    if let Some(d) = &diagnostics {
        d.record(Event::Start {
            schema: 2,
            profile,
            admission_version: 1,
            origin: "live",
            us: clock.elapsed().as_micros() as u64,
            unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_millis() as u64,
            role,
            native_rate: native.rate,
            pcm_rate: if role == Role::Receive {
                48000.
            } else {
                native.rate
            },
            channels: 2,
            detail: d.detail(),
            tick_interval_us: d.tick_interval_us(),
            pcm_capacity: tailsync_audio::PCM_CAPACITY,
            startup_ms: profile.network_wait_ms as u64,
            max_drain: 3,
            opus_version: tailsync_audio::codec::opus_version(),
        });
    }
    let mut timer = tokio::time::interval(PLAYBACK_POLL_INTERVAL);
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_native_overflow = 0;
    let mut max_tick_gap_us = 0;
    let result = async { loop {
        tokio::select! {
            command = reader.read::<Input>() => match command? {
                Input::Stop => return Ok(()),
                Input::KeepAlive => last_parent = Instant::now(),
                Input::Volume { value } => {
                    ensure!(value.is_finite() && (0.0..=1.0).contains(&value), "invalid volume");
                    volume = value;
                    gain_envelope.set_target(value);
                }
                _ => bail!("unexpected worker command"),
            },
            datagram = connection.read_datagram(), if role == Role::Receive => {
                let data = datagram?;
                if route.paused_since().is_some() { continue; }
                match Packet::decode(&data, session) {
                    Ok(packet) => match inspect_opus_packet(&packet.payload) {
                        Ok(info) => {
                            let now = Instant::now();
                            let seq = packet.sequence;
                            rx_sequence = Some(seq);
                            let accepted = jitter.insert_with_lbrr(packet, now, info.has_lbrr);
                            if let Some(d) = &diagnostics {
                                d.record(Event::Rx { us: clock.elapsed().as_micros() as u64, seq, accepted,
                                    queue: jitter.stats.queue_frames, resyncs: jitter.stats.resyncs });
                            }
                            if accepted {
                                first_audio = true;
                                last_audio = now;
                                // Drain immediately when a playout deadline is already due,
                                // avoiding 0-5 ms receive timer phase delay.
                                if let native::Stream::Playback(producer) = &mut stream {
                                    let ready = !was_recovering
                                        && !native.metrics.device_recovering.load(Ordering::Acquire)
                                        && native.metrics.device_generation.load(Ordering::Acquire) == device_generation
                                        && route.paused_since().is_none()
                                        && jitter.is_due(now);
                                    if ready {
                                        drain_playback(
                                            producer,
                                            &mut jitter,
                                            &mut decoder,
                                            &mut gain_envelope,
                                            &mut limiter,
                                            &mut render_buf,
                                            diagnostics,
                                            clock,
                                            now,
                                            native.metrics.max_callback_samples.load(Ordering::Relaxed) as usize / CHANNELS,
                                        )?;
                                    }
                                }
                            }
                        }
                        Err(_) => jitter.stats.malformed += 1,
                    },
                    Err(_) => jitter.stats.malformed += 1,
                }
            },
            datagram = connection.read_datagram(), if role == Role::Send => {
                let data = datagram?;
                if route.paused_since().is_some() { continue; }
                if let Ok(fb) = FeedbackPacket::decode(&data, session) {
                    if let Some(settings) = encoder_adaptation.on_feedback(fb, Instant::now()) {
                        encoder.apply_adaptation(settings)?;
                        jitter.stats.tx_bitrate_kbps = settings.bitrate_kbps;
                        jitter.stats.tx_loss_hint_pct = settings.loss_hint_pct;
                    }
                }
            },
            reason = connection.closed() => bail!("audio connection closed: {reason}"),
            _ = timer.tick() => {
                let now = Instant::now();
                let tick_gap = now.duration_since(last_tick);
                #[cfg(windows)]
                let (recover_capture_tick, capture_samples) = {
                    let current_bias = windows_recovery::suspend_bias();
                    let suspended = current_bias.saturating_sub(suspend_bias);
                    suspend_bias = current_bias;
                    let samples = native.metrics.capture_samples.load(Ordering::Relaxed);
                    let callback_us = native.metrics.last_callback_us.load(Ordering::Relaxed);
                    let callback_age = (callback_us != 0).then(|| {
                        now.saturating_duration_since(native.metrics.clock + Duration::from_micros(callback_us))
                    });
                    ensure!(suspended < windows_recovery::MEDIA_STALL, "audio interrupted or computer slept");
                    let recover = role == Role::Send
                        && windows_recovery::can_recover_capture_tick(
                            tick_gap, now.duration_since(last_audio), suspended,
                            capture_watch.has_new_samples(samples), callback_age,
                        )
                        && !native.metrics.device_recovering.load(Ordering::Acquire);
                    (recover, samples)
                };
                #[cfg(not(windows))]
                let recover_capture_tick = false;
                ensure!(tick_gap < Duration::from_secs(2) || recover_capture_tick, "audio interrupted or computer slept");
                last_tick = now;
                max_tick_gap_us = max_tick_gap_us.max(tick_gap.as_micros() as u64);
                if let Some(d) = diagnostics.as_mut().and_then(|d| d.tick_due(clock.elapsed().as_micros() as u64).then_some(d)) {
                    let occupancy = match &stream {
                        native::Stream::Capture(c) => c.slots(),
                        native::Stream::Playback(p) => tailsync_audio::PCM_CAPACITY-p.slots(),
                    };
                    d.observe_tick(
                        clock.elapsed().as_micros() as u64,
                        tick_gap.as_micros() as u64,
                        max_tick_gap_us,
                        occupancy,
                        if role == Role::Receive { 48000. } else { native.current_rate() },
                        role == Role::Receive,
                        &jitter.stats,
                        &native.metrics,
                        connection.datagram_counters(),
                    );
                    max_tick_gap_us = 0;
                }
                ensure!(now.duration_since(last_parent) < Duration::from_secs(3), "audio parent heartbeat lost");
                native.poll()?;
                let device_recovering = native.metrics.device_recovering.load(Ordering::Acquire);
                #[cfg(windows)]
                let gap = if role == Role::Send {
                    capture_watch.observe(now, capture_samples)?
                } else { windows_recovery::CaptureState::Live };
                #[cfg(windows)]
                let recovering = device_recovering || gap == windows_recovery::CaptureState::Bridge;
                #[cfg(not(windows))]
                let recovering = device_recovering;
                let generation = native.metrics.device_generation.load(Ordering::Acquire);
                if generation != device_generation {
                    let rate = native.current_rate();
                    capture_frames = (rate / 100.).round() as usize;
                    capture_converter = RateConverter::new(rate, capture_frames)?;
                    capture.clear(); normalized.clear();
                    jitter.reset_for_device_change();
                    decoder = PlayoutDecoder::with_pcm_target_frames(profile.pcm_target_frames())?;
                    limiter.reset();
                    gain_envelope.reset_to(volume);
                    if let native::Stream::Capture(consumer) = &mut stream {
                        discard_consumer(consumer);
                    }
                    device_generation = generation;
                    if let Some(d) = &diagnostics {
                        d.record(Event::DeviceReset { us: clock.elapsed().as_micros() as u64, generation });
                    }
                }
                if recovering != was_recovering {
                    if let Some(d) = &diagnostics {
                        d.record(Event::DeviceRecovery { us: clock.elapsed().as_micros() as u64, recovering, generation, sample_rate: native.current_rate() });
                    }
                    was_recovering = recovering;
                }
                let mut route_transition = false;
                if route.check_due(now) {
                    let stage = Instant::now();
                    let previous_pause = route.paused_since();
                    let max_rtt_ms = quality::AdmissionBudget::for_mode(profile.mode).max_rtt_p95_ms;
                    let outcome = route.check(
                        path,
                        &connection.path_marker(),
                        connection.rtt_ms(),
                        max_rtt_ms,
                        now,
                        clock.elapsed().as_millis() as u64,
                        route_events,
                    )?;
                    if outcome == active_route::RouteCheck::DirectHandoff {
                        media.lock_selected_route(route.expected());
                    }
                    route_transition = outcome == active_route::RouteCheck::TraceUpdated
                        || (outcome == active_route::RouteCheck::DirectHandoff && previous_pause.is_some());
                    match (previous_pause, route.paused_since()) {
                        (None, Some(_)) => {
                            jitter.reset_playout();
                            limiter.reset();
                            capture.clear(); normalized.clear(); capture_converter.reset();
                            silence_deadline = None;
                        }
                        (Some(start), None) => {
                            if let native::Stream::Capture(consumer) = &mut stream {
                                discard_consumer(consumer);
                                if !recovering { sequence += (now.duration_since(start).as_millis() / 10) as u64; }
                            }
                        }
                        _ => {}
                    }
                    if let Some(d) = &diagnostics {
                        d.record(Event::RouteCheck { us: clock.elapsed().as_micros() as u64, duration_us: stage.elapsed().as_micros() as u64 });
                    }
                }
                match &mut stream {
                    native::Stream::Capture(consumer) => {
                        if let Some(settings) = encoder_adaptation.poll_stale(now) {
                            encoder.apply_adaptation(settings)?;
                            jitter.stats.tx_bitrate_kbps = settings.bitrate_kbps;
                            jitter.stats.tx_loss_hint_pct = settings.loss_hint_pct;
                        }
                        #[cfg(windows)]
                        if gap == windows_recovery::CaptureState::Resumed {
                            discard_consumer(consumer);
                            capture.clear(); normalized.clear(); capture_converter.reset();
                        }
                        if route.paused_since().is_some() {
                            discard_consumer(consumer);
                        } else if recovering || recover_capture_tick {
                            discard_consumer(consumer);
                            capture.clear(); normalized.clear();
                            if recover_capture_tick {
                                capture_converter.reset();
                            }
                            if let Some(skipped) = recovery_silence_due(&mut silence_deadline, last_audio, now) {
                                sequence += skipped;
                                let mut silence = [0.; SAMPLES];
                                capture_envelope.apply(&mut silence, 0);
                                send_audio(connection, &mut encoder, session, &mut sequence, &silence, &mut opus_buf, &mut wire_buf)?;
                                last_audio = now;
                            }
                        } else {
                        silence_deadline = None;
                        if tick_gap >= Duration::from_millis(100) {
                            sequence += (tick_gap.as_millis() / 10) as u64;
                            discard_consumer(consumer);
                            capture.clear(); normalized.clear(); capture_converter.reset();
                        }
                        let mut remaining = consumer.slots();
                        while capture::next_frame_into(consumer, &mut capture, &mut remaining, capture_frames*2, &mut capture_frame) {
                            capture_converter.convert_into(&capture_frame, None, &mut resampled_frame)?;
                            normalized.extend(resampled_frame.iter().copied());
                            while normalized.len() >= SAMPLES {
                                encode_pcm.clear();
                                encode_pcm.extend(normalized.drain(..SAMPLES));
                                capture_envelope.apply(&mut encode_pcm, SAMPLES);
                                jitter.stats.capture_samples += encode_pcm.len() as u64;
                                jitter.stats.capture_peak = encode_pcm.iter().map(|v| v.abs()).fold(jitter.stats.capture_peak, f32::max);
                                let sent_sequence = sequence;
                                let send_space_before = diagnostics.as_ref().filter(|d| d.detail()).map(|_| connection.datagram_send_buffer_space());
                                let packet_len = send_audio(connection, &mut encoder, session, &mut sequence, &encode_pcm, &mut opus_buf, &mut wire_buf)?;
                                if let Some(d) = &diagnostics {
                                    d.record(Event::Tx { us: clock.elapsed().as_micros() as u64, seq: sent_sequence, bytes: packet_len,
                                        send_space_before: send_space_before.unwrap_or(0), send_space_after: connection.datagram_send_buffer_space() });
                                }
                                last_audio = now;
                            }
                        }
                        ensure!(last_audio.elapsed() < Duration::from_secs(2), "no PCM from system audio: permission revoked, denied or device stopped");
                        }
                    }
                    native::Stream::Playback(producer) => {
                        let timeout = if first_audio { Duration::from_secs(3) } else { Duration::from_secs(30) };
                        ensure!(last_audio.elapsed() < timeout, "audio network interrupted");
                        if recovering || route.paused_since().is_some() {
                            limiter.advance_silence((tick_gap.as_secs_f64() * tailsync_audio::RATE as f64) as usize);
                        } else {
                            drain_playback(
                                producer,
                                &mut jitter,
                                &mut decoder,
                                &mut gain_envelope,
                                &mut limiter,
                                &mut render_buf,
                                diagnostics,
                                clock,
                                now,
                                native.metrics.max_callback_samples.load(Ordering::Relaxed) as usize / CHANNELS,
                            )?;
                            if first_audio && last_feedback.elapsed() >= Duration::from_millis(500) {
                                last_feedback = now;
                                if let Some(ratios) = jitter.take_feedback(now) {
                                    let fec_delta = jitter.stats.fec_recovered.saturating_sub(fb_prev_fec);
                                    fb_prev_fec = jitter.stats.fec_recovered;
                                    feedback_seq = feedback_seq.wrapping_add(1);
                                    let fb = FeedbackPacket {
                                        session,
                                        report_seq: feedback_seq,
                                        loss_permille: ratios.loss_permille,
                                        late_permille: ratios.late_permille,
                                        target_ms: jitter.target_ms(),
                                        fec_recovered_delta: fec_delta.min(u16::MAX as u64) as u16,
                                        flags: 0,
                                    };
                                    if fb.encode_into(&mut feedback_buf).is_ok() {
                                        let _ = connection.send_datagram(feedback_buf.as_slice().to_vec().into());
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(d) = &diagnostics {
                    let duration = now.elapsed();
                    if duration > Duration::from_millis(2) {
                        d.record(Event::BusyTick { us: clock.elapsed().as_micros() as u64, duration_us: duration.as_micros() as u64 });
                    }
                }
                if route_transition || last_stats.elapsed() > Duration::from_secs(1) {
                    let stage = Instant::now();
                    jitter.stats.underruns = native.metrics.underruns.load(Ordering::Relaxed);
                    jitter.stats.rendered_samples = native.metrics.rendered_samples.load(Ordering::Relaxed);
                    let native_overflow = native.metrics.overflow.load(Ordering::Relaxed);
                    jitter.stats.overflow += native_overflow.saturating_sub(last_native_overflow);
                    last_native_overflow = native_overflow;
                    let counters = connection.datagram_counters();
                    let health = tailsync_audio::incident::Health {
                        elapsed_ms: clock.elapsed().as_millis() as u64,
                        rtt_ms: connection.rtt_ms(),
                        transport: connection.transport_label().into(),
                        pcm_samples: match &stream { native::Stream::Capture(c)=>c.slots(),native::Stream::Playback(p)=>tailsync_audio::PCM_CAPACITY-p.slots() },
                        pcm_rate: if role==Role::Receive {48000} else {native.current_rate() as u32},
                        max_tick_gap_us,
                        last_media_age_ms: last_audio.elapsed().as_millis() as u64,
                        device_generation: native.metrics.device_generation.load(Ordering::Relaxed),
                        device_recovering: recovering,
                        native_underruns: native.metrics.underruns.load(Ordering::Relaxed),
                        native_overflows: native.metrics.overflow.load(Ordering::Relaxed),
                        max_callback_gap_us: native.metrics.max_callback_gap_us.load(Ordering::Relaxed),
                        max_callback_samples: native.metrics.max_callback_samples.load(Ordering::Relaxed),
                        device_buffer_frames: native.metrics.device_buffer_frames.load(Ordering::Relaxed),
                        device_padding_frames: native.metrics.device_padding_frames.load(Ordering::Relaxed),
                        send_buffer_space_bytes: counters.send_buffer_space_bytes,
                        quic_lost_packets: counters.lost_packets,
                        tx_sequence: (role==Role::Send).then_some(sequence.saturating_sub(1)),
                        rx_sequence,
                    };
                    emit(&Output::Stats { stats:jitter.stats.clone(), health:Some(health), route_events:route_transition.then(|| Box::new(route_events.clone())) })?;
                    last_stats = now;
                    if let Some(d) = &diagnostics {
                        d.record(Event::StatsEmit { us: clock.elapsed().as_micros() as u64, duration_us: stage.elapsed().as_micros() as u64 });
                    }
                }
            }
        }
    }}.await;
    if let Some(d) = &diagnostics {
        let occupancy = match &stream {
            native::Stream::Capture(c) => c.slots(),
            native::Stream::Playback(p) => tailsync_audio::PCM_CAPACITY - p.slots(),
        };
        d.observe_tick(
            clock.elapsed().as_micros() as u64,
            last_tick.elapsed().as_micros() as u64,
            max_tick_gap_us,
            occupancy,
            if role == Role::Receive {
                48000.
            } else {
                native.current_rate()
            },
            role == Role::Receive,
            &jitter.stats,
            &native.metrics,
            connection.datagram_counters(),
        );
    }
    result
}
// Pace silence against a deadline, not the last (possibly late) timer tick.
// A delayed control tick skips old silence instead of slowing the source clock.
fn recovery_silence_due(
    deadline: &mut Option<Instant>,
    last_audio: Instant,
    now: Instant,
) -> Option<u64> {
    let due = deadline.get_or_insert(last_audio + Duration::from_millis(10));
    if now < *due {
        return None;
    }
    let skipped = now.duration_since(*due).as_millis() as u64 / 10;
    *due += Duration::from_millis((skipped + 1) * 10);
    Some(skipped)
}

fn discard_consumer(consumer: &mut rtrb::Consumer<f32>) {
    let available = consumer.slots();
    if available > 0 {
        if let Ok(chunk) = consumer.read_chunk(available) {
            chunk.commit_all();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn drain_playback(
    producer: &mut rtrb::Producer<f32>,
    jitter: &mut JitterBuffer,
    decoder: &mut PlayoutDecoder,
    gain_envelope: &mut GainEnvelope,
    limiter: &mut StereoLimiter,
    render_buf: &mut Vec<f32>,
    diagnostics: &Option<diagnostics::Recorder>,
    clock: Instant,
    now: Instant,
    max_callback_frames: usize,
) -> Result<()> {
    for _ in 0..3 {
        // Do not advance the decoder/jitter timeline and then
        // drop its output because native PCM has no room.
        if producer.slots() < decoder.max_output_samples() {
            break;
        }
        let occupancy = (tailsync_audio::PCM_CAPACITY - producer.slots()) / CHANNELS;
        let Some(playout) = jitter.pop_with_playback_headroom(now, occupancy, max_callback_frames)
        else {
            break;
        };
        if let Some(d) = diagnostics {
            d.record(Event::Play {
                us: clock.elapsed().as_micros() as u64,
                seq: playout.packet.as_ref().map(|p| p.sequence),
                skipped: playout.skipped_frames,
                discontinuity: playout.discontinuity,
                pcm_frames: occupancy,
                queue: jitter.stats.queue_frames,
                lost: jitter.stats.lost,
                late_arrivals: jitter.stats.late_arrivals,
                scheduler_skipped: jitter.stats.scheduler_skipped,
            });
        }
        decoder.render_into(playout, occupancy, &mut jitter.stats, render_buf)?;
        gain_envelope.apply(render_buf);
        jitter.stats.limiter_engaged_frames += limiter.process(render_buf);
        if producer.slots() < render_buf.len() {
            jitter.stats.overflow += 1;
        } else if !render_buf.is_empty() {
            let chunk = producer
                .write_chunk_uninit(render_buf.len())
                .map_err(|_| anyhow::anyhow!("playback queue full"))?;
            chunk.fill_from_iter(render_buf.iter().copied());
        }
    }
    Ok(())
}

fn send_audio(
    connection: &MediaConnection,
    encoder: &mut OpusEncoder,
    session: [u8; 16],
    sequence: &mut u64,
    pcm: &[f32],
    opus_buf: &mut Vec<u8>,
    wire_buf: &mut Vec<u8>,
) -> Result<usize> {
    encoder.encode_into(pcm, opus_buf)?;
    Packet::encode_frame_into(session, *sequence, opus_buf, wire_buf)?;
    let len = wire_buf.len();
    connection.send_datagram(wire_buf.as_slice().to_vec().into())?;
    *sequence += 1;
    Ok(len)
}

async fn probe(capture: bool, profile: Option<PlaybackProfile>) -> Result<()> {
    let (native, mut stream) = if let Some(profile) = profile {
        native::Native::open_with_profile(capture, None, profile)?
    } else {
        native::Native::open(capture)?
    };
    let mut count = 0u64;
    let mut energy = 0f64;
    for _ in 0..400 {
        native.poll()?;
        // Explicit device smoke: keep a bounded queue of generated zeros. No
        // capture, codec, network, or user signal is involved in this path.
        if let (Some(profile), native::Stream::Playback(producer)) = (profile, &mut stream) {
            let requested = native.metrics.max_callback_samples.load(Ordering::Relaxed) as usize;
            let target = profile
                .priming_samples(requested)
                .ok_or_else(|| anyhow::anyhow!("output callback exceeds this audio mode"))?
                .max(SAMPLES * 5);
            while tailsync_audio::PCM_CAPACITY - producer.slots() < target {
                producer
                    .push(0.)
                    .map_err(|_| anyhow::anyhow!("silent probe queue full"))?;
            }
        }
        if let native::Stream::Capture(consumer) = &mut stream {
            while let Ok(value) = consumer.pop() {
                count += 1;
                energy += f64::from(value).powi(2);
            }
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let optional = |value: &std::sync::atomic::AtomicU64| {
        let n = value.load(Ordering::Relaxed);
        (n > 0).then_some(n)
    };
    println!(
        "{}",
        serde_json::json!({"capture":capture,"sample_rate":native.rate,"samples":count,"energy":energy,
        "profile":profile,
        "callbacks":native.metrics.callbacks.load(Ordering::Relaxed),
        "rendered_samples":native.metrics.rendered_samples.load(Ordering::Relaxed),
        "underruns":native.metrics.underruns.load(Ordering::Relaxed),
        "unsupported_callback_samples":native.metrics.unsupported_callback_samples.load(Ordering::Relaxed),
        "max_callback_samples":optional(&native.metrics.max_callback_samples),
        "max_callback_gap_us":optional(&native.metrics.max_callback_gap_us),
        "device_buffer_frames":optional(&native.metrics.device_buffer_frames),
        "device_padding_frames":if cfg!(target_os="windows") && !capture {Some(native.metrics.device_padding_frames.load(Ordering::Relaxed))}else{None},
        "device_mix_rate":optional(&native.metrics.device_mix_rate),
        "device_default_period_100ns":optional(&native.metrics.device_default_period_100ns),
        "device_minimum_period_100ns":optional(&native.metrics.device_minimum_period_100ns),
        "scope":"silent output or explicit capture probe; not an acoustic measurement"})
    );
    if capture {
        ensure!(count > 0, "no captured PCM");
    }
    if profile.is_some() {
        ensure!(
            native.metrics.rendered_samples.load(Ordering::Relaxed) > 9600,
            "no silent PCM consumed by the native output"
        );
    }
    Ok(())
}

#[cfg(test)]
mod recovery_tests {
    use super::*;
    use tailsync_audio::{pcm::playback_readable, profile::Mode, FRAME, PCM_CAPACITY, RATE};
    use tokio::io::AsyncWriteExt;

    #[test]
    fn adaptive_growth_with_thin_pcm_buffer_avoids_output_underruns() {
        let profile = PlaybackProfile::for_mode(Mode::Latency);
        let mut jitter = JitterBuffer::with_config(profile.jitter_config().unwrap());
        let mut decoder =
            PlayoutDecoder::with_pcm_target_frames(profile.pcm_target_frames()).unwrap();
        let payload = OpusEncoder::new().unwrap().encode(&[0.; SAMPLES]).unwrap();
        let (mut producer, mut native_pcm) = rtrb::RingBuffer::new(PCM_CAPACITY);
        let mut render_buf = Vec::with_capacity(decoder.max_output_samples());
        let mut gain = GainEnvelope::new(1.0);
        let mut limiter = StereoLimiter::default();
        let clock = Instant::now();
        let callback_ms = 16;
        let callback_frames = RATE * callback_ms / 1000;
        let request = callback_frames * CHANNELS;
        let prime = profile.priming_samples(request).unwrap();
        let mut primed = false;
        for millis in 0..4000 {
            let now = clock + Duration::from_millis(millis as u64);
            if millis % callback_ms == 0 {
                if let Some(readable) =
                    playback_readable(native_pcm.slots(), request, prime, &mut primed)
                {
                    assert_eq!(readable, request, "native underrun at {millis} ms");
                    native_pcm.read_chunk(readable).unwrap().commit_all();
                }
            }
            let sequence = match millis % 20 {
                0 => Some(millis / 10),
                18 => Some((millis - 8) / 10),
                _ => None,
            };
            if let Some(sequence) = sequence {
                assert!(jitter.insert(
                    Packet {
                        session: [1; 16],
                        sequence: sequence as u64,
                        timestamp: (sequence * FRAME) as u64,
                        payload: payload.clone(),
                    },
                    now,
                ));
            }
            if sequence.is_some() || millis % PLAYBACK_POLL_INTERVAL.as_millis() as usize == 0 {
                drain_playback(
                    &mut producer,
                    &mut jitter,
                    &mut decoder,
                    &mut gain,
                    &mut limiter,
                    &mut render_buf,
                    &None,
                    clock,
                    now,
                    callback_frames,
                )
                .unwrap();
            }
        }
        assert!(primed);
        assert_eq!(jitter.target_ms(), 40);
        assert!(
            jitter.stats.max_queue_wait_us >= 38_000,
            "{:?}",
            jitter.stats
        );
        assert_eq!(jitter.stats.lost, 0);
    }

    #[tokio::test]
    async fn terminal_failure_waits_for_host_stop_not_heartbeat() {
        let (mut host, worker) = tokio::io::duplex(256);
        let mut reader = tailsync_audio::ipc::JsonLines::new(worker);
        let wait = await_host_stop(&mut reader, Duration::from_secs(2));
        tokio::pin!(wait);
        host.write_all(b"{\"command\":\"keep_alive\"}\n")
            .await
            .unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(10), &mut wait)
            .await
            .is_err());
        host.write_all(b"{\"command\":\"stop\"}\n").await.unwrap();
        tokio::time::timeout(Duration::from_millis(200), wait)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn terminal_failure_can_close_without_host_acknowledgment() {
        let (_host, worker) = tokio::io::duplex(256);
        let mut reader = tailsync_audio::ipc::JsonLines::new(worker);
        tokio::time::timeout(
            Duration::from_millis(250),
            await_host_stop(&mut reader, Duration::from_millis(10)),
        )
        .await
        .unwrap();
    }

    #[test]
    fn irregular_device_recovery_ticks_preserve_the_remote_ten_ms_timeline() {
        let start = Instant::now();
        let mut deadline = None;
        let mut last_audio = start;
        let mut sequence = 0;
        for millis in [5, 10, 19, 25, 30, 48, 51, 70, 81, 250, 1500] {
            let now = start + Duration::from_millis(millis);
            if let Some(skipped) = recovery_silence_due(&mut deadline, last_audio, now) {
                sequence += skipped;
                assert_eq!(sequence, millis / 10 - 1);
                sequence += 1;
                last_audio = now;
            }
        }
        assert_eq!(sequence, 150);
    }
}
