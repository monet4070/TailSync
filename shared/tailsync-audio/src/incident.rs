//! Always-on, content-free audio incident reports. Host-only, never audio callback I/O.
use crate::{jitter::Stats, profile::PlaybackProfile, worker::Role};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs,
    hash::{Hash, Hasher},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

pub const SCHEMA: u8 = 1;
pub const MAX_REPORTS: usize = 32;
const MAX_BYTES: u64 = 256 * 1024;
const MAX_SAMPLES: usize = 60;
const MAX_ROUTE_EVENTS: usize = 8;
pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    Direct,
    IrohDirect,
    IrohRelay,
    IrohPending,
    Unknown,
}

impl RouteKind {
    pub fn from_marker(marker: &str) -> Self {
        if marker.starts_with("iroh:direct:") {
            Self::IrohDirect
        } else if marker.starts_with("iroh:relay:") {
            Self::IrohRelay
        } else if marker == "iroh:pending" {
            Self::IrohPending
        } else if marker.starts_with("direct:") {
            Self::Direct
        } else {
            Self::Unknown
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteTransition {
    Paused,
    Resumed,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteEvent {
    pub elapsed_ms: u64,
    pub transition: RouteTransition,
    pub expected: RouteKind,
    pub observed: RouteKind,
    pub matches_expected: bool,
    pub paused_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RouteTrace(VecDeque<RouteEvent>);

impl RouteTrace {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn push(&mut self, event: RouteEvent) {
        self.0.push_back(event);
        self.keep_latest();
    }

    fn keep_latest(&mut self) {
        self.0
            .drain(..self.0.len().saturating_sub(MAX_ROUTE_EVENTS));
    }
}

/// Numeric/allowlisted metadata only. No addresses, identifiers, PCM, device names or paths.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Health {
    pub elapsed_ms: u64,
    pub rtt_ms: Option<f64>,
    pub transport: String,
    pub pcm_samples: usize,
    pub pcm_rate: u32,
    pub max_tick_gap_us: u64,
    pub last_media_age_ms: u64,
    pub device_generation: u64,
    pub device_recovering: bool,
    pub native_underruns: u64,
    pub native_overflows: u64,
    pub max_callback_gap_us: u64,
    pub max_callback_samples: u64,
    pub device_buffer_frames: u64,
    pub device_padding_frames: u64,
    pub send_buffer_space_bytes: usize,
    pub quic_lost_packets: u64,
    pub tx_sequence: Option<u64>,
    pub rx_sequence: Option<u64>,
}
impl Health {
    pub fn sanitize(&mut self) {
        if !matches!(
            self.transport.as_str(),
            "lan" | "tailscale" | "iroh_direct" | "iroh_relay"
        ) {
            self.transport = "unknown".into();
        }
        self.rtt_ms = self
            .rtt_ms
            .filter(|v| v.is_finite() && (0.0..=60000.).contains(v));
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Sample {
    pub at_ms: u64,
    pub phase: String,
    pub control_rx_age_ms: Option<u64>,
    pub control_tick_gap_ms: Option<u64>,
    pub stats: Option<Stats>,
    pub health: Option<Health>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Cause {
    pub at_ms: u64,
    pub source: String,
    pub code: String,
    pub summary: String,
    pub fingerprint: String,
    pub peer_report_id: Option<String>,
}
fn wasapi_summary(raw: &str) -> Option<String> {
    let mut fields = raw.strip_prefix("wasapi ")?.split(' ');
    let stage = match fields.next()? {
        "open" => "open",
        "capture" => "capture",
        "render" => "render",
        _ => return None,
    };
    let detail = match fields.next()? {
        "default_changed" => "default endpoint changed".into(),
        "endpoint_inactive" => "endpoint is inactive".into(),
        "recovery_timeout" => "endpoint recovery timed out".into(),
        value => {
            let hex = value.strip_prefix("0x")?;
            if hex.len() != 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            format!("HRESULT 0x{:08X}", u32::from_str_radix(hex, 16).ok()?)
        }
    };
    fields
        .next()
        .is_none()
        .then(|| format!("Windows audio {stage} failed: {detail}"))
}
/// Error strings are classified, never copied to exported reports. Unknown errors get
/// a per-session fingerprint, so arbitrary peer text cannot leak user data into an issue.
pub fn cause(raw: &str, source: &str, session: &str) -> Cause {
    let text = raw.to_ascii_lowercase();
    let closures = [
        (
            "media_version_mismatch",
            "The media transport versions do not match",
        ),
        (
            "media_transport_error",
            "The local media transport reported a protocol error",
        ),
        (
            "media_peer_transport_close",
            "The peer transport aborted the media connection",
        ),
        (
            "media_peer_close",
            "The peer application closed the media connection",
        ),
        ("media_reset", "The media connection was reset by the peer"),
        ("media_timeout", "The media transport idle timeout expired"),
        (
            "media_local_close",
            "The local application closed the media connection",
        ),
        (
            "media_cids_exhausted",
            "The media transport exhausted its connection IDs",
        ),
    ];
    let wasapi = matches!(source, "worker" | "host")
        .then(|| wasapi_summary(raw))
        .flatten();
    let (code, summary) = if let Some(summary) = wasapi.as_deref() {
        ("device_failure", summary)
    } else if raw == "wasapi_capture_stalled" {
        (
            "capture_unavailable",
            "Windows audio capture stopped delivering PCM",
        )
    } else if let Some(&(code, summary)) = closures.iter().find(|(code, _)| text.contains(code)) {
        (code, summary)
    } else if text.contains("closed by peer") {
        (
            "media_peer_close",
            "The peer application closed the media connection",
        )
    } else if text.contains("reset by peer") {
        ("media_reset", "The media connection was reset by the peer")
    } else if text.contains("heartbeat") {
        ("heartbeat_timeout", "A control/parent heartbeat expired")
    } else if text.contains("media path changed")
        || text.contains("route") && text.contains("changed")
    {
        ("route_changed", "The selected media route changed")
    } else if text.contains("permission") || text.contains("no pcm") {
        (
            "capture_unavailable",
            "Capture stopped or permission/device initialization failed",
        )
    } else if text.contains("device") || text.contains("output") && text.contains("unavailable") {
        (
            "device_failure",
            "Audio device initialization or recovery failed",
        )
    } else if text.contains("protocol")
        || text.contains("profile")
        || text.contains("native audio component version")
    {
        (
            "component_mismatch",
            "Audio components or negotiated parameters do not match",
        )
    } else if text.contains("authorization") || text.contains("not paired") {
        (
            "authorization_revoked",
            "Peer authorization or connection policy no longer permits audio",
        )
    } else if text.contains("network does not meet") || text.contains("probe cadence") {
        (
            "qualification_failed",
            "The media route did not pass network qualification",
        )
    } else if text.contains("request expired") || text.contains("approval expired") {
        ("request_expired", "The request/approval window expired")
    } else if text.contains("computer slept") || text.contains("audio interrupted") {
        (
            "scheduling_interrupted",
            "Audio scheduling was interrupted or the computer slept",
        )
    } else if text.contains("audio network interrupted") || text.contains("timed out") {
        (
            "media_timeout",
            "Media or connection establishment timed out",
        )
    } else if text.contains("ipc")
        || text.contains("worker") && (text.contains("closed") || text.contains("unavailable"))
    {
        (
            "worker_unavailable",
            "The audio worker or its IPC stopped responding",
        )
    } else if text.contains("closed")
        || text.contains("connection lost")
        || text.contains("peer ended")
        || text.contains("eof")
        || text.contains("reset")
    {
        (
            "connection_ended",
            "A connection ended; the initiating cause is not established locally",
        )
    } else if matches!(
        text.as_str(),
        "stopped"
            | "peer stopped audio"
            | "audio request declined"
            | "audio session cancelled"
            | "audio network evaluation cancelled"
            | "sender cancelled audio request"
            | "network evaluation passed"
    ) {
        (
            "normal_stop",
            "The session was stopped/cancelled or the probe completed",
        )
    } else {
        (
            "unclassified",
            "An unclassified audio failure occurred; inspect phase and recent evidence",
        )
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    session.hash(&mut h);
    raw.hash(&mut h);
    Cause {
        at_ms: unix_ms(),
        source: if matches!(source, "host" | "worker" | "control" | "remote" | "user") {
            source
        } else {
            "unknown"
        }
        .into(),
        code: code.into(),
        summary: summary.into(),
        fingerprint: format!("{:016x}", h.finish()),
        peer_report_id: None,
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub schema: u8,
    pub report_id: String,
    pub correlation_id: String,
    pub role: Role,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    pub host_version: String,
    pub build_id: String,
    pub os: String,
    pub arch: String,
    pub purpose: String,
    pub route: String,
    pub profile: PlaybackProfile,
    pub phase: String,
    pub worker_protocol: Option<u16>,
    #[serde(default)]
    pub connection_setup: Option<crate::media::ConnectionSetup>,
    #[serde(default, skip_serializing_if = "RouteTrace::is_empty")]
    pub route_events: RouteTrace,
    pub first_cause: Option<Cause>,
    pub final_cause: Option<Cause>,
    pub samples: VecDeque<Sample>,
    pub samples_total: u64,
    pub worker_exit_code: Option<i32>,
    pub worker_forced_shutdown: bool,
}
impl Report {
    pub fn new(session: [u8; 16], role: Role, version: &str) -> Self {
        let id: String = session.iter().map(|v| format!("{v:02x}")).collect();
        Self {
            schema: SCHEMA,
            report_id: format!(
                "{id}-{}",
                if role == Role::Send {
                    "send"
                } else {
                    "receive"
                }
            ),
            correlation_id: id,
            role,
            started_ms: unix_ms(),
            ended_ms: None,
            host_version: version.into(),
            build_id: env!("TAILSYNC_AUDIO_SOURCE_ID").into(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            purpose: "audio".into(),
            route: "unknown".into(),
            profile: PlaybackProfile::default(),
            phase: "connecting".into(),
            worker_protocol: None,
            connection_setup: None,
            route_events: RouteTrace::default(),
            first_cause: None,
            final_cause: None,
            samples: VecDeque::new(),
            samples_total: 0,
            worker_exit_code: None,
            worker_forced_shutdown: false,
        }
    }
    pub fn sample(&mut self, mut sample: Sample) {
        if let Some(h) = &mut sample.health {
            h.sanitize();
        }
        if self.samples.len() == MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples_total += 1;
        self.samples.push_back(sample);
    }
    pub fn observe(&mut self, cause: Cause) {
        if self.first_cause.is_none() && cause.code != "normal_stop" {
            self.first_cause = Some(cause);
        }
    }
    pub fn update_route_events(&mut self, mut trace: RouteTrace) -> bool {
        trace.keep_latest();
        if trace.is_empty() || self.route_events == trace {
            return false;
        }
        self.route_events = trace;
        true
    }
    pub fn end(&mut self, cause: Cause) {
        self.observe(cause.clone());
        if self.ended_ms.is_none() {
            self.ended_ms = Some(unix_ms());
            self.final_cause = Some(cause);
        }
    }
    pub fn markdown(&self) -> Result<String> {
        let code = self
            .first_cause
            .as_ref()
            .map(|c| c.code.as_str())
            .unwrap_or(if self.ended_ms.is_none() {
                "incomplete_or_still_active"
            } else {
                "normal_stop"
            });
        Ok(format!("# TailSync audio diagnostic report\n\nReport: `{}`\nCorrelation: `{}`\nFailure: `{code}`\n\n## Issue description / 问题描述\n\n- What happened / 发生了什么：\n- Expected behavior / 预期结果：\n- Approximate time and timezone / 时间与时区：\n- Reproduction steps / 复现步骤：\n- Output device type (optional) / 输出设备类型（可选）：\n\nAttach this file to your issue. Ask the other device to export the report with the same correlation ID when possible. No upload is performed automatically. / 请将此文件附到 issue；如可行，请对端导出相同关联编号的报告。\n\n## Evidence boundaries\n\nThis is one device's observation, not proof of which peer failed first. Missing worker health means that component did not provide it. Samples are a bounded recent window; QUIC loss is not media loss and RTT is not acoustic latency. An unfinished record may mean an active session or a process interruption.\n\nNo PCM, clipboard content, hostnames, IP addresses, keys, device UIDs or raw logs are included. / 不包含声音、剪贴板、主机名、IP、密钥、设备 UID 或原始日志。\n\n## Structured evidence\n\n```json\n{}\n```\n",self.report_id,self.correlation_id,serde_json::to_string_pretty(self)?))
    }
}

pub fn directory() -> Result<PathBuf> {
    #[cfg(feature = "test-support")]
    if let Some(path) = std::env::var_os("TAILSYNC_AUDIO_TEST_REPORT_DIR") {
        return Ok(path.into());
    }
    // Follow the app's explicit data profile, including isolated package checks.
    if let Some(path) = std::env::var_os("TAILSYNC_DATA_DIR") {
        return Ok(PathBuf::from(path).join("audio-reports"));
    }
    #[cfg(target_os = "windows")]
    let base = PathBuf::from(
        std::env::var_os("LOCALAPPDATA").context("local application data unavailable")?,
    );
    #[cfg(not(target_os = "windows"))]
    let base = PathBuf::from(std::env::var_os("HOME").context("home directory unavailable")?)
        .join("Library/Application Support");
    Ok(base.join("TailSync/audio-reports"))
}
fn valid_id(id: &str) -> bool {
    let Some((s, r)) = id.split_once('-') else {
        return false;
    };
    s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()) && matches!(r, "send" | "receive")
}
#[derive(Clone, Serialize)]
pub struct Entry {
    pub report_id: String,
    pub started_ms: u64,
    pub ended_ms: Option<u64>,
    pub code: String,
    pub role: Role,
}
impl From<&Report> for Entry {
    fn from(r: &Report) -> Self {
        Self {
            report_id: r.report_id.clone(),
            started_ms: r.started_ms,
            ended_ms: r.ended_ms,
            code: r
                .first_cause
                .as_ref()
                .map(|c| c.code.clone())
                .unwrap_or_else(|| {
                    if r.ended_ms.is_some() {
                        "normal_stop"
                    } else {
                        "incomplete_or_active"
                    }
                    .into()
                }),
            role: r.role,
        }
    }
}
struct State {
    recent: Mutex<VecDeque<Report>>,
    io_failed: AtomicBool,
    queue_full: AtomicBool,
}
pub struct Store {
    root: PathBuf,
    state: Arc<State>,
    tx: mpsc::SyncSender<Report>,
}
impl Store {
    pub fn new(root: PathBuf) -> Result<Self> {
        // Keep an in-memory export path even when storage is full/unavailable.
        let directory_ready = fs::create_dir_all(&root).is_ok();
        ensure!(
            !directory_ready || !fs::symlink_metadata(&root)?.file_type().is_symlink(),
            "report directory must not be a symlink"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if directory_ready {
                fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
            }
        }
        let (tx, rx) = mpsc::sync_channel::<Report>(64);
        let state = Arc::new(State {
            recent: Mutex::new(VecDeque::new()),
            io_failed: AtomicBool::new(!directory_ready),
            queue_full: AtomicBool::new(false),
        });
        let writer = state.clone();
        let dir = root.clone();
        std::thread::Builder::new()
            .name("audio-report-store".into())
            .spawn(move || {
                while let Ok(report) = rx.recv() {
                    if write_report(&dir, &report).is_err() {
                        writer.io_failed.store(true, Ordering::Relaxed);
                    }
                }
            })?;
        Ok(Self { root, state, tx })
    }
    pub fn remember(&self, report: Report) {
        let mut recent = self.state.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.retain(|r| r.report_id != report.report_id);
        recent.push_front(report);
        recent.truncate(MAX_REPORTS);
    }
    pub fn submit(&self, report: Report) {
        self.remember(report.clone());
        if self.tx.try_send(report).is_err() {
            self.state.queue_full.store(true, Ordering::Relaxed);
        }
    }
    pub fn storage_degraded(&self) -> bool {
        self.state.io_failed.load(Ordering::Relaxed)
            || self.state.queue_full.load(Ordering::Relaxed)
    }
    pub fn reports(&self) -> Vec<Report> {
        let mut reports: Vec<Report> = self
            .state
            .recent
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect();
        if let Ok(entries) = fs::read_dir(&self.root) {
            for entry in entries.flatten() {
                let path = entry.path();
                let id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default();
                if !valid_id(id) || reports.iter().any(|r| r.report_id == id) {
                    continue;
                }
                if let Ok(r) = read_report(&path) {
                    reports.push(r);
                }
            }
        }
        reports.sort_by_key(|r| std::cmp::Reverse(r.started_ms));
        reports.truncate(MAX_REPORTS);
        reports
    }
    pub fn export(&self, id: Option<&str>) -> Result<Report> {
        if let Some(id) = id {
            ensure!(valid_id(id), "invalid audio report ID");
        }
        let reports = self.reports();
        if id.is_none() {
            if let Some(failed) = reports.iter().find(|r| r.first_cause.is_some()) {
                return Ok(failed.clone());
            }
        }
        reports
            .into_iter()
            .find(|r| id.is_none_or(|id| id == r.report_id))
            .context("No audio report available yet")
    }
}
fn read_report(path: &Path) -> Result<Report> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_BYTES,
        "invalid audio report file"
    );
    let report: Report = serde_json::from_slice(&fs::read(path)?)?;
    ensure!(
        report.schema == SCHEMA
            && valid_id(&report.report_id)
            && report.samples.len() <= MAX_SAMPLES,
        "invalid audio report schema"
    );
    Ok(report)
}
fn write_report(root: &Path, report: &Report) -> Result<()> {
    ensure!(valid_id(&report.report_id), "invalid audio report ID");
    let bytes = serde_json::to_vec(report)?;
    ensure!(
        bytes.len() <= MAX_BYTES as usize,
        "audio report exceeds budget"
    );
    let temp = root.join(format!("{}.pending", report.report_id));
    let mut opts = fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    // A leftover incomplete temporary file is never exported as a completed report.
    if temp.exists() {
        fs::remove_file(&temp)?;
    }
    let mut file = opts.open(&temp)?;
    file.write_all(&bytes)?;
    drop(file);
    fs::rename(temp, root.join(format!("{}.json", report.report_id)))?;
    let mut files: Vec<_> = fs::read_dir(root)?
        .flatten()
        .filter(|e| {
            e.path().extension().is_some_and(|s| s == "json")
                && e.file_name()
                    .to_str()
                    .and_then(|n| n.strip_suffix(".json"))
                    .is_some_and(valid_id)
        })
        .collect();
    files.sort_by_key(|e| std::cmp::Reverse(e.metadata().and_then(|m| m.modified()).ok()));
    for f in files.into_iter().skip(MAX_REPORTS) {
        let _ = fs::remove_file(f.path());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_evidence_retains_only_recent_typed_events_and_reads_old_reports() {
        let mut report = Report::new([7; 16], Role::Send, "test");
        let legacy = serde_json::to_value(&report).unwrap();
        assert!(legacy.get("route_events").is_none());
        assert!(serde_json::from_value::<Report>(legacy)
            .unwrap()
            .route_events
            .is_empty());

        let observations = (0..20).map(|index| RouteEvent {
            elapsed_ms: index * 1000,
            transition: RouteTransition::Paused,
            expected: RouteKind::from_marker("iroh:direct:private-peer:private-local"),
            observed: RouteKind::from_marker("iroh:relay:private-relay"),
            matches_expected: false,
            paused_ms: 0,
        });
        assert!(report.update_route_events(RouteTrace(observations.collect())));
        assert!(!report.update_route_events(RouteTrace::default()));
        assert!(!report.update_route_events(report.route_events.clone()));
        assert_eq!(report.route_events.0.len(), MAX_ROUTE_EVENTS);
        assert_eq!(report.route_events.0[0].elapsed_ms, 12_000);
        let exported = report.markdown().unwrap();
        assert!(exported.contains("iroh_direct"));
        assert!(exported.contains("iroh_relay"));
        assert!(!exported.contains("private-"));
    }
    #[test]
    fn startup_failures_are_classified_without_exporting_raw_context() {
        for (raw, code) in [
            (
                "audio worker is unavailable in this installation /Users/private",
                "worker_unavailable",
            ),
            (
                "audio peer is not paired private-host",
                "authorization_revoked",
            ),
        ] {
            let mut report = Report::new([9; 16], Role::Send, "test");
            report.phase = "start_failed".into();
            report.end(cause(raw, "host", &report.correlation_id));
            assert_eq!(report.first_cause.as_ref().unwrap().code, code);
            assert!(report.ended_ms.is_some());
            assert!(!report.markdown().unwrap().contains(raw));
        }
    }
    #[test]
    fn typed_media_close_overrides_generic_device_initialization_context() {
        let c = cause(
            "media connection closed during permission or device initialization: media_timeout",
            "worker",
            "test",
        );
        assert_eq!(c.code, "media_timeout");
        assert_eq!(
            cause(
                "audio connection closed: media_peer_close",
                "worker",
                "test"
            )
            .code,
            "media_peer_close"
        );
        assert_eq!(
            cause("audio connection closed: media_reset", "worker", "test").code,
            "media_reset"
        );
    }
    #[test]
    fn wasapi_reports_keep_only_local_stages_and_numeric_errors() {
        let c = cause("wasapi render 0x88890004", "worker", "test");
        assert_eq!(c.code, "device_failure");
        assert_eq!(c.summary, "Windows audio render failed: HRESULT 0x88890004");
        assert_eq!(
            cause("wasapi_capture_stalled", "worker", "test").code,
            "capture_unavailable"
        );
        assert_eq!(
            cause("wasapi open recovery_timeout", "worker", "test").code,
            "device_failure"
        );
        for invalid in [
            "wasapi render 0x88890004 SECRET",
            "wasapi SECRET 0x88890004",
            "wasapi open SECRET",
        ] {
            assert!(!cause(invalid, "worker", "test").summary.contains("SECRET"));
        }
        assert!(!cause("wasapi render 0xdeadbeef", "remote", "test")
            .summary
            .contains("DEADBEEF"));
    }
    #[test]
    fn first_error_survives_cleanup_and_export_is_content_free() {
        let mut r = Report::new([1; 16], Role::Send, "test");
        r.observe(cause(
            "audio control heartbeat lost",
            "host",
            &r.correlation_id,
        ));
        r.end(cause(
            "closed by 192.168.1.2 /Users/private/token SECRET",
            "control",
            &r.correlation_id,
        ));
        assert_eq!(r.first_cause.as_ref().unwrap().code, "heartbeat_timeout");
        let text = r.markdown().unwrap();
        for sensitive in ["192.168.1.2", "/Users/private", "SECRET"] {
            assert!(!text.contains(sensitive));
        }
        assert_eq!(r.final_cause.as_ref().unwrap().code, "connection_ended");
    }
    #[test]
    fn bounded_samples_and_unknown_health_are_sanitized() {
        let mut r = Report::new([2; 16], Role::Receive, "test");
        for _ in 0..100 {
            r.sample(Sample {
                at_ms: unix_ms(),
                phase: "active".into(),
                control_rx_age_ms: None,
                control_tick_gap_ms: None,
                stats: None,
                health: Some(Health {
                    transport: "host.private:10".into(),
                    rtt_ms: Some(f64::NAN),
                    ..Default::default()
                }),
            });
        }
        assert_eq!(r.samples.len(), 60);
        assert_eq!(r.samples_total, 100);
        assert_eq!(r.samples[0].health.as_ref().unwrap().transport, "unknown");
        assert!(r.markdown().is_ok());
    }
    #[test]
    fn reconnect_and_restart_preserve_reports_and_reject_traversal() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-report-test-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        fs::create_dir_all(&root).unwrap();
        let mut r = Report::new([3; 16], Role::Send, "test");
        r.end(cause(
            "audio network interrupted",
            "worker",
            &r.correlation_id,
        ));
        write_report(&root, &r).unwrap();
        let store = Store::new(root.clone()).unwrap();
        store.submit(Report::new([4; 16], Role::Send, "test"));
        assert_eq!(
            store
                .export(Some(&r.report_id))
                .unwrap()
                .first_cause
                .unwrap()
                .code,
            "media_timeout"
        );
        assert!(store.export(Some("../../private")).is_err());
        drop(store); // writer may still drain; no fixture data is sensitive
    }
    #[test]
    fn unavailable_disk_still_allows_memory_export_without_hiding_failure() {
        let blocker = std::env::temp_dir().join(format!(
            "tailsync-report-blocker-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        fs::write(&blocker, b"not a directory").unwrap();
        let store = Store::new(blocker.join("reports")).unwrap();
        let mut report = Report::new([5; 16], Role::Receive, "test");
        report.end(cause(
            "audio network interrupted",
            "worker",
            &report.correlation_id,
        ));
        store.submit(report.clone());
        assert!(store.storage_degraded());
        assert_eq!(store.export(None).unwrap().report_id, report.report_id);
        let _ = fs::remove_file(blocker);
    }
    #[test]
    fn retention_is_bounded_and_truncated_files_do_not_break_export() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-report-retention-{}-{}",
            std::process::id(),
            unix_ms()
        ));
        fs::create_dir_all(&root).unwrap();
        for i in 10..50 {
            let r = Report::new([i; 16], Role::Send, "test");
            write_report(&root, &r).unwrap();
        }
        assert_eq!(fs::read_dir(&root).unwrap().count(), MAX_REPORTS);
        fs::write(root.join(format!("{}-send.json", "00".repeat(16))), b"{").unwrap();
        let store = Store::new(root.clone()).unwrap();
        assert_eq!(store.reports().len(), MAX_REPORTS);
        assert!(store.export(None).is_ok());
        drop(store);
        let _ = fs::remove_dir_all(root);
    }
}
