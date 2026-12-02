// Shared host orchestration: one worker and one authenticated control connection per session.
// No PCM enters this process. All audio session state is volatile and defaults to idle.
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tailsync_audio::{
    media::{environment_stamp, MediaPath, MediaPeer},
    profile::{Mode, PlaybackProfile, PROFILE_VERSION, WORKER_PROTOCOL},
    quality::{QualityIssue, QualityReport},
    worker::{Input, Output, Purpose, Role},
};
use tailsync_core::{
    crypto::Settings,
    identity::DeviceIdentity,
    peer::{admission::peer_is_allowed, inbound_source::InboundSource},
    protocol::{Command, Frame},
    secure::{self, SecureConnection},
};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, ChildStdout},
    sync::{mpsc, watch},
};

use tailsync_audio::incident::{self, Cause, Entry, Health, Report, RouteTrace, Sample, Store};
#[cfg(test)]
fn report_store() -> Option<&'static Store> {
    None
}
#[cfg(not(test))]
fn report_store() -> Option<&'static Store> {
    static STORE: OnceLock<Option<Store>> = OnceLock::new();
    STORE
        .get_or_init(|| incident::directory().and_then(Store::new).ok())
        .as_ref()
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    pub available: bool,
    pub phase: String,
    pub peer: Option<String>,
    pub role: Option<Role>,
    pub session: Option<[u8; 16]>,
    pub volume: f32,
    pub reason: Option<String>,
    pub stats: Option<tailsync_audio::jitter::Stats>,
}
struct Session {
    report: Report,
    control_received: Instant,
    control_tick: Instant,
    health: Option<Health>,
    health_received: Option<Instant>,
    snapshot: Snapshot,
    requested_profile: PlaybackProfile,
    active_profile: Option<PlaybackProfile>,
    legacy_peer: bool,
    stop: watch::Sender<bool>,
    accept: watch::Sender<bool>,
    commands: mpsc::Sender<Input>,
}
#[derive(Default)]
struct Manager {
    session: Option<Session>,
    last_reason: Option<String>,
    networks: Vec<NetworkEntry>,
    output_device_uid: Option<String>,
}
fn manager() -> &'static Mutex<Manager> {
    static VALUE: OnceLock<Mutex<Manager>> = OnceLock::new();
    VALUE.get_or_init(|| Mutex::new(Manager::default()))
}
fn worker_path() -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("TAILSYNC_AUDIO_TEST_WORKER") {
        return Ok(PathBuf::from(path));
    }
    Ok(std::env::current_exe()?
        .parent()
        .context("application directory")?
        .join(if cfg!(windows) {
            "tailsync-audio-worker.exe"
        } else {
            "tailsync-audio-worker"
        }))
}
pub fn available() -> bool {
    if std::env::var_os("TAILSYNC_DISABLE_AUDIO").is_some() {
        return false;
    }
    worker_path().is_ok_and(|p| {
        p.is_file()
            && (!cfg!(target_os = "macos") || p.with_file_name("libtailsync_audio.dylib").is_file())
    })
}
pub fn status() -> Snapshot {
    let manager = manager()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    status_snapshot(&manager)
}
fn status_snapshot(manager: &Manager) -> Snapshot {
    manager
        .session
        .as_ref()
        .map(|s| s.snapshot.clone())
        .unwrap_or(Snapshot {
            available: available(),
            phase: "idle".into(),
            peer: None,
            role: None,
            session: None,
            volume: 1.,
            reason: manager.last_reason.clone(),
            stats: None,
        })
}
struct Lease {
    session: [u8; 16],
    stop: watch::Receiver<bool>,
    accept: watch::Receiver<bool>,
    commands: mpsc::Receiver<Input>,
}
impl Lease {
    fn reserve(session: [u8; 16], peer: String, role: Role, pending: bool) -> Result<Self> {
        ensure!(
            available(),
            "audio worker is unavailable in this installation"
        );
        ensure!(session != [0; 16], "invalid audio session");
        let mut manager = manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure!(
            manager.session.is_none(),
            "another audio session is already pending or active"
        );
        let (stop, stop_rx) = watch::channel(false);
        let (accept, accept_rx) = watch::channel(false);
        let (commands, commands_rx) = mpsc::channel(8);
        manager.last_reason = None;
        manager.session = Some(Session {
            report: Report::new(session, role, env!("CARGO_PKG_VERSION")),
            control_received: Instant::now(),
            control_tick: Instant::now(),
            health: None,
            health_received: None,
            requested_profile: PlaybackProfile::default(),
            active_profile: None,
            legacy_peer: false,
            snapshot: Snapshot {
                available: true,
                phase: if pending {
                    "awaiting_acceptance"
                } else {
                    "connecting"
                }
                .into(),
                peer: Some(peer),
                role: Some(role),
                session: Some(session),
                volume: 1.,
                reason: None,
                stats: None,
            },
            stop,
            accept,
            commands,
        });
        crate::api::bump_runtime_revision();
        if let (Some(store), Some(s)) = (report_store(), manager.session.as_ref()) {
            store.submit(s.report.clone());
        }
        Ok(Self {
            session,
            stop: stop_rx,
            accept: accept_rx,
            commands: commands_rx,
        })
    }
    fn set_profile(&self, profile: PlaybackProfile, legacy_peer: bool) -> Result<()> {
        profile.validate()?;
        let mut state = manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session = state
            .session
            .as_mut()
            .filter(|s| s.snapshot.session == Some(self.session))
            .context("audio session changed")?;
        session.requested_profile = profile;
        session.report.profile = profile;
        session.legacy_peer = legacy_peer;
        crate::api::bump_runtime_revision();
        Ok(())
    }
    fn profile(&self) -> Result<PlaybackProfile> {
        manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session
            .as_ref()
            .filter(|s| s.snapshot.session == Some(self.session))
            .map(|s| s.requested_profile)
            .context("audio session changed")
    }
    fn initial_volume(&self) -> Result<f32> {
        manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session
            .as_ref()
            .filter(|s| s.snapshot.session == Some(self.session))
            .map(|s| s.snapshot.volume)
            .context("audio session changed")
    }
    fn activate(&self, profile: PlaybackProfile) -> Result<()> {
        ensure!(
            profile == self.profile()?,
            "worker activated a different audio profile; update the complete app bundle"
        );
        let mut state = manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session = state
            .session
            .as_mut()
            .filter(|s| s.snapshot.session == Some(self.session))
            .context("audio session changed")?;
        session.active_profile = Some(profile);
        session.snapshot.phase = "active".into();
        crate::api::bump_runtime_revision();
        Ok(())
    }
    fn update(&self, f: impl FnOnce(&mut Snapshot)) {
        let mut manager = manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(s) = manager
            .session
            .as_mut()
            .filter(|s| s.snapshot.session == Some(self.session))
        {
            f(&mut s.snapshot);
            crate::api::bump_runtime_revision();
        }
    }
    fn finish(&self, reason: String) {
        let mut manager = manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if manager
            .session
            .as_ref()
            .is_some_and(|s| s.snapshot.session == Some(self.session))
        {
            if let Some(s) = manager.session.as_mut() {
                s.report.phase = s.snapshot.phase.clone();
                let cause = incident::cause(&reason, "host", &s.report.correlation_id);
                s.report.end(cause);
                if let Some(store) = report_store() {
                    store.submit(s.report.clone());
                }
            }
            manager.last_reason = Some(reason);
            manager.session = None;
            crate::api::bump_runtime_revision();
        }
    }
    fn report_context(&self, route: &AudioRoute, purpose: Purpose) {
        self.with_report(|s| {
            s.report.route = route.interface.clone();
            s.report.purpose = if purpose == Purpose::Audio {
                "audio"
            } else {
                "network_probe"
            }
            .into();
        });
    }
    fn with_report(&self, f: impl FnOnce(&mut Session)) {
        let mut m = manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(s) = m
            .session
            .as_mut()
            .filter(|s| s.snapshot.session == Some(self.session))
        {
            f(s);
        }
    }
    fn observe_failure(&self, raw: &str, source: &str) {
        self.with_report(|s| {
            let c = incident::cause(raw, source, &s.report.correlation_id);
            s.report.observe(c);
            if let Some(store) = report_store() {
                store.submit(s.report.clone());
            }
        });
    }
    fn connection_setup(&self, setup: Option<tailsync_audio::media::ConnectionSetup>) {
        if let Some(setup) = setup {
            self.with_report(|s| s.report.connection_setup = Some(setup));
        }
    }
    fn observe_cause(&self, c: Cause) {
        self.with_report(|s| {
            s.report.observe(c);
            if let Some(store) = report_store() {
                store.submit(s.report.clone());
            }
        });
    }
    fn first_cause(&self) -> Option<Cause> {
        manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session
            .as_ref()
            .filter(|s| s.snapshot.session == Some(self.session))
            .and_then(|s| s.report.first_cause.clone())
    }
    fn stats(
        &self,
        stats: tailsync_audio::jitter::Stats,
        mut health: Option<Health>,
        route_events: Option<Box<RouteTrace>>,
    ) {
        self.with_report(|s| {
            if let Some(h) = &mut health {
                if h.transport == "lan" && s.report.route == "tailscale" {
                    h.transport = "tailscale".into();
                }
                h.sanitize();
            }
            s.snapshot.stats = Some(stats.clone());
            s.health = health.clone();
            s.health_received = Some(Instant::now());
            s.report.phase = s.snapshot.phase.clone();
            s.report.sample(Sample {
                at_ms: incident::unix_ms(),
                phase: s.snapshot.phase.clone(),
                control_rx_age_ms: Some(s.control_received.elapsed().as_millis() as u64),
                control_tick_gap_ms: Some(s.control_tick.elapsed().as_millis() as u64),
                stats: Some(stats),
                health,
            });
            let route_changed =
                route_events.is_some_and(|trace| s.report.update_route_events(*trace));
            if let Some(store) = report_store() {
                if route_changed || s.report.samples_total % 5 == 0 {
                    store.submit(s.report.clone());
                } else {
                    store.remember(s.report.clone());
                }
            }
            crate::api::bump_runtime_revision();
        });
    }
    fn worker_exited(&self, code: Option<i32>, forced: bool) {
        self.with_report(|s| {
            s.report.worker_exit_code = code;
            s.report.worker_forced_shutdown = forced;
        });
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        self.finish("audio session ended".into());
    }
}
fn matches_session(actual: Option<&Session>, expected: [u8; 16]) -> bool {
    actual.is_some_and(|s| s.snapshot.session == Some(expected))
}
pub fn revoke_peer(hostname: &str) {
    let mut manager = manager()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    manager
        .networks
        .retain(|entry| entry.snapshot.hostname != hostname);
    if let Some(session) = manager
        .session
        .as_ref()
        .filter(|s| s.snapshot.peer.as_deref() == Some(hostname))
    {
        session.stop.send_replace(true);
    }
}
pub fn stop(session: [u8; 16]) -> Result<()> {
    let mut manager = manager()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure!(
        matches_session(manager.session.as_ref(), session),
        "audio session changed"
    );
    if let Some(s) = manager.session.as_mut() {
        s.snapshot.phase = "stopping".into();
        s.stop.send_replace(true);
    }
    Ok(())
}
#[cfg(test)]
pub fn accept(session: [u8; 16]) -> Result<()> {
    accept_with_volume(session, None)
}
fn accept_with_volume(session: [u8; 16], initial_volume: Option<f32>) -> Result<()> {
    if let Some(value) = initial_volume {
        ensure!(
            value.is_finite() && (0.0..=1.0).contains(&value),
            "invalid initial audio volume"
        );
    }
    let mut manager = manager()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure!(
        matches_session(manager.session.as_ref(), session),
        "audio session changed"
    );
    let s = manager.session.as_mut().unwrap();
    ensure!(
        s.snapshot.phase == "awaiting_acceptance",
        "audio request no longer pending"
    );
    if let Some(value) = initial_volume {
        s.snapshot.volume = value;
    }
    s.accept.send_replace(true);
    Ok(())
}
pub fn volume(session: [u8; 16], value: f32) -> Result<()> {
    ensure!(
        value.is_finite() && (0.0..=1.0).contains(&value),
        "invalid audio volume"
    );
    let mut manager = manager()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    ensure!(
        matches_session(manager.session.as_ref(), session),
        "audio session changed"
    );
    let s = manager.session.as_mut().unwrap();
    ensure!(
        s.snapshot.role == Some(Role::Receive),
        "volume belongs to the receiving device"
    );
    s.commands
        .try_send(Input::Volume { value })
        .map_err(|_| anyhow!("audio volume command busy"))?;
    s.snapshot.volume = value;
    Ok(())
}
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Control {
    Offer {
        session: [u8; 16],
        endpoint: MediaPeer,
        purpose: Purpose,
        format: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<PlaybackProfile>,
    },
    Accepted {
        session: [u8; 16],
        endpoint: MediaPeer,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        profile: Option<PlaybackProfile>,
    },
    Quality {
        session: [u8; 16],
        report: QualityReport,
    },
    Approved {
        session: [u8; 16],
    },
    KeepAlive {
        session: [u8; 16],
    },
    Stop {
        session: [u8; 16],
    },
}
fn outgoing_profile(
    profile: PlaybackProfile,
    peer_supports: bool,
) -> Result<Option<PlaybackProfile>> {
    profile.validate()?;
    ensure!(peer_supports || profile.mode==Mode::Compatibility,"Both apps must be updated for this audio mode; explicitly select compatibility baseline for an older peer");
    Ok(peer_supports.then_some(profile))
}
fn incoming_profile(
    profile: Option<PlaybackProfile>,
    peer_supports: bool,
) -> Result<PlaybackProfile> {
    if let Some(profile) = profile {
        ensure!(peer_supports, "audio profile was not negotiated");
        profile.validate()?;
        Ok(profile)
    } else {
        Ok(PlaybackProfile::default())
    }
}
fn accepted_profile(
    requested: Option<PlaybackProfile>,
    accepted: Option<PlaybackProfile>,
) -> Result<PlaybackProfile> {
    ensure!(
        requested == accepted,
        "audio acceptance profile mismatch; no fallback was applied"
    );
    let profile = accepted.unwrap_or_default();
    profile.validate()?;
    Ok(profile)
}
async fn write_control(stream: &mut SecureConnection, message: &Control) -> Result<()> {
    let frame = Frame::try_new(Command::AudioControl, 0, 0, serde_json::to_vec(message)?)?;
    tokio::time::timeout(Duration::from_millis(500), stream.write_frame(&frame))
        .await?
        .map_err(|e| anyhow!(e.to_string()))
}
fn decode_control(frame: &Frame) -> Result<Control> {
    if frame.command == Command::PeerError {
        bail!("{}", String::from_utf8_lossy(&frame.payload));
    }
    ensure!(
        frame.command == Command::AudioControl,
        "unsupported audio control response"
    );
    Ok(serde_json::from_slice(&frame.payload)?)
}
#[derive(Debug)]
struct RemoteAudioFailure(Cause);
impl std::fmt::Display for RemoteAudioFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "remote audio failure: {}", self.0.code)
    }
}
impl std::error::Error for RemoteAudioFailure {}
fn session_control(lease: &Lease, frame: &Frame) -> Result<Control> {
    if frame.command == Command::PeerError {
        if let Ok(mut c) = serde_json::from_slice::<Cause>(&frame.payload) {
            // Never trust arbitrary peer descriptions as exportable user text.
            let report_id = c.peer_report_id.take().filter(|id| {
                id.len() <= 48
                    && id.bytes().all(|b| {
                        b.is_ascii_hexdigit()
                            || b == b'-'
                            || b == b's'
                            || b == b'e'
                            || b == b'n'
                            || b == b'd'
                            || b == b'r'
                            || b == b'c'
                            || b == b'i'
                            || b == b'v'
                    })
            });
            let mut safe = incident::cause(&c.code, "remote", "");
            // Keep only a finite code mapping, never accept peer-provided prose.
            safe.code = match c.code.as_str() {
                "heartbeat_timeout"
                | "route_changed"
                | "capture_unavailable"
                | "device_failure"
                | "component_mismatch"
                | "authorization_revoked"
                | "qualification_failed"
                | "request_expired"
                | "scheduling_interrupted"
                | "media_timeout"
                | "media_version_mismatch"
                | "media_transport_error"
                | "media_peer_transport_close"
                | "media_peer_close"
                | "media_reset"
                | "media_local_close"
                | "media_cids_exhausted"
                | "worker_unavailable"
                | "connection_ended"
                | "unclassified" => c.code,
                _ => "unclassified".into(),
            };
            safe.summary =
                "The peer reported an audio failure; attach both correlation-matched reports"
                    .into();
            safe.peer_report_id = report_id;
            lease.observe_cause(safe.clone());
            return Err(RemoteAudioFailure(safe).into());
        }
        lease.observe_failure(&String::from_utf8_lossy(&frame.payload), "remote");
    }
    decode_control(frame)
}
async fn record_and_notify_failure(
    lease: &Lease,
    stream: &mut SecureConnection,
    error: &anyhow::Error,
) {
    if let Some(remote) = error.downcast_ref::<RemoteAudioFailure>() {
        lease.observe_cause(remote.0.clone());
        return;
    }
    lease.observe_failure(&error.to_string(), "host");
    if let Some(mut c) = lease.first_cause() {
        c.peer_report_id = Some(format!(
            "{}-{}",
            lease
                .session
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>(),
            if status().role == Some(Role::Send) {
                "send"
            } else {
                "receive"
            }
        ));
        if let Ok(text) = serde_json::to_string(&c) {
            let _ = tokio::time::timeout(
                Duration::from_millis(300),
                secure::write_error(stream, &text),
            )
            .await;
        }
    }
}
struct Worker {
    role: Role,
    forced_shutdown: bool,
    child: Child,
    input: ChildStdin,
    output: tailsync_audio::ipc::JsonLines<ChildStdout>,
}
impl Worker {
    async fn spawn(path: MediaPath, role: Role) -> Result<(Self, MediaPeer)> {
        let executable = worker_path()?;
        let mut command = tokio::process::Command::new(&executable);
        command
            .current_dir(executable.parent().context("worker directory")?)
            .env_remove("TAILSYNC_API_TOKEN")
            .env_remove("TAILSYNC_WPF_SESSION_TOKEN")
            .env_remove("http_proxy")
            .env_remove("https_proxy")
            .env_remove("all_proxy")
            .env_remove("HTTP_PROXY")
            .env_remove("HTTPS_PROXY")
            .env_remove("ALL_PROXY")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x08000000);
        let mut child = command.spawn().context("start bundled audio worker")?;
        let input = child.stdin.take().context("worker stdin")?;
        let output =
            tailsync_audio::ipc::JsonLines::new(child.stdout.take().context("worker stdout")?);
        let mut worker = Self {
            role,
            forced_shutdown: false,
            child,
            input,
            output,
        };
        worker.send(&Input::Prepare { path, role }).await?;
        match tokio::time::timeout(Duration::from_secs(15), worker.read())
            .await
            .map_err(|_| anyhow!("media endpoint preparation timed out"))??
        {
            Output::Prepared {
                endpoint,
                protocol,
                profile_version,
            } => {
                ensure!(
                    protocol == WORKER_PROTOCOL && profile_version == PROFILE_VERSION,
                    "audio worker protocol/profile mismatch; update the complete app bundle"
                );
                endpoint.validate()?;
                Ok((worker, endpoint))
            }
            Output::Stopped { reason, .. } => bail!("{reason}"),
            _ => bail!("audio worker protocol mismatch; update the complete app bundle"),
        }
    }
    async fn send(&mut self, message: &Input) -> Result<()> {
        let mut data = serde_json::to_vec(message)?;
        data.push(b'\n');
        self.input.write_all(&data).await?;
        self.input.flush().await?;
        Ok(())
    }
    async fn read(&mut self) -> Result<Output> {
        self.output.read().await
    }

    async fn authorize(
        &mut self,
        session: [u8; 16],
        remote: MediaPeer,
        purpose: Purpose,
        profile: PlaybackProfile,
        initial_volume: f32,
        fast_start: bool,
    ) -> Result<()> {
        // Preparation may overlap the user's decision. Read the output choice
        // only after acceptance so changes made in the request window apply.
        if self.role == Role::Receive {
            let uid = manager()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .output_device_uid
                .clone();
            if let Some(uid) = uid {
                self.send(&Input::SelectOutput { uid }).await?;
                ensure!(
                    matches!(
                        tokio::time::timeout(Duration::from_secs(2), self.read()).await??,
                        Output::OutputSelected
                    ),
                    "update the complete app bundle for audio output selection"
                );
            }
        }
        self.send(&Input::Authorize {
            session,
            remote,
            purpose,
            profile,
            initial_volume,
            fast_start,
        })
        .await?;
        match tokio::time::timeout(Duration::from_secs(3), self.read()).await?? {
            Output::Configured => Ok(()),
            Output::Stopped { reason, .. } => bail!("{reason}"),
            _ => bail!("audio worker configuration failed"),
        }
    }
    async fn shutdown(&mut self) {
        let _ = tokio::time::timeout(Duration::from_millis(200), self.send(&Input::Stop)).await;
        if tokio::time::timeout(Duration::from_secs(1), self.child.wait())
            .await
            .is_err()
        {
            self.forced_shutdown = true;
            let _ = self.child.kill().await;
        }
    }
}
fn check_authorized(
    settings: &Settings,
    hostname: &str,
    key: &[u8],
    source: &InboundSource,
) -> Result<()> {
    ensure!(
        peer_is_allowed(settings, hostname, key, source),
        "audio peer authorization revoked or connection mode changed"
    );
    Ok(())
}
fn check_active_control_heartbeat(age: Duration, media_age: Option<Duration>) -> Result<()> {
    let limit = if media_age.is_some_and(|age| age < Duration::from_secs(2)) {
        Duration::from_secs(6)
    } else {
        Duration::from_secs(3)
    };
    ensure!(age < limit, "audio control heartbeat lost");
    Ok(())
}
async fn monitor(
    stream: &mut SecureConnection,
    worker: &mut Worker,
    lease: &mut Lease,
    settings: Arc<tokio::sync::Mutex<Settings>>,
    hostname: &str,
    key: &[u8],
    source: &InboundSource,
) -> Result<()> {
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last = std::time::Instant::now();
    let mut last_tick = std::time::Instant::now();
    let mut last_media: Option<Instant> = None;
    loop {
        tokio::select! {
            _=lease.stop.changed()=>{let _=write_control(stream,&Control::Stop{session:lease.session}).await;return Ok(());},
            message=lease.commands.recv()=>if let Some(message)=message{worker.send(&message).await?;},
            event=worker.read()=>match event?{Output::Active{profile}=>lease.activate(profile)?,Output::Stats{stats,health,route_events}=>{
                last_media = health.as_ref().filter(|h| h.tx_sequence.is_some() || h.rx_sequence.is_some())
                    .and_then(|h| Instant::now().checked_sub(Duration::from_millis(h.last_media_age_ms)));
                lease.stats(stats,health,route_events);
            },Output::Stopped{reason,setup,route_events}=>{
                lease.connection_setup(setup);
                lease.with_report(|session|{session.report.update_route_events(route_events);});
                lease.observe_failure(&reason,"worker");
                bail!("{reason}")
            },_=>bail!("unexpected audio worker response")},
            frame=stream.read_frame()=>match session_control(lease,&frame.map_err(|e|anyhow!(e.to_string()))?)?{
                Control::KeepAlive{session}if session==lease.session=>{last=std::time::Instant::now();lease.with_report(|s|s.control_received=Instant::now());},Control::Stop{session}if session==lease.session=>return Ok(()),_=>bail!("invalid audio session control"),
            },
            _=timer.tick()=>{
                check_active_control_heartbeat(last.elapsed(), last_media.map(|at| at.elapsed()))?;
                ensure!(last_tick.elapsed()<Duration::from_secs(3),"computer slept or audio interrupted");last_tick=std::time::Instant::now();
                lease.with_report(|s|s.control_tick=Instant::now());
                check_authorized(&*settings.lock().await,hostname,key,source)?;
                write_control(stream,&Control::KeepAlive{session:lease.session}).await?;worker.send(&Input::KeepAlive).await?;
            }
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioRoute {
    pub interface: String,
    pub address: String,
}
impl AudioRoute {
    fn new(interface: &str, address: &str) -> Result<Self> {
        let address = if interface == "iroh" {
            tailsync_core::iroh_transport::canonical_endpoint_id(
                address.strip_prefix("iroh:").unwrap_or(address),
            )
            .map_err(anyhow::Error::msg)?
        } else {
            address.parse::<Ipv4Addr>()?.to_string()
        };
        ensure!(
            matches!(interface, "lan" | "tailscale" | "iroh"),
            "unsupported audio connection type"
        );
        Ok(Self {
            interface: interface.into(),
            address,
        })
    }
    fn source(&self) -> Result<InboundSource> {
        Ok(if self.interface == "iroh" {
            InboundSource::Iroh(self.address.clone())
        } else {
            InboundSource::Tcp(SocketAddr::new(
                self.address.parse::<Ipv4Addr>()?.into(),
                crate::network::TCP_PORT,
            ))
        })
    }
    fn path(&self) -> Result<MediaPath> {
        MediaPath::select(&self.interface, &self.address)
    }
}
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkInvalidation {
    TimeExpired,
    NetworkChanged,
    SessionEnded,
}
#[derive(Clone, Debug, Serialize)]
pub struct NetworkAssessment {
    pub measured_at_ms: u64,
    pub profile: PlaybackProfile,
    pub admission_version: u8,
    pub late_budget_ms: u16,
    pub late_percent: Option<f64>,
    pub reverse_late_percent: Option<f64>,
    pub hostname: String,
    pub interface: String,
    pub address: String,
    pub phase: String,
    pub reason: Option<String>,
    pub report: Option<QualityReport>,
    pub reverse_report: Option<QualityReport>,
    pub issues: Vec<QualityIssue>,
    pub transport: String,
    pub valid_for_seconds: u64,
    pub invalidation: Option<NetworkInvalidation>,
}
struct NetworkEntry {
    snapshot: NetworkAssessment,
    key: Vec<u8>,
    environment: String,
    created: Instant,
    session: [u8; 16],
}
const NETWORK_RESULT_LIFETIME: Duration = Duration::from_secs(30);
fn network_snapshot(
    entry: &NetworkEntry,
    environment: Option<&str>,
    now: Instant,
) -> NetworkAssessment {
    let mut snapshot = entry.snapshot.clone();
    if snapshot.phase == "ready" {
        let remaining =
            NETWORK_RESULT_LIFETIME.saturating_sub(now.saturating_duration_since(entry.created));
        let invalidation = if remaining.is_zero() {
            Some(NetworkInvalidation::TimeExpired)
        } else if environment != Some(entry.environment.as_str()) {
            Some(NetworkInvalidation::NetworkChanged)
        } else {
            None
        };
        if invalidation.is_some() {
            snapshot.phase = "expired".into();
            snapshot.valid_for_seconds = 0;
            snapshot.invalidation = invalidation;
        } else {
            snapshot.valid_for_seconds = remaining.as_secs().max(1);
        }
    }
    snapshot
}
struct NetworkBinding<'a> {
    profile: PlaybackProfile,
    hostname: &'a str,
    route: &'a AudioRoute,
    key: &'a [u8],
    environment: &'a str,
    session: [u8; 16],
}
fn record_network(
    binding: NetworkBinding<'_>,
    local: Option<QualityReport>,
    remote: Option<QualityReport>,
    transport: &str,
    error: Option<String>,
) {
    let NetworkBinding {
        profile,
        hostname,
        route,
        key,
        environment,
        session,
    } = binding;
    let mut issues = Vec::new();
    for report in [&local, &remote].into_iter().flatten() {
        for issue in report.assess_for(&profile).issues {
            if !issues.contains(&issue) {
                issues.push(issue);
            }
        }
    }
    let passed = error.is_none() && local.is_some() && remote.is_some() && issues.is_empty();
    let label = if transport.starts_with("iroh:relay:") {
        "iroh_relay"
    } else if transport.starts_with("iroh:direct:") {
        "iroh_direct"
    } else {
        &route.interface
    };
    let snapshot = NetworkAssessment {
        measured_at_ms: incident::unix_ms(),
        profile,
        admission_version: 1,
        late_budget_ms: profile.network_wait_ms,
        late_percent: remote.as_ref().and_then(|r| r.late_percent_for(&profile)),
        reverse_late_percent: local.as_ref().and_then(|r| r.late_percent_for(&profile)),
        hostname: hostname.into(),
        interface: route.interface.clone(),
        address: route.address.clone(),
        phase: if passed {
            "ready"
        } else if local.is_some() && remote.is_some() {
            "rejected"
        } else {
            "unavailable"
        }
        .into(),
        reason: error,
        report: remote,
        reverse_report: local,
        issues,
        transport: label.into(),
        valid_for_seconds: if passed { 30 } else { 0 },
        invalidation: None,
    };
    let mut manager = manager()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    manager.networks.retain(|entry| {
        !(entry.snapshot.hostname == hostname
            && entry.snapshot.interface == route.interface
            && entry.snapshot.address == route.address
            && entry.snapshot.profile == profile)
    });
    if manager.networks.len() >= 64 {
        manager.networks.remove(0);
    }
    manager.networks.push(NetworkEntry {
        snapshot,
        key: key.to_vec(),
        environment: environment.into(),
        created: Instant::now(),
        session,
    });
    crate::api::bump_runtime_revision();
}
fn record_failure(
    profile: PlaybackProfile,
    hostname: &str,
    route: &AudioRoute,
    key: &[u8],
    session: [u8; 16],
    reason: String,
) {
    {
        let mut state = manager()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = state.networks.iter_mut().find(|entry| {
            entry.session == session
                && entry.snapshot.hostname == hostname
                && entry.key == key
                && entry.snapshot.interface == route.interface
                && entry.snapshot.address == route.address
        }) {
            if entry.snapshot.phase == "ready" {
                entry.snapshot.phase = "expired".into();
                entry.snapshot.valid_for_seconds = 0;
                entry.snapshot.invalidation = Some(NetworkInvalidation::SessionEnded);
            }
            entry.snapshot.reason = Some(reason);
            return;
        }
    }
    record_network(
        NetworkBinding {
            profile,
            hostname,
            route,
            key,
            environment: "",
            session,
        },
        None,
        None,
        "",
        Some(reason),
    );
}
fn status_value() -> Result<serde_json::Value> {
    let environment = environment_stamp().ok();
    let state = manager()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Keep phase, session identity and applied profile in one snapshot. A
    // concurrent stop/new request must not combine two session generations.
    let mut value = serde_json::to_value(status_snapshot(&state))?;
    let object = value.as_object_mut().unwrap();
    object.insert(
        "networks".into(),
        serde_json::to_value(
            state
                .networks
                .iter()
                .map(|entry| network_snapshot(entry, environment.as_deref(), Instant::now()))
                .collect::<Vec<_>>(),
        )?,
    );
    object.insert(
        "requested_profile".into(),
        serde_json::to_value(state.session.as_ref().map(|s| s.requested_profile))?,
    );
    object.insert(
        "active_profile".into(),
        serde_json::to_value(state.session.as_ref().and_then(|s| s.active_profile))?,
    );
    object.insert(
        "profile_compatibility".into(),
        state
            .session
            .as_ref()
            .map(|s| {
                if s.legacy_peer {
                    "legacy_baseline"
                } else {
                    "profile_v1"
                }
            })
            .map(serde_json::Value::from)
            .unwrap_or(serde_json::Value::Null),
    );
    object.insert("profiles_supported".into(), true.into());
    object.insert("diagnostics_supported".into(), true.into());
    object.insert(
        "diagnostics_storage_degraded".into(),
        report_store().is_none_or(Store::storage_degraded).into(),
    );
    if let Some(s) = state.session.as_ref() {
        object.insert("live_health".into(), serde_json::to_value(&s.health)?);
        object.insert(
            "live_health_age_ms".into(),
            s.health_received
                .map(|t| serde_json::json!(t.elapsed().as_millis() as u64))
                .unwrap_or(serde_json::Value::Null),
        );
    }
    object.insert(
        "output_selection_supported".into(),
        cfg!(any(target_os = "macos", target_os = "windows")).into(),
    );
    object.insert(
        "output_device_uid".into(),
        serde_json::to_value(&state.output_device_uid)?,
    );
    if let Some(session) = state.session.as_ref().and_then(|s| s.snapshot.session) {
        if let Some(entry) = state.networks.iter().find(|e| e.session == session) {
            object.insert(
                "active_interface".into(),
                entry.snapshot.interface.clone().into(),
            );
            object.insert(
                "active_address".into(),
                entry.snapshot.address.clone().into(),
            );
            object.insert(
                "active_transport".into(),
                entry.snapshot.transport.clone().into(),
            );
        }
    }
    Ok(value)
}
fn incoming_route(source: &InboundSource, endpoint: &MediaPeer) -> Result<AudioRoute> {
    endpoint.validate()?;
    match (source, endpoint) {
        (InboundSource::Tcp(tcp), MediaPeer::Direct { address, .. }) => {
            ensure!(
                tcp.ip() == address.ip(),
                "audio media address does not match authenticated peer"
            );
            let interface = source.interface().map_err(anyhow::Error::msg)?;
            AudioRoute::new(interface.as_str(), &source.address())
        }
        (InboundSource::Iroh(_), MediaPeer::Iroh { .. }) => {
            AudioRoute::new("iroh", &source.address())
        }
        _ => bail!("audio media and authenticated control routes do not match"),
    }
}
async fn open_control(
    route: &AudioRoute,
    path: &MediaPath,
    hostname: &str,
    key: &[u8],
    identity: &DeviceIdentity,
) -> Result<SecureConnection> {
    let io: Box<dyn secure::SessionIo> = if route.interface == "iroh" {
        let endpoint = crate::network::audio_control_iroh_endpoint()
            .await
            .map_err(anyhow::Error::msg)?;
        Box::new(
            tokio::time::timeout(Duration::from_secs(15), endpoint.connect(&route.address))
                .await
                .map_err(|_| anyhow!("Iroh control connection timed out"))?
                .map_err(anyhow::Error::msg)?,
        )
    } else {
        let MediaPath::Direct { path, .. } = path else {
            bail!("invalid direct audio path");
        };
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.bind(SocketAddr::new(path.local.into(), 0))?;
        Box::new(
            tokio::time::timeout(
                Duration::from_secs(5),
                socket.connect(SocketAddr::new(
                    path.remote.into(),
                    crate::network::TCP_PORT,
                )),
            )
            .await
            .map_err(|_| anyhow!("audio control connection timed out"))??,
        )
    };
    secure::set_audio_health(available());
    let local = secure::PeerIdentity {
        hostname: crate::network::lan::local_hostname(),
        tailscale_ip: String::new(),
        iroh_endpoint_id: if route.interface == "iroh" {
            crate::network::local_iroh_endpoint_id("auto")
        } else {
            None
        },
    };
    let stream = tokio::time::timeout(
        Duration::from_secs(5),
        secure::connect_with_capabilities(
            io,
            identity,
            local,
            hostname,
            key,
            secure::CapabilitySwitches::runtime_defaults(),
        ),
    )
    .await
    .map_err(|_| anyhow!("audio peer authentication timed out"))?
    .map_err(|e| anyhow!(e.to_string()))?;
    ensure!(
        stream.negotiated_capabilities().audio_quality_v1,
        "The peer needs the network-evaluation audio update"
    );
    Ok(stream)
}
struct SessionContext<'a> {
    settings: &'a Arc<tokio::sync::Mutex<Settings>>,
    hostname: &'a str,
    key: &'a [u8],
    source: &'a InboundSource,
    route: &'a AudioRoute,
    purpose: Purpose,
    path: &'a MediaPath,
    profile: PlaybackProfile,
}
async fn evaluate_media(
    stream: &mut SecureConnection,
    worker: &mut Worker,
    lease: &mut Lease,
    context: SessionContext<'_>,
) -> Result<()> {
    let SessionContext {
        settings,
        hostname,
        key,
        source,
        route,
        purpose,
        path,
        profile,
    } = context;
    lease.update(|snapshot| snapshot.phase = "evaluating_network".into());
    let mut local: Option<QualityReport> = None;
    let mut remote: Option<QualityReport> = None;
    let mut transport = String::new();
    let mut sent_report = false;
    let mut sent_approval = false;
    let mut peer_approved = false;
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut last_peer = Instant::now();
    let mut timer = tokio::time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _=lease.stop.changed()=>bail!("audio network evaluation cancelled"),
            message=lease.commands.recv()=>if let Some(message)=message{worker.send(&message).await?;},
            event=worker.read()=>match event?{Output::Measured{report,transport:observed,setup}=>{lease.connection_setup(setup);ensure!(local.is_none(),"duplicate network report");local=Some(report);transport=observed;},Output::Stopped{reason,setup,..}=>{lease.connection_setup(setup);lease.observe_failure(&reason,"worker");bail!("{reason}")},_=>bail!("unexpected worker event during network evaluation")},
            frame=stream.read_frame()=>{last_peer=Instant::now();match session_control(lease,&frame.map_err(|e|anyhow!(e.to_string()))?)?{
                Control::Quality{session,report}if session==lease.session=>{ensure!(remote.is_none(),"duplicate peer network report");remote=Some(report);},
                Control::Approved{session}if session==lease.session=>{ensure!(local.is_some()&&remote.is_some(),"premature network approval");peer_approved=true;},
                Control::KeepAlive{session}if session==lease.session=>{},Control::Stop{session}if session==lease.session=>bail!("peer stopped network evaluation"),_=>bail!("invalid network evaluation control"),
            }},
            _=timer.tick()=>{
                ensure!(Instant::now()<deadline,"audio network evaluation timed out");ensure!(last_peer.elapsed()<Duration::from_secs(3),"audio evaluation control heartbeat lost");
                check_authorized(&*settings.lock().await,hostname,key,source)?;
                worker.send(&Input::KeepAlive).await?;write_control(stream,&Control::KeepAlive{session:lease.session}).await?;
            }
        }
        if let Some(report) = &local {
            if !sent_report {
                write_control(
                    stream,
                    &Control::Quality {
                        session: lease.session,
                        report: report.clone(),
                    },
                )
                .await?;
                sent_report = true;
            }
        }
        if let (Some(local_report), Some(remote_report)) = (&local, &remote) {
            if !sent_approval {
                let expected = if purpose == Purpose::Audio
                    && stream.negotiated_capabilities().audio_fast_start_v1
                {
                    tailsync_audio::quality::ProbeKind::Fast.packets()
                } else {
                    tailsync_audio::quality::PROBE_PACKETS
                };
                ensure!(
                    local_report.expected == expected && remote_report.expected == expected,
                    "audio network probe policy mismatch"
                );
                record_network(
                    NetworkBinding {
                        profile,
                        hostname,
                        route,
                        key,
                        environment: path.environment(),
                        session: lease.session,
                    },
                    local.clone(),
                    remote.clone(),
                    &transport,
                    None,
                );
                ensure!(local_report.assess_for(&profile).passed&&remote_report.assess_for(&profile).passed,"Network does not meet audio requirements; inspect the connection's quality result");
                write_control(
                    stream,
                    &Control::Approved {
                        session: lease.session,
                    },
                )
                .await?;
                sent_approval = true;
            }
            if peer_approved {
                // Both hosts have consumed both reports before either endpoint
                // can close. Otherwise the faster probe can race peer reporting.
                if purpose == Purpose::Probe {
                    return Ok(());
                }
                while let Ok(message) = lease.commands.try_recv() {
                    worker.send(&message).await?;
                }
                worker
                    .send(&Input::Start {
                        session: lease.session,
                    })
                    .await?;
                lease.update(|snapshot| snapshot.phase = "connecting".into());
                return Ok(());
            }
        }
    }
}
pub async fn incoming(
    stream: &mut SecureConnection,
    first: Frame,
    source: InboundSource,
    hostname: String,
    key: Vec<u8>,
    settings: Arc<tokio::sync::Mutex<Settings>>,
) -> Result<()> {
    ensure!(
        stream.negotiated_capabilities().audio_quality_v1,
        "Update both apps to evaluate audio network quality"
    );
    let Control::Offer {
        session,
        endpoint,
        purpose,
        format,
        profile: offered_profile,
    } = decode_control(&first)?
    else {
        bail!("expected audio offer");
    };
    ensure!(format == "opus/48000/2/480", "unsupported audio format");
    let profile = incoming_profile(
        offered_profile,
        stream.negotiated_capabilities().audio_profiles_v1,
    )?;
    let route = incoming_route(&source, &endpoint)?;
    let path = route.path()?;
    let mut lease = Lease::reserve(
        session,
        hostname.clone(),
        Role::Receive,
        purpose == Purpose::Audio,
    )?;
    lease.set_profile(profile, offered_profile.is_none())?;
    lease.report_context(&route, purpose);
    if purpose == Purpose::Probe {
        lease.update(|snapshot| snapshot.phase = "evaluating_network".into());
    }
    let mut cancelled = lease.stop.clone();
    let work = async {
        check_authorized(&*settings.lock().await, &hostname, &key, &source)?;
        // Endpoint preparation is network-only: no native input/output opens
        // until acceptance, both quality reports and both approvals complete.
        let acceptance = async {
            if purpose == Purpose::Audio {
                tokio::select! {_=lease.accept.changed()=>{},_=lease.stop.changed()=>bail!("audio request declined"),_=tokio::time::sleep(Duration::from_secs(30))=>bail!("audio request expired"),_=stream.read_frame()=>bail!("sender cancelled audio request")};
                ensure!(
                    *lease.accept.borrow() && !*lease.stop.borrow(),
                    "audio request not accepted"
                );
            }
            Ok::<_, anyhow::Error>(())
        };
        let ((mut worker, local), ()) =
            tokio::try_join!(Worker::spawn(path.clone(), Role::Receive), acceptance)?;
        check_authorized(&*settings.lock().await, &hostname, &key, &source)?;
        lease.update(|snapshot| snapshot.phase = "evaluating_network".into());
        lease.with_report(|s| s.report.worker_protocol = Some(WORKER_PROTOCOL));
        let result = async {
            worker
                .authorize(
                    session,
                    endpoint,
                    purpose,
                    profile,
                    lease.initial_volume()?,
                    stream.negotiated_capabilities().audio_fast_start_v1
                        && purpose == Purpose::Audio,
                )
                .await?;
            write_control(
                stream,
                &Control::Accepted {
                    session,
                    endpoint: local,
                    profile: offered_profile,
                },
            )
            .await?;
            evaluate_media(
                stream,
                &mut worker,
                &mut lease,
                SessionContext {
                    settings: &settings,
                    hostname: &hostname,
                    key: &key,
                    source: &source,
                    route: &route,
                    purpose,
                    path: &path,
                    profile,
                },
            )
            .await?;
            if purpose == Purpose::Audio {
                monitor(
                    stream,
                    &mut worker,
                    &mut lease,
                    settings.clone(),
                    &hostname,
                    &key,
                    &source,
                )
                .await?;
            }
            Ok::<_, anyhow::Error>(())
        }
        .await;
        if let Err(error) = &result {
            record_and_notify_failure(&lease, stream, error).await;
        }
        worker.shutdown().await;
        lease.worker_exited(
            worker
                .child
                .try_wait()
                .ok()
                .flatten()
                .and_then(|s| s.code()),
            worker.forced_shutdown,
        );
        result
    };
    let result = {
        tokio::pin!(work);
        tokio::select! {
            result=&mut work=>result,
            _=cancelled.changed()=>{
                // Once active, monitor owns the ordered Stop -> worker shutdown path.
                // Cancelling that future races away Stop and leaves the peer with EOF.
                let active=manager().lock().unwrap_or_else(std::sync::PoisonError::into_inner).session.as_ref().is_some_and(|s|s.snapshot.session==Some(session)&&s.active_profile.is_some());
                if active {work.await} else {Err(anyhow!("audio session cancelled"))}
            }
        }
    };
    if let Err(error) = &result {
        record_failure(profile, &hostname, &route, &key, session, error.to_string());
    }
    lease.finish(
        result
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                if purpose == Purpose::Probe {
                    "Network evaluation passed"
                } else {
                    "stopped"
                }
                .into()
            }),
    );
    result
}
async fn begin(
    hostname: String,
    route: AudioRoute,
    purpose: Purpose,
    profile: PlaybackProfile,
    identity: Arc<DeviceIdentity>,
    settings: Arc<tokio::sync::Mutex<Settings>>,
) -> Result<Snapshot> {
    let session = rand::random();
    let setup = async {
        let source = route.source()?;
        let path = route.path()?;
        let key = {
            let settings = settings.lock().await;
            let key = secure::decode_trusted_key(
                settings
                    .trusted_peer_keys
                    .get(&hostname)
                    .context("audio peer is not paired")?,
            )
            .map_err(|e| anyhow!(e.to_string()))?;
            check_authorized(&settings, &hostname, &key, &source)?;
            key
        };
        // Every accepted audio session measures both directions on its own media
        // connection before Start. Cached checks are informational, never a prerequisite.
        profile.validate()?;
        let lease = Lease::reserve(session, hostname.clone(), Role::Send, false)?;
        Ok::<_, anyhow::Error>((source, path, key, lease))
    }
    .await;
    let (source, path, key, mut lease) = match setup {
        Ok(value) => value,
        Err(error) => {
            let mut report = Report::new(session, Role::Send, env!("CARGO_PKG_VERSION"));
            report.route = route.interface.clone();
            if profile.validate().is_ok() {
                report.profile = profile;
            }
            report.purpose = if purpose == Purpose::Audio {
                "audio"
            } else {
                "network_probe"
            }
            .into();
            report.phase = "start_failed".into();
            report.end(incident::cause(
                &error.to_string(),
                "host",
                &report.correlation_id,
            ));
            if let Some(store) = report_store() {
                store.submit(report);
            }
            return Err(error);
        }
    };
    lease.set_profile(profile, false)?;
    lease.report_context(&route, purpose);
    if purpose == Purpose::Probe {
        lease.update(|snapshot| snapshot.phase = "evaluating_network".into());
    }
    tokio::spawn(async move {
        let mut cancelled = lease.stop.clone();
        let work = async {
            let mut stream = open_control(&route, &path, &hostname, &key, &identity).await?;
            let offered_profile =
                outgoing_profile(profile, stream.negotiated_capabilities().audio_profiles_v1)?;
            lease.set_profile(profile, offered_profile.is_none())?;
            let (mut worker, endpoint) = Worker::spawn(path.clone(), Role::Send).await?;
            lease.with_report(|s| s.report.worker_protocol = Some(WORKER_PROTOCOL));
            let result = async {
                write_control(
                    &mut stream,
                    &Control::Offer {
                        session,
                        endpoint,
                        purpose,
                        format: "opus/48000/2/480".into(),
                        profile: offered_profile,
                    },
                )
                .await?;
                if purpose == Purpose::Audio {
                    lease.update(|snapshot| snapshot.phase = "awaiting_remote_acceptance".into());
                }
                let frame = tokio::time::timeout(
                    Duration::from_secs(if purpose == Purpose::Audio { 45 } else { 20 }),
                    stream.read_frame(),
                )
                .await
                .map_err(|_| anyhow!("audio peer acceptance timed out"))?
                .map_err(|e| anyhow!(e.to_string()))?;
                let Control::Accepted {
                    session: accepted,
                    endpoint,
                    profile: confirmed_profile,
                } = decode_control(&frame)?
                else {
                    bail!("audio request rejected");
                };
                ensure!(accepted == session, "audio acceptance generation mismatch");
                ensure!(
                    accepted_profile(offered_profile, confirmed_profile)? == profile,
                    "audio profile changed during acceptance"
                );
                let _ = incoming_route(&source, &endpoint)?;
                check_authorized(&*settings.lock().await, &hostname, &key, &source)?;
                worker
                    .authorize(
                        session,
                        endpoint,
                        purpose,
                        profile,
                        1.,
                        stream.negotiated_capabilities().audio_fast_start_v1
                            && purpose == Purpose::Audio,
                    )
                    .await?;
                evaluate_media(
                    &mut stream,
                    &mut worker,
                    &mut lease,
                    SessionContext {
                        settings: &settings,
                        hostname: &hostname,
                        key: &key,
                        source: &source,
                        route: &route,
                        purpose,
                        path: &path,
                        profile,
                    },
                )
                .await?;
                if purpose == Purpose::Audio {
                    monitor(
                        &mut stream,
                        &mut worker,
                        &mut lease,
                        settings.clone(),
                        &hostname,
                        &key,
                        &source,
                    )
                    .await?;
                }
                Ok::<_, anyhow::Error>(())
            }
            .await;
            if let Err(error) = &result {
                record_and_notify_failure(&lease, &mut stream, error).await;
            }
            worker.shutdown().await;
            lease.worker_exited(
                worker
                    .child
                    .try_wait()
                    .ok()
                    .flatten()
                    .and_then(|s| s.code()),
                worker.forced_shutdown,
            );
            result
        };
        let result = {
            tokio::pin!(work);
            tokio::select! {
                result=&mut work=>result,
                _=cancelled.changed()=>{
                    // Once active, monitor owns the ordered Stop -> worker shutdown path.
                    // Cancelling that future races away Stop and leaves the peer with EOF.
                    let active=manager().lock().unwrap_or_else(std::sync::PoisonError::into_inner).session.as_ref().is_some_and(|s|s.snapshot.session==Some(session)&&s.active_profile.is_some());
                    if active {work.await} else {Err(anyhow!("audio session cancelled"))}
                }
            }
        };
        if let Err(error) = &result {
            record_failure(profile, &hostname, &route, &key, session, error.to_string());
        }
        lease.finish(
            result
                .err()
                .map(|e: anyhow::Error| e.to_string())
                .unwrap_or_else(|| {
                    if purpose == Purpose::Probe {
                        "Network evaluation passed"
                    } else {
                        "stopped"
                    }
                    .into()
                }),
        );
    });
    Ok(status())
}

/// Shared entry for the authenticated local socket and the WPF named pipe.
pub async fn dispatch(
    command: &str,
    args: serde_json::Value,
    identity: Arc<DeviceIdentity>,
    settings: Arc<tokio::sync::Mutex<Settings>>,
) -> Result<serde_json::Value> {
    let allowed_interfaces = {
        let settings = settings.lock().await;
        let mode = tailsync_core::peer::types::ConnectionMode::parse(&settings.connection_mode);
        [
            tailsync_core::peer::types::ConnectionInterface::Lan,
            tailsync_core::peer::types::ConnectionInterface::Tailscale,
            tailsync_core::peer::types::ConnectionInterface::Iroh,
        ]
        .into_iter()
        .filter(|interface| mode.is_some_and(|mode| mode.allows(*interface)))
        .map(|interface| interface.as_str())
        .collect::<Vec<_>>()
    };
    let session = || -> Result<[u8; 16]> {
        Ok(serde_json::from_value(
            args.get("session")
                .cloned()
                .context("audio session required")?,
        )?)
    };
    match command {
        "audio_reports" => {
            let store = report_store().context("Audio report storage is unavailable")?;
            let reports = tokio::task::spawn_blocking(move || {
                store.reports().iter().map(Entry::from).collect::<Vec<_>>()
            })
            .await?;
            return Ok(
                serde_json::json!({"reports":reports,"storage_degraded":store.storage_degraded()}),
            );
        }
        "audio_export_report" => {
            let id = args
                .get("report_id")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            let store = report_store().context("Audio report storage is unavailable")?;
            return tokio::task::spawn_blocking(move||{let report=store.export(id.as_deref())?;Ok(serde_json::json!({"report_id":report.report_id,"filename":format!("TailSync-audio-{}.md",report.report_id),"markdown":report.markdown()?}))}).await?;
        }
        "audio_status" => {}
        "audio_start" | "audio_evaluate" => {
            let hostname = args
                .get("hostname")
                .and_then(|v| v.as_str())
                .context("audio hostname required")?
                .to_string();
            let address = args
                .get("address")
                .and_then(|v| v.as_str())
                .context("audio route address required")?;
            let interface = args
                .get("interface")
                .and_then(|v| v.as_str())
                .unwrap_or("lan");
            begin(
                hostname,
                AudioRoute::new(interface, address)?,
                if command == "audio_evaluate" {
                    Purpose::Probe
                } else {
                    Purpose::Audio
                },
                PlaybackProfile::for_mode(serde_json::from_value(
                    args.get("mode")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!("compatibility")),
                )?),
                identity,
                settings,
            )
            .await?;
        }
        "audio_accept" => {
            let initial_volume = args
                .get("volume")
                .and_then(|v| v.as_f64())
                .context("initial receive volume required; update the complete app bundle")?
                as f32;
            accept_with_volume(session()?, Some(initial_volume))?;
        }
        "audio_stop" => stop(session()?)?,
        "audio_volume" => volume(
            session()?,
            args.get("volume")
                .and_then(|v| v.as_f64())
                .context("audio volume required")? as f32,
        )?,
        "audio_output" => {
            ensure!(
                cfg!(any(target_os = "macos", target_os = "windows")),
                "custom output selection is unavailable on this platform"
            );
            let uid = match args.get("uid") {
                Some(serde_json::Value::String(s)) => {
                    ensure!(
                        !s.is_empty() && s.len() <= 512 && !s.contains('\0'),
                        "invalid audio output device UID"
                    );
                    Some(s.clone())
                }
                Some(serde_json::Value::Null) => None,
                _ => bail!("audio output UID or null required"),
            };
            let mut state = manager()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ensure!(
                state
                    .session
                    .as_ref()
                    .is_none_or(|s| s.snapshot.phase == "awaiting_acceptance"),
                "stop audio before changing the output device"
            );
            state.output_device_uid = uid;
        }
        _ => bail!("unsupported audio command"),
    }
    let mut value = status_value()?;
    value.as_object_mut().unwrap().insert(
        "allowed_interfaces".into(),
        serde_json::to_value(allowed_interfaces)?,
    );
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_control_requires_recent_media_and_has_a_hard_deadline() {
        let gap = Duration::from_millis(3859);
        assert!(check_active_control_heartbeat(gap, Some(Duration::from_millis(20))).is_ok());
        assert!(check_active_control_heartbeat(gap, None).is_err());
        assert!(check_active_control_heartbeat(gap, Some(Duration::from_secs(2))).is_err());
        assert!(
            check_active_control_heartbeat(Duration::from_secs(6), Some(Duration::ZERO)).is_err()
        );
    }
    use base64::Engine;
    /// Compile the host with its real feature graph (including mdns-sd), then
    /// exercise IPC Prepare against the independently compiled bundled worker.
    #[tokio::test]
    #[ignore = "requires TAILSYNC_AUDIO_TEST_WORKER and TAILSYNC_AUDIO_TEST_PEER"]
    async fn bundled_worker_accepts_host_interface_environment() {
        let peer = std::env::var("TAILSYNC_AUDIO_TEST_PEER").unwrap();
        let path = MediaPath::select("lan", &peer).unwrap();
        let (mut worker, endpoint) = Worker::spawn(path, Role::Receive).await.unwrap();
        assert!(matches!(endpoint, MediaPeer::Direct { .. }));
        worker.shutdown().await;
    }
    #[test]
    fn profile_agreement_never_silently_changes_a_requested_mode() {
        let low = PlaybackProfile::for_mode(Mode::Latency);
        let continuity = PlaybackProfile::for_mode(Mode::Continuity);
        assert!(outgoing_profile(low, false).is_err());
        assert_eq!(
            outgoing_profile(PlaybackProfile::default(), false).unwrap(),
            None
        );
        assert_eq!(
            incoming_profile(None, false).unwrap(),
            PlaybackProfile::default()
        );
        assert!(incoming_profile(Some(low), false).is_err());
        assert!(accepted_profile(Some(low), Some(continuity)).is_err());
        assert!(accepted_profile(Some(low), None).is_err());
        assert_eq!(accepted_profile(Some(low), Some(low)).unwrap(), low);
        let old = r#"{"type":"accepted","session":[1,1,1,1,1,1,1,1,1,1,1,1,1,1,1,1],"endpoint":{"kind":"iroh","endpoint_id":"bad","addresses":[],"relays":[]}}"#;
        let control: Control = serde_json::from_str(old).unwrap();
        assert!(!serde_json::to_value(control)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("profile"));
        let mut invalid = low;
        invalid.network_wait_ms = 80;
        assert!(incoming_profile(Some(invalid), true).is_err());
    }
    #[test]
    fn cached_network_display_expires_after_time_or_environment_changes() {
        let route = AudioRoute::new("lan", "192.168.1.2").unwrap();
        let now = Instant::now();
        let mut entry = NetworkEntry {
            snapshot: NetworkAssessment {
                measured_at_ms: incident::unix_ms(),
                profile: PlaybackProfile::default(),
                admission_version: 1,
                late_budget_ms: 30,
                late_percent: None,
                reverse_late_percent: None,
                hostname: "peer".into(),
                interface: route.interface.clone(),
                address: route.address.clone(),
                phase: "ready".into(),
                reason: None,
                report: None,
                reverse_report: None,
                issues: vec![],
                transport: "lan".into(),
                valid_for_seconds: 30,
                invalidation: None,
            },
            key: vec![7; 32],
            environment: "network-a".into(),
            created: now,
            session: [1; 16],
        };
        let expired = network_snapshot(&entry, Some("network-a"), now + Duration::from_secs(30));
        assert!(matches!(
            expired.invalidation,
            Some(NetworkInvalidation::TimeExpired)
        ));
        let changed = network_snapshot(&entry, Some("network-b"), now);
        assert!(matches!(
            changed.invalidation,
            Some(NetworkInvalidation::NetworkChanged)
        ));
        assert!(network_snapshot(&entry, Some("network-a"), now)
            .invalidation
            .is_none());
        entry.snapshot.phase = "rejected".into();
        assert_eq!(
            network_snapshot(&entry, Some("network-a"), now).phase,
            "rejected"
        );
    }
    #[test]
    fn audio_authorization_uses_pinned_key_enabled_state_and_lan_mode() {
        let mut settings = Settings {
            connection_mode: "auto".into(),
            ..Settings::default()
        };
        settings.trusted_peer_keys.insert(
            "peer".into(),
            base64::engine::general_purpose::STANDARD.encode([7; 32]),
        );
        let source = InboundSource::Tcp("192.168.1.2:19890".parse().unwrap());
        assert!(check_authorized(&settings, "peer", &[7; 32], &source).is_ok());
        assert!(check_authorized(&settings, "peer", &[8; 32], &source).is_err());
        settings.enabled_peers.insert("peer".into(), false);
        assert!(check_authorized(&settings, "peer", &[7; 32], &source).is_err());
        settings.enabled_peers.insert("peer".into(), true);
        settings.connection_mode = "tailscale_only".into();
        assert!(check_authorized(&settings, "peer", &[7; 32], &source).is_err());
        settings.connection_mode = "auto".into();
        settings.trusted_peer_keys.clear();
        assert!(check_authorized(&settings, "peer", &[7; 32], &source).is_err());
    }
    #[test]
    fn stale_controls_cannot_accept_stop_or_change_a_new_session() {
        let (stop, stop_rx) = watch::channel(false);
        let (accept, accept_rx) = watch::channel(false);
        let (commands, mut command_rx) = mpsc::channel(8);
        let snapshot = Snapshot {
            available: true,
            phase: "awaiting_acceptance".into(),
            peer: Some("peer".into()),
            role: Some(Role::Receive),
            session: Some([2; 16]),
            volume: 1.,
            reason: None,
            stats: None,
        };
        {
            let mut state = manager().lock().unwrap();
            assert!(state.session.is_none());
            state.session = Some(Session {
                report: Report::new([9; 16], Role::Send, "test"),
                control_received: Instant::now(),
                control_tick: Instant::now(),
                health: None,
                health_received: None,
                requested_profile: PlaybackProfile::default(),
                active_profile: None,
                legacy_peer: false,
                snapshot,
                stop,
                accept,
                commands,
            });
        }
        // Both directions share the same reservation slot, even before acceptance.
        let temporary =
            std::env::temp_dir().join(format!("tailsync-audio-slot-{}", std::process::id()));
        std::fs::create_dir_all(&temporary).unwrap();
        let test_worker = temporary.join("worker");
        std::fs::write(&test_worker, []).unwrap();
        std::fs::write(temporary.join("libtailsync_audio.dylib"), []).unwrap();
        let previous = std::env::var_os("TAILSYNC_AUDIO_TEST_WORKER");
        std::env::set_var("TAILSYNC_AUDIO_TEST_WORKER", &test_worker);
        for role in [Role::Send, Role::Receive] {
            let failure = Lease::reserve([3; 16], "competing peer".into(), role, false)
                .err()
                .unwrap();
            assert!(failure.to_string().contains("another audio session"));
        }
        if let Some(previous) = previous {
            std::env::set_var("TAILSYNC_AUDIO_TEST_WORKER", previous);
        } else {
            std::env::remove_var("TAILSYNC_AUDIO_TEST_WORKER");
        }
        std::fs::remove_dir_all(temporary).unwrap();
        assert!(super::stop([1; 16]).is_err());
        assert!(super::accept([1; 16]).is_err());
        assert!(volume([1; 16], 0.2).is_err());
        assert!(!*stop_rx.borrow());
        assert!(!*accept_rx.borrow());
        assert_eq!(status().volume, 1.);
        let (_, stale_stop) = watch::channel(false);
        let (_, stale_accept) = watch::channel(false);
        let (_, stale_commands) = mpsc::channel(1);
        let stale_lease = Lease {
            session: [1; 16],
            stop: stale_stop,
            accept: stale_accept,
            commands: stale_commands,
        };
        let low = PlaybackProfile::for_mode(Mode::Latency);
        assert!(stale_lease.set_profile(low, false).is_err());
        assert!(stale_lease.activate(low).is_err());
        stale_lease.update(|snapshot| snapshot.phase = "active".into());
        stale_lease.finish("late previous session completion".into());
        drop(stale_lease);
        assert_eq!(status().phase, "awaiting_acceptance");
        assert_eq!(status().session, Some([2; 16]));
        assert!(volume([2; 16], f32::NAN).is_err());
        volume([2; 16], 0.25).unwrap();
        assert!(matches!(command_rx.try_recv().unwrap(),Input::Volume{value} if value==0.25));
        assert!(accept_with_volume([2; 16], Some(f32::NAN)).is_err());
        accept_with_volume([2; 16], Some(0.)).unwrap();
        assert_eq!(status().volume, 0.);
        assert!(*accept_rx.borrow());
        super::stop([2; 16]).unwrap();
        assert!(*stop_rx.borrow());
        manager().lock().unwrap().session = None;
    }
}
