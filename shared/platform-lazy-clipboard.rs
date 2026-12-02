// Shared platform host for OS delayed-rendering lazy clipboard (`--lazy-serve`).
//
// Included verbatim by both `macos/src-tauri/src/lazy_clipboard.rs` and
// `windows/src-tauri/src/lazy_clipboard.rs`. Owns the long-lived helper child,
// dispatches instance-scoped `Register`/`ProvideResult`/`Clear`/`Shutdown`,
// runs single-flight on-demand network fetches via
// `network::fetch_lazy_offer_with_deadline`, commits verified payloads to
// `HistoryDB` at most once AFTER timely native OS render confirmation (and off
// the OS paste callback critical path), and suppresses monitor echo.
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use log::{debug, info, warn};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command as TokioCommand};
use tokio::sync::{oneshot, watch, Mutex, Notify};
use tokio::time::{timeout, timeout_at, Instant};

use tailsync_core::peer::operation_lock;
use tailsync_core::protocol::lazy::{
    ClipboardOffer, LazyHelperCommand, LazyHelperEvent, LazyOfferAckStatus, LazyOfferKind,
    LazyRegisterStatus, LAZY_HELPER_MAX_FRAME_BODY,
};
use tailsync_core::protocol::MessageId;
#[cfg(target_os = "macos")]
use tailsync_core::sync::lazy::{macos_formats_for_offer, render_macos_format};
#[cfg(target_os = "windows")]
use tailsync_core::sync::lazy::{render_windows_format, windows_formats_for_offer};
use tailsync_core::sync::lazy::{
    FetchClaim, LazyClipboardManager, MaterializedPayload, NativeRegistrationBinding,
    LAZY_PASTE_FETCH_DEADLINE,
};

use crate::{crypto, db, identity, network, sync};

const REGISTER_TIMEOUT: Duration = Duration::from_secs(3);
/// Total grace for sending `CancelRegister` and receiving the final registration ACK.
const REGISTER_CANCEL_GRACE: Duration = Duration::from_millis(500);
/// Grace window beyond `LAZY_PASTE_FETCH_DEADLINE` for the OS helper to finish
/// copying bytes into the native pasteboard and emit `LazyHelperEvent::Provided`.
const NATIVE_PROVIDE_CONFIRM_GRACE: Duration = Duration::from_secs(3);

fn report_lazy_paste_failure(settings: Arc<Mutex<crypto::Settings>>) {
    static LAST_NOTICE: StdMutex<Option<Instant>> = StdMutex::new(None);
    {
        let mut last = LAST_NOTICE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if last.is_some_and(|previous| {
            now.saturating_duration_since(previous) < Duration::from_secs(5)
        }) {
            return;
        }
        *last = Some(now);
    }
    tailsync_core::sync_warning::record_lazy_paste_failed();
    tokio::spawn(async move {
        let language = settings.lock().await.language.clone();
        crate::api::push_system_notification(
            "warning",
            tailsync_runtime::notification_text::SystemNotification::LazyPasteFailed,
            &language,
        );
    });
}

#[derive(Clone)]
struct LazyRuntime {
    lazy_offers: sync::lazy::LazyOfferStore,
    lazy_clipboard: LazyClipboardManager,
    database: Arc<Mutex<db::HistoryDB>>,
    receipt_root: PathBuf,
    settings: Arc<Mutex<crypto::Settings>>,
    identity: Arc<identity::DeviceIdentity>,
}

static RUNTIME: OnceLock<StdMutex<Option<LazyRuntime>>> = OnceLock::new();

fn runtime_slot() -> &'static StdMutex<Option<LazyRuntime>> {
    RUNTIME.get_or_init(|| StdMutex::new(None))
}

fn current_runtime() -> Option<LazyRuntime> {
    runtime_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[cfg(test)]
type TestRegisterHook = Arc<
    dyn Fn(
            ClipboardOffer,
            String,
            String,
            Option<i64>,
        )
            -> std::pin::Pin<Box<dyn Future<Output = Result<LazyOfferAckStatus, String>> + Send>>
        + Send
        + Sync,
>;

#[cfg(test)]
static TEST_REGISTER_HOOK: OnceLock<StdMutex<Option<TestRegisterHook>>> = OnceLock::new();

#[cfg(test)]
pub(crate) struct TestRegisterOverrideGuard {
    _permit: tokio::sync::OwnedMutexGuard<()>,
}

#[cfg(test)]
impl Drop for TestRegisterOverrideGuard {
    fn drop(&mut self) {
        if let Some(slot) = TEST_REGISTER_HOOK.get() {
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }
}

#[cfg(test)]
pub(crate) async fn install_test_register_override<F, Fut>(hook: F) -> TestRegisterOverrideGuard
where
    F: Fn(ClipboardOffer, String, String, Option<i64>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<LazyOfferAckStatus, String>> + Send + 'static,
{
    static TEST_REGISTER_ARC: OnceLock<Arc<Mutex<()>>> = OnceLock::new();
    let permit = TEST_REGISTER_ARC
        .get_or_init(|| Arc::new(Mutex::new(())))
        .clone()
        .lock_owned()
        .await;
    let wrapped: TestRegisterHook =
        Arc::new(move |offer, peer, dev, rev| Box::pin(hook(offer, peer, dev, rev)));
    let slot = TEST_REGISTER_HOOK.get_or_init(|| StdMutex::new(None));
    *slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(wrapped);
    TestRegisterOverrideGuard { _permit: permit }
}

/// Bind daemon services once at startup so incoming lazy offers and paste-time
/// `Provide` callbacks can access `SyncEngine`, `HistoryDB`, `Settings`, and
/// `DeviceIdentity`.
pub fn configure(
    lazy_offers: sync::lazy::LazyOfferStore,
    lazy_clipboard: LazyClipboardManager,
    database: Arc<Mutex<db::HistoryDB>>,
    settings: Arc<Mutex<crypto::Settings>>,
    identity: Arc<identity::DeviceIdentity>,
) {
    *runtime_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(LazyRuntime {
        lazy_offers,
        lazy_clipboard,
        database,
        receipt_root: db::get_data_dir(),
        settings,
        identity,
    });
    tauri::async_runtime::spawn(async { trigger_pending_history_recovery() });
}

/// Access the configured sender-side lazy offer store, if daemon runtime was
/// initialized.
pub fn offer_store() -> Option<sync::lazy::LazyOfferStore> {
    current_runtime().map(|runtime| runtime.lazy_offers)
}

struct PendingRegisterWaiter {
    registration_id: u64,
    offer_id: MessageId,
    tx: oneshot::Sender<(LazyRegisterStatus, i64)>,
}

type PendingRegisters = Arc<StdMutex<VecDeque<PendingRegisterWaiter>>>;

struct PendingProvideConfirmation {
    registration_id: u64,
    offer_id: MessageId,
    confirm_deadline: Instant,
    source_device_id: Option<String>,
}

type PendingProvides = Arc<StdMutex<HashMap<u64, PendingProvideConfirmation>>>;

/// Route a helper `Registered` reply strictly by `(registration_id, offer_id)`
/// so a late ACK from a timed-out attempt of the same `offer_id` can never
/// satisfy a newer retry waiter.
fn dispatch_registered_event(
    pending_registers: &PendingRegisters,
    registration_id: u64,
    offer_id: MessageId,
    status: LazyRegisterStatus,
    revision: i64,
) -> bool {
    let waiter = {
        let mut queue = pending_registers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue
            .iter()
            .position(|entry| {
                entry.registration_id == registration_id && entry.offer_id == offer_id
            })
            .and_then(|index| queue.remove(index))
    };
    if let Some(waiter) = waiter {
        let _ = waiter.tx.send((status, revision));
        true
    } else {
        debug!(
            "Ignoring late lazy Registered reply for reg={} offer={}",
            registration_id,
            offer_id.as_hex()
        );
        false
    }
}

#[cfg(test)]
fn record_pending_provide_confirmation(
    pending_provides: &PendingProvides,
    req_id: u64,
    registration_id: u64,
    offer_id: MessageId,
    confirm_deadline: Instant,
) {
    record_provide_confirmation(pending_provides, req_id, registration_id, offer_id, confirm_deadline, None);
}

fn record_provide_confirmation(
    pending_provides: &PendingProvides,
    req_id: u64,
    registration_id: u64,
    offer_id: MessageId,
    confirm_deadline: Instant,
    source_device_id: Option<String>,
) {
    let now = Instant::now();
    let mut map = pending_provides
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.retain(|_, entry| entry.confirm_deadline > now);
    map.insert(
        req_id,
        PendingProvideConfirmation {
            registration_id,
            offer_id,
            confirm_deadline,
            source_device_id,
        },
    );
}

#[cfg(test)]
const HISTORY_PERSIST_MAX_ATTEMPTS: usize = 2;
#[cfg(test)]
const HISTORY_PERSIST_RETRY_DELAY: Duration = Duration::from_millis(150);
const HISTORY_RECOVERY_POLL_INTERVAL: Duration = Duration::from_secs(2);

static HISTORY_RECOVERY_WAKE: OnceLock<Arc<Notify>> = OnceLock::new();
static HISTORY_RECOVERY_RUNNING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static HISTORY_RECOVERY_REQUEST: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn history_recovery_wake() -> &'static Arc<Notify> {
    HISTORY_RECOVERY_WAKE.get_or_init(|| Arc::new(Notify::new()))
}

/// Wake any pending post-paste history recovery loop (for example immediately
/// after `reopen_configured_storage()` succeeds).
pub fn trigger_pending_history_recovery() {
    if let Some(runtime) = current_runtime() {
        schedule_pending_history_recovery(runtime);
    }
}

#[cfg(test)]
async fn drain_pending_history_recovery_once(runtime: &LazyRuntime) -> usize {
    if !runtime.database.lock().await.is_storage_available() {
        return 0;
    }
    let mut recovered = 0usize;
    let mut retry_later = Vec::new();
    while let Some(claim) = runtime.lazy_clipboard.claim_next_pending_history_recovery() {
        let manager = runtime.lazy_clipboard.clone();
        let database = runtime.database.clone();
        let receipt_root = runtime.receipt_root.clone();
        let claim_backup = claim.clone();
        let saved = persist_claimed_history_with_retry(
            manager,
            claim,
            1,
            Duration::ZERO,
            move |offer, payload, source_peer, source_device_id| {
                let database = database.clone();
                let receipt_root = receipt_root.clone();
                async move {
                    persist_materialized_history(
                        &database,
                        &receipt_root,
                        &offer,
                        payload,
                        &source_peer,
                        &source_device_id,
                    )
                    .await
                }
            },
            crate::api::bump_clipboard_version,
        )
        .await;
        if saved {
            recovered += 1;
        } else {
            retry_later.push(claim_backup);
        }
    }
    for claim in retry_later {
        runtime.lazy_clipboard.defer_history_persistence(claim);
    }
    recovered
}

fn schedule_pending_history_recovery(runtime: LazyRuntime) {
    use std::sync::atomic::Ordering;

    HISTORY_RECOVERY_REQUEST.fetch_add(1, Ordering::AcqRel);
    let wake = history_recovery_wake().clone();
    wake.notify_one();
    if HISTORY_RECOVERY_RUNNING
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        struct RunningGuard;
        impl Drop for RunningGuard {
            fn drop(&mut self) {
                HISTORY_RECOVERY_RUNNING.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let running = RunningGuard;
        let last_request = loop {
            let request = HISTORY_RECOVERY_REQUEST.load(Ordering::Acquire);
            let root = runtime.receipt_root.clone();
            let database = runtime.database.clone();
            let result = tokio::task::spawn_blocking(move || {
                let count = tailsync_core::peer::lazy_history::recover(&root, &mut database.blocking_lock())?;
                tailsync_core::peer::lazy_history::has_confirmed(&root).map(|pending| (count, pending))
            }).await;
            let disk_pending = match result {
                Ok(Ok((count, pending))) => {
                    if count > 0 { crate::api::bump_clipboard_version(); }
                    pending
                }
                Ok(Err(error)) => {
                    warn!("Could not recover pending lazy clipboard history: {error}");
                    true
                }
                Err(_) => true,
            };
            if !disk_pending {
                break request;
            }
            tokio::select! {
                _ = tokio::time::sleep(HISTORY_RECOVERY_POLL_INTERVAL) => {}
                _ = wake.notified() => {}
            }
        };
        drop(running);
        if HISTORY_RECOVERY_REQUEST.load(Ordering::Acquire) != last_request {
            schedule_pending_history_recovery(runtime);
        }
    });
}

#[cfg(test)]
struct HistoryClaimGuard {
    manager: LazyClipboardManager,
    registration_id: u64,
    offer_id: MessageId,
    source_device_id: String,
    committed: bool,
}

#[cfg(test)]
impl HistoryClaimGuard {
    fn new(manager: LazyClipboardManager, claim: &sync::lazy::HistoryPersistenceClaim) -> Self {
        Self {
            manager,
            registration_id: claim.registration_id,
            offer_id: claim.offer.offer_id,
            source_device_id: claim.source_device_id.clone(),
            committed: false,
        }
    }

    fn commit(mut self) {
        self.committed = true;
        self.manager.complete_history_persistence(
            self.registration_id,
            self.offer_id,
            &self.source_device_id,
        );
    }
}

#[cfg(test)]
impl Drop for HistoryClaimGuard {
    fn drop(&mut self) {
        if !self.committed {
            self.manager.release_history_persistence(
                self.registration_id,
                self.offer_id,
                &self.source_device_id,
            );
        }
    }
}

#[cfg(test)]
async fn persist_claimed_history_with_retry<F, Fut, B>(
    manager: LazyClipboardManager,
    claim: sync::lazy::HistoryPersistenceClaim,
    max_attempts: usize,
    retry_delay: Duration,
    mut persister: F,
    on_committed: B,
) -> bool
where
    F: FnMut(ClipboardOffer, Arc<MaterializedPayload>, String, String) -> Fut,
    Fut: Future<Output = Result<(), String>>,
    B: FnOnce(),
{
    let guard = HistoryClaimGuard::new(manager, &claim);
    let attempts = max_attempts.max(1);
    for attempt in 1..=attempts {
        match persister(
            claim.offer.clone(),
            claim.payload.clone(),
            claim.source_peer.clone(),
            claim.source_device_id.clone(),
        )
        .await
        {
            Ok(()) => {
                guard.commit();
                on_committed();
                return true;
            }
            Err(error) => {
                warn!(
                    "Could not persist materialized lazy clipboard history (attempt {}/{}): {}",
                    attempt, attempts, error
                );
                if attempt < attempts && !retry_delay.is_zero() {
                    tokio::time::sleep(retry_delay).await;
                }
            }
        }
    }
    // Dropping `guard` without calling `.commit()` releases the `InProgress`
    // claim back to `NotStarted` so a subsequent timely paste can retry.
    false
}

/// Handle `LazyHelperEvent::Provided` emitted by the OS helper AFTER it wrote
/// bytes to the native clipboard. Claims `HistoryDB` persistence
/// (`NotStarted -> InProgress`) and dispatches it asynchronously ONLY on timely
/// native OS confirmation (`ok`). `Committed` and `bump_clipboard_version()`
/// happen ONLY after `HistoryDB` returns `Ok(())`; on DB failure the claim is
/// released so a bounded retry or subsequent timely paste can recover.
fn take_provide_confirmation(
    runtime: &LazyRuntime,
    pending_provides: &PendingProvides,
    req_id: u64,
    registration_id: u64,
    offer_id: MessageId,
    ok: bool,
) -> Option<PendingProvideConfirmation> {
    let now = Instant::now();
    let pending = {
        let mut map = pending_provides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.retain(|&id, entry| id == req_id || entry.confirm_deadline > now);
        map.remove(&req_id)
    };
    let Some(expected) = pending else {
        debug!(
            "Ignoring unrecognized or late Provided confirmation for req={} reg={} offer={}",
            req_id,
            registration_id,
            offer_id.as_hex()
        );
        return None;
    };
    if expected.registration_id != registration_id
        || expected.offer_id != offer_id
        || now > expected.confirm_deadline
    {
        return None;
    }
    if !ok {
        if runtime.lazy_clipboard.owns_native_promise(registration_id, offer_id) {
            report_lazy_paste_failure(runtime.settings.clone());
        }
        return None;
    }
    Some(expected)
}

async fn persist_native_confirmation(
    runtime: LazyRuntime,
    source_device_id: String,
    offer_id: MessageId,
) {
    let mut retry_delays = [Duration::from_millis(100), Duration::from_secs(1)].into_iter();
    loop {
        let receipt_root = runtime.receipt_root.clone();
        let source = source_device_id.clone();
        let result = tokio::task::spawn_blocking(move || {
            tailsync_core::peer::lazy_history::confirm(&receipt_root, &source, offer_id)
        })
        .await
        .map_err(|error| error.to_string())
        .and_then(|result| result);
        match result {
            Ok(()) => {
                schedule_pending_history_recovery(runtime);
                return;
            }
            Err(error) => match retry_delays.next() {
                Some(delay) => tokio::time::sleep(delay).await,
                None => {
                    warn!("Could not save lazy clipboard native confirmation: {error}");
                    tailsync_core::sync_warning::record_clipboard_unavailable();
                    return;
                }
            },
        }
    }
}

#[cfg(test)]
fn handle_provided_event(
    runtime: &LazyRuntime,
    pending_provides: &PendingProvides,
    req_id: u64,
    registration_id: u64,
    offer_id: MessageId,
    ok: bool,
) -> bool {
    if take_provide_confirmation(runtime, pending_provides, req_id, registration_id, offer_id, ok).is_none() {
        return false;
    }
    let Some(claim) = runtime
        .lazy_clipboard
        .claim_history_persistence(registration_id, offer_id)
    else {
        if runtime.lazy_clipboard.has_pending_history_recovery() {
            schedule_pending_history_recovery(runtime.clone());
        }
        return false;
    };
    let manager = runtime.lazy_clipboard.clone();
    let database = runtime.database.clone();
    let receipt_root = runtime.receipt_root.clone();
    let runtime_for_recovery = runtime.clone();
    let claim_for_recovery = claim.clone();
    tokio::spawn(async move {
        let saved = persist_claimed_history_with_retry(
            manager.clone(),
            claim,
            HISTORY_PERSIST_MAX_ATTEMPTS,
            HISTORY_PERSIST_RETRY_DELAY,
            move |offer, payload, source_peer, source_device_id| {
                let database = database.clone();
                let receipt_root = receipt_root.clone();
                async move {
                    persist_materialized_history(
                        &database,
                        &receipt_root,
                        &offer,
                        payload,
                        &source_peer,
                        &source_device_id,
                    )
                    .await
                }
            },
            crate::api::bump_clipboard_version,
        )
        .await;
        if !saved {
            manager.defer_history_persistence(claim_for_recovery);
            schedule_pending_history_recovery(runtime_for_recovery);
        }
    });
    true
}

struct HelperRegistrations {
    id: u64,
    manager: LazyClipboardManager,
    open: StdMutex<bool>,
    pending_registers: PendingRegisters,
}

impl HelperRegistrations {
    fn is_open(&self) -> bool {
        *self
            .open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn close(&self) {
        let mut open = self
            .open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*open {
            return;
        }
        *open = false;
        self.manager.clear_helper_session(self.id);
        self.pending_registers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

struct HelperReaderGuard(Arc<HelperRegistrations>);

impl Drop for HelperReaderGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(target_os = "windows")]
static NATIVE_REGISTRATION_OR_CAPTURE: Mutex<()> = Mutex::const_new(());

#[cfg(target_os = "windows")]
pub(crate) fn try_legacy_capture_permit() -> Option<tokio::sync::MutexGuard<'static, ()>> {
    NATIVE_REGISTRATION_OR_CAPTURE.try_lock().ok()
}

struct HelperSession {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    registrations: Arc<HelperRegistrations>,
    reader_task: tokio::task::JoinHandle<()>,
    #[cfg(all(test, target_os = "windows"))]
    provide_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl HelperSession {
    fn is_alive(&mut self) -> bool {
        self.registrations.is_open()
            && !self.reader_task.is_finished()
            && matches!(self.child.try_wait(), Ok(None))
    }

    async fn send_command(&self, cmd: &LazyHelperCommand) -> Result<(), String> {
        let bytes = cmd.encode().map_err(|e| e.to_string())?;
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(&bytes)
            .await
            .map_err(|e| format!("Lazy helper stdin write failed: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("Lazy helper stdin flush failed: {e}"))
    }

    async fn terminate(self) {
        self.registrations.close();
        let _ = timeout(
            Duration::from_millis(200),
            self.send_command(&LazyHelperCommand::Shutdown),
        )
        .await;
        self.kill().await;
    }

    async fn kill(mut self) {
        self.registrations.close();
        self.reader_task.abort();
        let _ = self.child.kill().await;
    }
}

static HELPER: OnceLock<Mutex<Option<HelperSession>>> = OnceLock::new();
static NEXT_HELPER_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn helper_slot() -> &'static Mutex<Option<HelperSession>> {
    HELPER.get_or_init(|| Mutex::new(None))
}

fn spawn_helper_process(
    program: &PathBuf,
    pasteboard_name: Option<&str>,
    runtime: LazyRuntime,
) -> Result<HelperSession, String> {
    let mut cmd = TokioCommand::new(program);
    #[cfg(target_os = "macos")]
    if let Some(name) = pasteboard_name {
        cmd.args(["--pasteboard", name]);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = pasteboard_name;
    cmd.arg("--lazy-serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Could not spawn lazy clipboard helper: {e}"))?;
    let stdin = Arc::new(Mutex::new(
        child
            .stdin
            .take()
            .ok_or_else(|| "Lazy helper stdin unavailable".to_string())?,
    ));
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "Lazy helper stdout unavailable".to_string())?;
    let pending_registers: PendingRegisters = Arc::new(StdMutex::new(VecDeque::new()));
    let registrations = Arc::new(HelperRegistrations {
        id: NEXT_HELPER_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        manager: runtime.lazy_clipboard.clone(),
        open: StdMutex::new(true),
        pending_registers: pending_registers.clone(),
    });
    let cleanup = HelperReaderGuard(registrations.clone());
    let pending_provides: PendingProvides = Arc::new(StdMutex::new(HashMap::new()));
    let pending_for_reader = pending_registers.clone();
    let provides_for_reader = pending_provides.clone();
    let stdin_for_reader = stdin.clone();
    #[cfg(all(test, target_os = "windows"))]
    let provide_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    #[cfg(all(test, target_os = "windows"))]
    let provide_count_for_reader = provide_count.clone();
    let reader_task = tokio::spawn(async move {
        let _cleanup = cleanup;
        let mut header = [0u8; 5];
        loop {
            if stdout.read_exact(&mut header).await.is_err() {
                break;
            }
            let kind = header[0];
            let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
            if len > LAZY_HELPER_MAX_FRAME_BODY + 64 {
                warn!("Lazy clipboard helper sent oversized frame ({len} bytes)");
                break;
            }
            let mut body = vec![0u8; len];
            if stdout.read_exact(&mut body).await.is_err() {
                break;
            }
            let Ok(event) = LazyHelperEvent::decode_body(kind, &body) else {
                warn!("Lazy clipboard helper sent malformed event kind={kind}");
                break;
            };
            match event {
                LazyHelperEvent::Registered {
                    registration_id,
                    offer_id,
                    status,
                    revision,
                } => {
                    dispatch_registered_event(
                        &pending_for_reader,
                        registration_id,
                        offer_id,
                        status,
                        revision,
                    );
                }
                LazyHelperEvent::Provide {
                    req_id,
                    registration_id,
                    offer_id,
                    item_index,
                    format,
                } => {
                    #[cfg(all(test, target_os = "windows"))]
                    provide_count_for_reader.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let runtime = runtime.clone();
                    let stdin = stdin_for_reader.clone();
                    let provides = provides_for_reader.clone();
                    tokio::spawn(async move {
                        let deadline = Instant::now() + LAZY_PASTE_FETCH_DEADLINE;
                        let was_our_promise = runtime
                            .lazy_clipboard
                            .owns_native_promise(registration_id, offer_id);
                        let response = prepare_provide_request(
                            &runtime,
                            registration_id,
                            offer_id,
                            item_index as usize,
                            &format,
                            deadline,
                            true,
                        )
                        .await;
                        let (cmd, source_device_id) = match response {
                            Ok((bytes, source_device_id)) if Instant::now() < deadline => (
                                LazyHelperCommand::ProvideResult {
                                    req_id,
                                    ok: true,
                                    body: bytes,
                                },
                                Some(source_device_id),
                            ),
                            Ok(_) => {
                                warn!(
                                    "Lazy clipboard provide timed out at render tail for reg={} offer={} ({format})",
                                    registration_id,
                                    offer_id.as_hex()
                                );
                                (
                                    LazyHelperCommand::ProvideResult {
                                        req_id,
                                        ok: false,
                                        body: Vec::new(),
                                    },
                                    None,
                                )
                            }
                            Err(error) => {
                                warn!(
                                    "Lazy clipboard provide failed for reg={} offer={} ({format}): {error}",
                                    registration_id,
                                    offer_id.as_hex()
                                );
                                (
                                    LazyHelperCommand::ProvideResult {
                                        req_id,
                                        ok: false,
                                        body: Vec::new(),
                                    },
                                    None,
                                )
                            }
                        };
                        let succeeded = source_device_id.is_some();
                        if !succeeded && was_our_promise {
                            report_lazy_paste_failure(runtime.settings.clone());
                        }
                        if let Ok(encoded) = cmd.encode() {
                            if succeeded {
                                record_provide_confirmation(
                                    &provides,
                                    req_id,
                                    registration_id,
                                    offer_id,
                                    deadline + NATIVE_PROVIDE_CONFIRM_GRACE,
                                    source_device_id,
                                );
                            }
                            let mut guard = stdin.lock().await;
                            let write_ok = guard.write_all(&encoded).await.is_ok()
                                && guard.flush().await.is_ok();
                            drop(guard);
                            if succeeded && !write_ok {
                                provides
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .remove(&req_id);
                                if was_our_promise {
                                    report_lazy_paste_failure(runtime.settings.clone());
                                }
                            }
                        }
                    });
                }
                LazyHelperEvent::Finished {
                    registration_id,
                    offer_id,
                } => {
                    debug!(
                        "OS clipboard superseded lazy offer reg={} offer={}",
                        registration_id,
                        offer_id.as_hex()
                    );
                    runtime
                        .lazy_clipboard
                        .clear_if_matching_instance(registration_id, offer_id);
                }
                LazyHelperEvent::Provided {
                    req_id,
                    registration_id,
                    offer_id,
                    ok,
                } => {
                    let expected = take_provide_confirmation(
                        &runtime,
                        &provides_for_reader,
                        req_id,
                        registration_id,
                        offer_id,
                        ok,
                    );
                    if let Some(source_device_id) = expected.and_then(|value| value.source_device_id) {
                        tokio::spawn(persist_native_confirmation(runtime.clone(), source_device_id, offer_id));
                    }
                }
            }
        }
        provides_for_reader
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    });
    Ok(HelperSession {
        child,
        stdin,
        registrations,
        reader_task,
        #[cfg(all(test, target_os = "windows"))]
        provide_count,
    })
}

async fn ensure_helper(runtime: &LazyRuntime) -> Result<(), String> {
    let mut guard = helper_slot().lock().await;
    if let Some(session) = guard.as_mut() {
        if session.is_alive() {
            return Ok(());
        }
    }
    if let Some(old) = guard.take() {
        old.kill().await;
    }
    let program = crate::clipboard_composite::resolve_helper_path()?;
    let probe_path = program.clone();
    let supported = tokio::task::spawn_blocking(move || {
        crate::clipboard_composite::helper_lazy_register_supported(&probe_path)
    })
    .await
    .map_err(|error| error.to_string())?;
    if !supported {
        return Err("Lazy helper lacks safe registration/cancellation IPC support".into());
    }
    let session = spawn_helper_process(&program, None, runtime.clone())?;
    *guard = Some(session);
    Ok(())
}

async fn send_targeted_clear(
    stdin: &Arc<Mutex<ChildStdin>>,
    registration_id: u64,
    offer_id: MessageId,
) {
    if let Ok(bytes) = (LazyHelperCommand::Clear {
        registration_id,
        offer_id,
    })
    .encode()
    {
        let mut guard = stdin.lock().await;
        let _ = guard.write_all(&bytes).await;
        let _ = guard.flush().await;
    }
}

async fn write_registration_frame(
    stdin: &mut (impl tokio::io::AsyncWrite + Unpin),
    frame: &[u8],
) -> std::io::Result<()> {
    stdin.write_all(frame).await?;
    stdin.flush().await
}

async fn cancel_register_and_wait(
    stdin: &Mutex<impl tokio::io::AsyncWrite + Unpin>,
    registration_id: u64,
    offer_id: MessageId,
    deadline: Instant,
    mut rx: oneshot::Receiver<(LazyRegisterStatus, i64)>,
) -> Result<(LazyRegisterStatus, i64), String> {
    match rx.try_recv() {
        Ok(reply) => return Ok(reply),
        Err(oneshot::error::TryRecvError::Closed) => {
            return Err("helper session closed after sending Register".into());
        }
        Err(oneshot::error::TryRecvError::Empty) => {}
    }
    timeout_at(deadline, async {
        let bytes = LazyHelperCommand::CancelRegister {
            registration_id,
            offer_id,
        }
        .encode()
        .map_err(|error| error.to_string())?;
        {
            let mut guard = stdin.lock().await;
            write_registration_frame(&mut *guard, &bytes)
                .await
                .map_err(|error| format!("CancelRegister write failed: {error}"))?;
        }
        rx.await
            .map_err(|_| "helper session closed while awaiting CancelRegister result".into())
    })
    .await
    .map_err(|_| "CancelRegister write/ACK deadline exceeded".to_string())?
}

async fn terminate_helper_session_if_matching(session_id: u64) {
    let mut guard = helper_slot().lock().await;
    if guard
        .as_ref()
        .is_some_and(|session| session.registrations.id == session_id)
    {
        if let Some(session) = guard.take() {
            session.kill().await;
        }
    }
}

struct UnconfirmedRegistration<'a> {
    session: &'a HelperRegistrations,
    resolved: bool,
}

impl Drop for UnconfirmedRegistration<'_> {
    fn drop(&mut self) {
        if !self.resolved {
            self.session.close();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(terminate_helper_session_if_matching(self.session.id));
            }
        }
    }
}

fn uncertain_registration_error(registration_id: u64, offer_id: MessageId, detail: &str) -> String {
    warn!(
        "Lazy clipboard registration reg={} {} uncertain: {}",
        registration_id,
        offer_id.as_hex(),
        detail
    );
    format!(
        "{}lazy clipboard registration outcome uncertain: {detail}",
        crate::protocol::TEMPORARY_PRESSURE_MARKER
    )
}

fn registration_journal_error(error: impl std::fmt::Display) -> String {
    format!(
        "{}lazy registration journal: {error}",
        crate::protocol::TEMPORARY_PRESSURE_MARKER
    )
}

struct RegistrationReceipt {
    root: PathBuf,
    source: String,
    offer_id: MessageId,
    _operation: Arc<operation_lock::OperationGuard>,
}

impl RegistrationReceipt {
    fn release(self) -> Result<(), String> {
        tailsync_core::peer::effect_journal::release_untouched_lazy_registration(
            &self.root,
            &self.source,
            self.offer_id,
        )
    }
}

struct UntouchedRegistration {
    receipt: Option<RegistrationReceipt>,
    executor: tokio::runtime::Handle,
}

impl UntouchedRegistration {
    async fn claim(
        receipt: RegistrationReceipt,
        offer: ClipboardOffer,
        deadline: Instant,
    ) -> Result<Option<Self>, String> {
        let executor = tokio::runtime::Handle::current();
        let worker = tokio::task::spawn_blocking(move || {
            tailsync_core::peer::effect_journal::claim_lazy_registration(
                &receipt.root,
                &receipt.source,
                &offer,
            )
            .map(move |claimed| {
                claimed.then(|| Self {
                    receipt: Some(receipt),
                    executor,
                })
            })
        });
        timeout_at(deadline, worker)
            .await
            .map_err(|_| registration_journal_error("deadline exceeded"))?
            .map_err(registration_journal_error)?
            .map_err(registration_journal_error)
    }

    fn started_write(mut self) -> RegistrationReceipt {
        self.receipt.take().expect("owned registration receipt")
    }
}

impl Drop for UntouchedRegistration {
    fn drop(&mut self) {
        if let Some(receipt) = self.receipt.take() {
            self.executor.spawn_blocking(move || {
                if let Err(error) = receipt.release() {
                    warn!("Could not release unwritten lazy registration: {error}");
                }
            });
        }
    }
}

struct PendingNativeRegistration<'a> {
    session: &'a HelperRegistrations,
    id: u64,
}

impl Drop for PendingNativeRegistration<'_> {
    fn drop(&mut self) {
        self.session.manager.abort_registration(self.id);
        self.session
            .pending_registers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|waiter| waiter.registration_id != self.id);
    }
}

/// True when `revision` is our own active lazy clipboard registration, so the
/// clipboard monitor must skip reading promised formats.
pub fn is_own_lazy_revision(revision: Option<i64>) -> bool {
    current_runtime().is_some_and(|runtime| runtime.lazy_clipboard.is_own_lazy_revision(revision))
}

pub fn clear_offers_for_local_copy(revision: Option<i64>) {
    let (Some(runtime), Some(revision)) = (current_runtime(), revision) else {
        return;
    };
    let cleared_instances = runtime
        .lazy_clipboard
        .supersede_local_revision(revision, crate::clipboard_composite::revision);
    if cleared_instances.is_empty() {
        return;
    }
    tokio::spawn(async move {
        let stdin = {
            let guard = helper_slot().lock().await;
            guard.as_ref().map(|session| session.stdin.clone())
        };
        if let Some(stdin) = stdin {
            for (registration_id, offer_id) in cleared_instances {
                send_targeted_clear(&stdin, registration_id, offer_id).await;
            }
        }
    });
}

/// Stop the persistent `--lazy-serve` helper cleanly during daemon shutdown.
pub async fn shutdown() {
    if let Some(runtime) = current_runtime() {
        let _ = runtime.lazy_clipboard.supersede_local();
    }
    let session = helper_slot().lock().await.take();
    if let Some(session) = session {
        session.terminate().await;
    }
}

#[derive(Clone)]
struct HelperTransport {
    stdin: Arc<Mutex<ChildStdin>>,
    registrations: Arc<HelperRegistrations>,
}

struct RegistrationRequest {
    offer: ClipboardOffer,
    source_peer: String,
    source_device_id: String,
    expected_revision: Option<i64>,
    operation: Arc<operation_lock::OperationGuard>,
}

async fn register_offer_with_session(
    runtime: &LazyRuntime,
    transport: &HelperTransport,
    request: RegistrationRequest,
    register_timeout: Duration,
) -> Result<LazyOfferAckStatus, String> {
    let RegistrationRequest {
        offer,
        source_peer,
        source_device_id,
        expected_revision,
        operation,
    } = request;
    // Idempotent retry handling for the same `(source_device_id, offer_id)`:
    // if this remote event already reached a terminal Accepted or Superseded
    // outcome, return that outcome immediately without touching the OS
    // clipboard (never overwriting a newer local user copy or duplicating history).
    if let Some(prior) = runtime
        .lazy_clipboard
        .prior_terminal_status(&source_device_id, offer.offer_id)
    {
        return Ok(prior);
    }

    let stdin = &transport.stdin;
    let pending_registers = &transport.registrations.pending_registers;
    let formats: Vec<String> = {
        #[cfg(target_os = "macos")]
        {
            macos_formats_for_offer(&offer)
                .into_iter()
                .map(str::to_string)
                .collect()
        }
        #[cfg(target_os = "windows")]
        {
            windows_formats_for_offer(&offer)
                .into_iter()
                .map(str::to_string)
                .collect()
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Vec::new()
        }
    };
    if formats.is_empty() {
        return Ok(LazyOfferAckStatus::Rejected);
    }
    let item_count: u16 = if offer.kind == LazyOfferKind::FileBatch {
        u16::try_from(offer.files.len()).unwrap_or(1).max(1)
    } else {
        1
    };
    let token: [u8; 16] = rand::random();
    let offer_id = offer.offer_id;
    let (tx, rx) = oneshot::channel();
    let register_deadline = Instant::now() + register_timeout;
    let cancel_deadline = register_deadline + REGISTER_CANCEL_GRACE;
    #[cfg(target_os = "windows")]
    let Ok(_native_registration) =
        timeout_at(register_deadline, NATIVE_REGISTRATION_OR_CAPTURE.lock()).await
    else {
        return Ok(LazyOfferAckStatus::Rejected);
    };

    // Stage pending registration, enqueue instance-bound waiter, and write
    // stdin frame under the same stdin lock so `registration_id` order matches
    // helper FIFO order.
    let (registration_id, mut unconfirmed, receipt, _pending) = {
        let Ok(mut stdin_guard) = timeout_at(register_deadline, stdin.lock()).await else {
            return Ok(LazyOfferAckStatus::Rejected);
        };
        if Instant::now() >= register_deadline {
            return Ok(LazyOfferAckStatus::Rejected);
        }
        let registration_id = {
            let open = transport
                .registrations
                .open
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*open {
                return Err(registration_journal_error("helper session closed before Register"));
            }
            runtime.lazy_clipboard.begin_registration_with_binding(
                offer.clone(),
                source_peer.clone(),
                source_device_id.clone(),
                token,
                Some(NativeRegistrationBinding {
                    session_id: transport.registrations.id,
                    expected_revision,
                }),
            )
        };
        let pending = PendingNativeRegistration {
            session: &transport.registrations,
            id: registration_id,
        };
        let bytes = match (LazyHelperCommand::Register {
            registration_id,
            offer_id,
            token,
            expected_revision: expected_revision.unwrap_or(-1),
            item_count,
            formats,
        })
        .encode()
        {
            Ok(bytes) => bytes,
            Err(error) => {
                warn!("Could not encode lazy clipboard Register: {error}");
                return Ok(LazyOfferAckStatus::Rejected);
            }
        };
        let receipt = RegistrationReceipt {
            root: runtime.receipt_root.clone(),
            source: source_device_id.clone(),
            offer_id,
            _operation: operation,
        };
        let Some(intent) = UntouchedRegistration::claim(receipt, offer.clone(), register_deadline)
            .await?
        else {
            return Ok(LazyOfferAckStatus::Superseded);
        };
        {
            let open = transport
                .registrations
                .open
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !*open {
                return Err(registration_journal_error("helper session closed before Register"));
            }
            if Instant::now() >= register_deadline {
                return Err(registration_journal_error("deadline elapsed before Register"));
            }
            pending_registers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push_back(PendingRegisterWaiter {
                    registration_id,
                    offer_id,
                    tx,
                });
        }
        let first_write = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(register_deadline) => None,
            result = stdin_guard.write(&bytes) => Some(result),
        };
        let written = match first_write {
            Some(Ok(written)) if written != 0 => written,
            Some(result) => {
                drop(UnconfirmedRegistration {
                    session: &transport.registrations,
                    resolved: false,
                });
                let detail = result.err().map_or_else(
                    || "helper stdin accepted no bytes".into(),
                    |error| error.to_string(),
                );
                return Err(registration_journal_error(detail));
            }
            None => {
                return Err(registration_journal_error(
                    "deadline exceeded before first Register byte",
                ));
            }
        };
        let receipt = intent.started_write();
        let unconfirmed = UnconfirmedRegistration {
            session: &transport.registrations,
            resolved: false,
        };
        let failed_write = match timeout_at(
            register_deadline,
            write_registration_frame(&mut *stdin_guard, &bytes[written..]),
        )
        .await
        {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(format!("Register write failed: {error}")),
            Err(_) => Some("Register write deadline exceeded".into()),
        };
        if let Some(detail) = failed_write {
            return Err(uncertain_registration_error(registration_id, offer_id, &detail));
        }
        (registration_id, unconfirmed, receipt, pending)
    };

    let mut rx = rx;
    let outcome = match timeout_at(register_deadline, &mut rx).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(_)) => Err("helper session closed after sending Register".into()),
        Err(_) => cancel_register_and_wait(stdin, registration_id, offer_id, cancel_deadline, rx).await,
    }
    .map_err(|detail| uncertain_registration_error(registration_id, offer_id, &detail))?;

    match outcome {
        (LazyRegisterStatus::Ok, revision) if revision > 0 => {
            let committed = {
                let open = transport
                    .registrations
                    .open
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !*open {
                    return Err(uncertain_registration_error(
                        registration_id,
                        offer_id,
                        "helper session closed after acknowledging native publication",
                    ));
                }
                runtime
                    .lazy_clipboard
                    .commit_registration(registration_id, Some(revision))
            };
            if committed {
                unconfirmed.resolved = true;
                info!(
                    "Registered lazy clipboard offer reg={} {} ({:?}, {} bytes) from {} at revision {}",
                    registration_id,
                    offer_id.as_hex(),
                    offer.kind,
                    offer.total_bytes,
                    source_peer,
                    revision
                );
                Ok(LazyOfferAckStatus::Accepted)
            } else {
                // Another newer registration or local copy superseded this
                // registration before it could commit: never ACK Accepted.
                runtime
                    .lazy_clipboard
                    .record_superseded(&source_device_id, offer_id);
                let clear = LazyHelperCommand::Clear {
                    registration_id,
                    offer_id,
                }
                .encode()
                .map_err(|error| error.to_string())?;
                unconfirmed.resolved = matches!(timeout_at(cancel_deadline, async {
                    let mut writer = stdin.lock().await;
                    write_registration_frame(&mut *writer, &clear).await
                }).await, Ok(Ok(())));
                Ok(LazyOfferAckStatus::Superseded)
            }
        }
        (LazyRegisterStatus::Superseded, _) => {
            runtime.lazy_clipboard.abort_registration(registration_id);
            runtime
                .lazy_clipboard
                .record_superseded(&source_device_id, offer_id);
            unconfirmed.resolved = true;
            Ok(LazyOfferAckStatus::Superseded)
        }
        (LazyRegisterStatus::Failed, _) => {
            runtime.lazy_clipboard.abort_registration(registration_id);
            unconfirmed.resolved = true;
            tokio::task::spawn_blocking(move || receipt.release())
                .await
                .map_err(registration_journal_error)?
                .map_err(registration_journal_error)?;
            Ok(LazyOfferAckStatus::Rejected)
        }
        (LazyRegisterStatus::Uncertain | LazyRegisterStatus::Ok, _) => Err(
            uncertain_registration_error(registration_id, offer_id, "helper could not confirm native publication"),
        ),
    }
}

/// Register a newly received remote [`ClipboardOffer`] on the local OS
/// clipboard using delayed rendering without downloading payload bytes yet.
pub async fn register_remote_offer(
    offer: ClipboardOffer,
    source_peer: String,
    source_device_id: String,
    expected_revision: Option<i64>,
    operation: Arc<operation_lock::OperationGuard>,
) -> Result<LazyOfferAckStatus, String> {
    #[cfg(test)]
    if let Some(hook) = TEST_REGISTER_HOOK.get().and_then(|slot| {
        slot.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }) {
        return hook(offer, source_peer, source_device_id, expected_revision).await;
    }

    let Some(runtime) = current_runtime() else {
        return Ok(LazyOfferAckStatus::Rejected);
    };
    if let Some(prior) = runtime
        .lazy_clipboard
        .prior_terminal_status(&source_device_id, offer.offer_id)
    {
        return Ok(prior);
    }
    if expected_revision.is_none() || !tailsync_core::secure::native_lazy_receive_supported() {
        return Ok(LazyOfferAckStatus::Rejected);
    }
    if let Err(error) = ensure_helper(&runtime).await {
        warn!("Lazy clipboard helper unavailable, falling back to eager delivery: {error}");
        return Ok(LazyOfferAckStatus::Rejected);
    }
    register_only_with_verified_lazy_route(
        &runtime.identity,
        &runtime.settings,
        source_peer,
        source_device_id,
        |source_peer, source_device_id| async {
            let transport = {
                let mut guard = helper_slot().lock().await;
                let Some(session) = guard.as_mut() else {
                    return Err(registration_journal_error(
                        "helper session disappeared during route verification",
                    ));
                };
                if !session.is_alive() {
                    return Err(registration_journal_error(
                        "helper session closed during route verification",
                    ));
                }
                HelperTransport {
                    stdin: session.stdin.clone(),
                    registrations: session.registrations.clone(),
                }
            };
            register_offer_with_session(
                &runtime,
                &transport,
                RegistrationRequest {
                    offer,
                    source_peer,
                    source_device_id,
                    expected_revision,
                    operation,
                },
                REGISTER_TIMEOUT,
            )
            .await
        },
    )
    .await
}

pub(crate) async fn register_only_with_verified_lazy_route<F, Fut>(
    identity: &Arc<identity::DeviceIdentity>,
    settings: &Arc<Mutex<crypto::Settings>>,
    source_peer: String,
    source_device_id: String,
    register: F,
) -> Result<LazyOfferAckStatus, String>
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = Result<LazyOfferAckStatus, String>>,
{
    if let Err(error) =
        network::probe_lazy_fetch_route(identity, settings, &source_peer, &source_device_id).await
    {
        debug!("Lazy clipboard source route unavailable, falling back to eager delivery: {error}");
        return Ok(LazyOfferAckStatus::Rejected);
    }
    {
        let settings = settings.lock().await;
        if !settings.sync_enabled {
            return Err(format!(
                "{}clipboard synchronization is paused",
                crate::protocol::TEMPORARY_PRESSURE_MARKER,
            ));
        }
        if !settings.lazy_clipboard_enabled {
            return Ok(LazyOfferAckStatus::Rejected);
        }
    }
    register(source_peer, source_device_id).await
}

type FetchNotifier = watch::Sender<Option<Result<Arc<MaterializedPayload>, String>>>;

struct LeaderFetchGuard {
    manager: LazyClipboardManager,
    registration_id: u64,
    offer_id: MessageId,
    notifier: Option<FetchNotifier>,
}

impl LeaderFetchGuard {
    fn finish(mut self, result: Result<Arc<MaterializedPayload>, String>) -> bool {
        if let Some(notifier) = self.notifier.take() {
            self.manager
                .finish_fetch(self.registration_id, self.offer_id, result, notifier)
        } else {
            false
        }
    }
}

impl Drop for LeaderFetchGuard {
    fn drop(&mut self) {
        if let Some(notifier) = self.notifier.take() {
            let _ = self.manager.finish_fetch(
                self.registration_id,
                self.offer_id,
                Err("Lazy clipboard paste cancelled".into()),
                notifier,
            );
        }
    }
}

#[cfg(test)]
async fn fulfill_provide_request(
    runtime: &LazyRuntime,
    registration_id: u64,
    offer_id: MessageId,
    item_index: usize,
    format_name: &str,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    prepare_provide_request(runtime, registration_id, offer_id, item_index, format_name, deadline, false)
        .await.map(|(bytes, _)| bytes)
}

async fn prepare_provide_request(
    runtime: &LazyRuntime,
    registration_id: u64,
    offer_id: MessageId,
    item_index: usize,
    format_name: &str,
    deadline: Instant,
    stage_history: bool,
) -> Result<(Vec<u8>, String), String> {
    let payload = materialize_offer_until(runtime, registration_id, offer_id, deadline).await?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("Lazy clipboard paste timed out".into());
    }
    let payload_for_render = payload.clone();
    let format_owned = format_name.to_string();
    let rendered = timeout(
        remaining,
        tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "macos")]
            {
                render_macos_format(&payload_for_render, &format_owned, item_index)
            }
            #[cfg(target_os = "windows")]
            {
                let _ = item_index;
                render_windows_format(&payload_for_render, &format_owned)
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let _ = (payload_for_render, item_index, format_owned);
                Err("Lazy clipboard rendering is unsupported on this OS".into())
            }
        }),
    )
    .await
    .map_err(|_| "Lazy clipboard paste timed out".to_string())?
    .map_err(|_| "Lazy clipboard render worker failed".to_string())??;
    if Instant::now() >= deadline {
        return Err("Lazy clipboard paste timed out".into());
    }
    // Write-ahead durable claim BEFORE sending `ProvideResult { ok: true }` to
    // the OS helper: if the process crashes after native paste and before
    // history persistence runs, restart sees an unresolved durable claim and
    // never re-registers the offer over a newer local copy.
    let (offer, source_device_id, source_peer, already_claimed) = runtime
        .lazy_clipboard
        .provide_claim_metadata(registration_id, offer_id)
        .ok_or("Lazy clipboard registration is no longer active")?;
    if !already_claimed {
        timeout_at(
            deadline,
            claim_lazy_paste_before_native(
                &runtime.receipt_root,
                &source_device_id,
                &offer,
                payload,
                stage_history.then_some(source_peer),
            ),
        )
        .await
        .map_err(|_| "Lazy clipboard paste timed out".to_string())??;
        runtime.lazy_clipboard.mark_durable_claimed(registration_id, offer_id);
    }
    if Instant::now() >= deadline {
        return Err("Lazy clipboard paste timed out".into());
    }
    Ok((rendered, source_device_id))
}

async fn claim_lazy_paste_before_native(
    receipt_root: &std::path::Path,
    source_device_id: &str,
    offer: &ClipboardOffer,
    payload: Arc<MaterializedPayload>,
    source_peer: Option<String>,
) -> Result<(), String> {
    let operation = operation_lock::global()
        .acquire(operation_lock::OperationKey::new(source_device_id, offer.offer_id.as_hex()))
        .await?;
    let receipt_root = receipt_root.to_path_buf();
    let device_id = source_device_id.to_string();
    let offer = offer.clone();
    tokio::task::spawn_blocking(move || {
        let _operation = operation;
        use tailsync_core::peer::{effect_journal::claim_lazy_paste, lazy_history};
        let claim = |wire: &[u8]| {
            claim_lazy_paste(&receipt_root, &device_id, &offer, wire)?;
            if let Some(peer) = source_peer.as_deref() {
                lazy_history::stage(&receipt_root, &device_id, peer, &offer, wire)?;
            }
            Ok(())
        };
        match payload.as_ref() {
            MaterializedPayload::Text(text) => claim(text.as_bytes()),
            MaterializedPayload::Image(image) => image.with_packed_bytes(claim),
            MaterializedPayload::Composite(bundle) => {
                let bytes = bundle.bundle().encode().map_err(|e| e.to_string())?;
                claim(&bytes)
            }
            MaterializedPayload::Files(_) => Err("File batches cannot use lazy paste history".into()),
        }
    })
    .await
    .map_err(|_| "Lazy paste claim worker failed".to_string())?
}

async fn materialize_offer_until(
    runtime: &LazyRuntime,
    registration_id: u64,
    offer_id: MessageId,
    deadline: Instant,
) -> Result<Arc<MaterializedPayload>, String> {
    let identity = runtime.identity.clone();
    let settings = runtime.settings.clone();
    materialize_offer_with(
        runtime,
        registration_id,
        offer_id,
        deadline,
        move |offer, source_peer, source_device_id, deadline| async move {
            network::fetch_lazy_offer_with_deadline(
                &identity,
                &settings,
                &source_peer,
                &source_device_id,
                &offer,
                deadline,
            )
            .await
        },
    )
    .await
}

async fn materialize_offer_with<F, Fut>(
    runtime: &LazyRuntime,
    registration_id: u64,
    offer_id: MessageId,
    deadline: Instant,
    fetcher: F,
) -> Result<Arc<MaterializedPayload>, String>
where
    F: FnOnce(ClipboardOffer, String, String, Instant) -> Fut,
    Fut: Future<Output = Result<Arc<MaterializedPayload>, String>>,
{
    match runtime
        .lazy_clipboard
        .begin_fetch_or_wait_for_instance(registration_id, offer_id)
    {
        FetchClaim::Cached(payload) => Ok(payload),
        FetchClaim::Unavailable(reason) => Err(reason),
        FetchClaim::Wait(mut rx) => loop {
            if let Some(result) = rx.borrow().clone() {
                return result;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Lazy clipboard paste timed out".into());
            }
            match timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => return Err("In-flight lazy fetch cancelled".into()),
                Err(_) => return Err("Lazy clipboard paste timed out".into()),
            }
        },
        FetchClaim::Leader {
            registration_id,
            offer,
            source_peer,
            source_device_id,
            notifier,
        } => {
            let guard = LeaderFetchGuard {
                manager: runtime.lazy_clipboard.clone(),
                registration_id,
                offer_id,
                notifier: Some(notifier),
            };
            let fetch_result = timeout_at(
                deadline,
                fetcher(
                    offer.clone(),
                    source_peer.clone(),
                    source_device_id.clone(),
                    deadline,
                ),
            )
            .await;
            let result = match fetch_result {
                Ok(Ok(payload)) if Instant::now() < deadline => Ok(payload),
                Ok(Ok(_)) | Err(_) => Err("Lazy clipboard paste timed out".into()),
                Ok(Err(error)) => Err(error),
            };
            let committed = guard.finish(result.clone());
            if committed {
                if let Ok(materialized) = result {
                    // Do NOT persist HistoryDB here: wait until format rendering
                    // succeeds AND the OS helper confirms timely native paste
                    // via `LazyHelperEvent::Provided { ok: true }`.
                    return Ok(materialized);
                }
            }
            match result {
                Ok(_) => Err("Lazy clipboard offer was superseded".into()),
                Err(error) => Err(error),
            }
        }
    }
}

#[cfg(test)]
async fn persist_materialized_history(
    database: &Arc<Mutex<db::HistoryDB>>,
    receipt_root: &std::path::Path,
    offer: &ClipboardOffer,
    payload: Arc<MaterializedPayload>,
    source_peer: &str,
    source_device_id: &str,
) -> Result<(), String> {
    let database = database.clone();
    let receipt_root = receipt_root.to_path_buf();
    let offer = offer.clone();
    let peer = source_peer.to_string();
    let device_id = source_device_id.to_string();
    let offer_id = offer.offer_id;
    let timestamp_ms = offer.timestamp_ms;
    tokio::task::spawn_blocking(move || {
        use tailsync_core::peer::effect_journal::persist_confirmed_lazy_paste;

        let require_durable_storage = |db: &db::HistoryDB, peer: &str| -> Result<(), String> {
            if !db.is_storage_available() {
                tailsync_core::sync_warning::record_receive_not_saved(peer);
                return Err(format!(
                    "{}history storage is unavailable; cannot durably save pasted clipboard entry",
                    crate::protocol::TEMPORARY_PRESSURE_MARKER
                ));
            }
            Ok(())
        };

        match payload.as_ref() {
            MaterializedPayload::Text(text) => persist_confirmed_lazy_paste(
                &receipt_root,
                &device_id,
                &offer,
                text.as_bytes(),
                || {
                    let mut db = database.blocking_lock();
                    require_durable_storage(&db, &peer)?;
                    db.add_text(text, &peer).map_err(|e| e.to_string())
                },
            ),
            MaterializedPayload::Image(image) => image.with_packed_bytes(|packed| {
                persist_confirmed_lazy_paste(&receipt_root, &device_id, &offer, packed, || {
                    let mut db = database.blocking_lock();
                    require_durable_storage(&db, &peer)?;
                    db.add_image(packed, &peer).map_err(|e| e.to_string())
                })
            }),
            MaterializedPayload::Composite(bundle) => {
                let bytes = bundle.bundle().encode().map_err(|e| e.to_string())?;
                persist_confirmed_lazy_paste(&receipt_root, &device_id, &offer, &bytes, || {
                    let mut db = database.blocking_lock();
                    require_durable_storage(&db, &peer)?;
                    db.add_composite_event(
                        bundle.bundle(),
                        None,
                        &peer,
                        Some((&device_id, offer_id, timestamp_ms)),
                    )
                    .map(|_| ())
                    .map_err(|e| e.to_string())
                })
            }
            MaterializedPayload::Files(files) => {
                let batch_id = offer_id.as_hex();
                let expected_total = files.len();
                let entries: Vec<db::HistoryFileInput> = files
                    .iter()
                    .map(|file| db::HistoryFileInput {
                        name: file.name.clone(),
                        size: file.size,
                        data_hash: file.hash.clone(),
                        path: file.path.clone(),
                    })
                    .collect();
                let mut db = database.blocking_lock();
                require_durable_storage(&db, &peer)?;
                db.add_file_batch_with_status(
                    &batch_id,
                    &entries,
                    expected_total,
                    &peer,
                    false,
                    true,
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            }
        }
    })
    .await
    .map_err(|_| "Lazy history persistence worker failed".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tailsync_core::protocol::lazy::{LazyFormatMask, LAZY_OFFER_TTL_MS};

    fn test_lazy_runtime(cooldown: Duration) -> (LazyRuntime, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "tailsync-lazy-test-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db")).unwrap(),
        ));
        let settings = Arc::new(Mutex::new(crypto::Settings::default()));
        let identity = Arc::new(identity::DeviceIdentity::generate_for_test());
        let runtime = LazyRuntime {
            lazy_offers: sync::lazy::LazyOfferStore::new(),
            lazy_clipboard: LazyClipboardManager::with_failed_cooldown(cooldown),
            database,
            receipt_root: root.join("receipts"),
            settings,
            identity,
        };
        (runtime, root)
    }

    fn make_text_offer(byte: u8) -> ClipboardOffer {
        ClipboardOffer {
            offer_id: MessageId([byte; 16]),
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::text(),
            total_bytes: 100_000,
            content_digest: [byte; 32],
            image_dimensions: None,
            files: vec![],
        }
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    async fn register_test_offer(
        runtime: &LazyRuntime,
        transport: &HelperTransport,
        offer: ClipboardOffer,
        source_peer: String,
        source_device_id: String,
        expected_revision: Option<i64>,
        register_timeout: Duration,
    ) -> Result<LazyOfferAckStatus, String> {
        let operation = operation_lock::global()
            .acquire(operation_lock::OperationKey::new(&source_device_id, offer.offer_id.as_hex()))
            .await?;
        register_offer_with_session(
            runtime,
            transport,
            RegistrationRequest {
                offer,
                source_peer,
                source_device_id,
                expected_revision,
                operation: Arc::new(operation),
            },
            register_timeout,
        )
        .await
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn lazy_helper_refuses_general_pasteboard_and_keeps_outbound_capability() {
        let switches = tailsync_core::secure::CapabilitySwitches {
            lazy_clipboard: true,
            ..tailsync_core::secure::CapabilitySwitches::runtime_defaults()
        };
        let advertised = switches.clipboard_advertisement(true);
        assert!(advertised.lazy_clipboard);
        assert!(advertised.lazy_clipboard_receive_disabled);

        let Ok(program) = crate::clipboard_composite::resolve_helper_path() else {
            return;
        };
        let mut helper = TokioCommand::new(program)
            .arg("--lazy-serve")
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = helper.stdin.take().unwrap();
        let status = timeout(Duration::from_secs(2), helper.wait()).await.unwrap().unwrap();
        drop(input);
        assert_eq!(status.code(), Some(64));
    }

    #[cfg(target_os = "macos")]
    async fn silent_helper(runtime: &LazyRuntime) -> (tokio::process::Child, HelperTransport) {
        let mut helper = TokioCommand::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let transport = HelperTransport {
            stdin: Arc::new(Mutex::new(helper.stdin.take().unwrap())),
            registrations: Arc::new(HelperRegistrations {
                id: NEXT_HELPER_SESSION.fetch_add(1, Ordering::Relaxed),
                manager: runtime.lazy_clipboard.clone(),
                open: StdMutex::new(true),
                pending_registers: Arc::new(StdMutex::new(VecDeque::new())),
            }),
        };
        (helper, transport)
    }

    #[cfg(target_os = "macos")]
    async fn retry_register_with_ack(runtime: &LazyRuntime, offer: ClipboardOffer) {
        let (mut helper, transport) = silent_helper(runtime).await;
        let (status, ()) = tokio::join!(
            register_test_offer(
                runtime, &transport, offer.clone(), "peer".into(), "source".into(), Some(8), REGISTER_TIMEOUT,
            ),
            async {
                timeout(REGISTER_TIMEOUT, async {
                    let echo = helper.stdout.as_mut().unwrap();
                    assert_eq!(echo.read_u8().await.unwrap(), 6);
                    let len = echo.read_u32().await.unwrap() as usize;
                    let mut body = vec![0; len];
                    echo.read_exact(&mut body).await.unwrap();
                    let registration_id = u64::from_be_bytes(body[..8].try_into().unwrap());
                    assert_eq!(&body[8..24], &offer.offer_id.0);
                    assert!(dispatch_registered_event(
                        &transport.registrations.pending_registers,
                        registration_id,
                        offer.offer_id,
                        LazyRegisterStatus::Ok,
                        9,
                    ));
                }).await.unwrap();
            }
        );
        assert_eq!(status.unwrap(), LazyOfferAckStatus::Accepted);
        helper.kill().await.unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn lazy_register_retries_after_stale_session_or_broken_first_write() {
        let (runtime, root) = test_lazy_runtime(Duration::from_millis(10));
        for (byte, closed) in [(0x53, true), (0x54, false)] {
            let (mut helper, transport) = silent_helper(&runtime).await;
            if closed {
                transport.registrations.close();
            }
            helper.kill().await.unwrap();
            let offer = make_text_offer(byte);
            let result = register_test_offer(
                &runtime, &transport, offer.clone(), "peer".into(), "source".into(), Some(7), REGISTER_TIMEOUT,
            ).await;
            assert!(result.unwrap_err().contains(crate::protocol::TEMPORARY_PRESSURE_MARKER));
            assert!(transport.registrations.pending_registers.lock().unwrap().is_empty());
            retry_register_with_ack(&runtime, offer).await;
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn lazy_register_retries_after_deadline_with_detached_journal_worker() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                let (runtime, root) = test_lazy_runtime(Duration::from_millis(10));
                let (mut helper, transport) = silent_helper(&runtime).await;
                let (started_tx, started_rx) = oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let blocker = tokio::task::spawn_blocking(move || {
                    started_tx.send(()).unwrap();
                    let _ = release_rx.recv();
                });
                started_rx.await.unwrap();

                let offer = make_text_offer(0x55);
                let deadline = Duration::from_millis(50);
                let result = register_test_offer(
                    &runtime, &transport, offer.clone(), "peer".into(), "source".into(), Some(7), deadline,
                ).await;
                assert!(result.unwrap_err().contains("registration journal: deadline exceeded"));
                let key = operation_lock::OperationKey::new("source", offer.offer_id.as_hex());
                assert!(operation_lock::global().acquire_with_timeout(key, deadline).await.is_err());
                release_tx.send(()).unwrap();
                blocker.await.unwrap();
                let mut byte = [0];
                let echo = helper.stdout.as_mut().unwrap();
                assert!(timeout(deadline, echo.read_exact(&mut byte)).await.is_err());
                helper.kill().await.unwrap();
                retry_register_with_ack(&runtime, offer).await;
                std::fs::remove_dir_all(root).unwrap();
            });
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn lazy_register_with_lost_ack_cannot_write_again_after_session_restart() {
        let (mut runtime, root) = test_lazy_runtime(Duration::from_millis(10));
        let (mut first, transport) = silent_helper(&runtime).await;
        let offer = make_text_offer(0x52);
        let result = register_test_offer(
            &runtime, &transport, offer.clone(), "peer".into(), "source".into(), Some(7), Duration::from_millis(300),
        ).await;
        assert!(result.unwrap_err().contains(crate::protocol::TEMPORARY_PRESSURE_MARKER));
        let mut first_byte = [0];
        timeout(Duration::from_secs(1), first.stdout.as_mut().unwrap().read_exact(&mut first_byte)).await.unwrap().unwrap();
        assert_eq!(first_byte[0], 6);
        first.kill().await.unwrap();

        runtime.lazy_clipboard = LazyClipboardManager::new();
        let (mut restarted, transport) = silent_helper(&runtime).await;
        for _ in 0..2 {
            let result = register_test_offer(
                &runtime, &transport, offer.clone(), "peer".into(), "source".into(), Some(8), REGISTER_TIMEOUT,
            ).await.unwrap();
            assert_eq!(result, LazyOfferAckStatus::Superseded);
        }
        assert!(timeout(Duration::from_millis(100), restarted.stdout.as_mut().unwrap().read_exact(&mut first_byte)).await.is_err());
        restarted.kill().await.unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn lazy_reader_cleanup_clears_only_registrations_from_its_session() {
        let (runtime, root) = test_lazy_runtime(Duration::from_millis(10));
        let manager = &runtime.lazy_clipboard;
        let register = |byte, session_id| {
            manager.begin_registration_with_binding(
                make_text_offer(byte),
                "peer".into(),
                "device".into(),
                [byte; 16],
                Some(NativeRegistrationBinding {
                    session_id,
                    expected_revision: Some(7),
                }),
            )
        };
        let active = register(1, 1);
        let pending = register(2, 1);
        let newer = register(3, 2);
        assert!(manager.commit_registration(active, Some(8)));
        let (tx, mut rx) = oneshot::channel();
        let registrations = Arc::new(HelperRegistrations {
            id: 1,
            manager: manager.clone(),
            open: StdMutex::new(true),
            pending_registers: Arc::new(StdMutex::new(VecDeque::from([PendingRegisterWaiter {
                registration_id: pending,
                offer_id: MessageId([2; 16]),
                tx,
            }]))),
        });
        drop(HelperReaderGuard(registrations.clone()));
        assert!(!manager.is_own_lazy_revision(Some(8)));
        assert!(!manager.commit_registration(pending, Some(9)));
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        assert!(manager.commit_registration(newer, Some(10)));
        registrations.close();
        assert!(manager.is_own_lazy_revision(Some(10)));
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }

    async fn wait_for_history_count(database: &Arc<Mutex<db::HistoryDB>>, expected: usize) {
        for _ in 0..40 {
            let count = database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len();
            if count == expected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    #[tokio::test]
    async fn lazy_paste_timeout_and_render_failure_never_write_history_until_native_confirm() {
        let (runtime, root) = test_lazy_runtime(Duration::from_millis(20));
        let offer = make_text_offer(0x31);
        let reg_id = runtime.lazy_clipboard.install_offer(
            offer.clone(),
            "remote-mac".into(),
            "dev-remote".into(),
            [0x11; 16],
            Some(5),
        );
        let provides: PendingProvides = Arc::new(StdMutex::new(HashMap::new()));

        // 1. Slow fetch exceeding deadline fails and writes 0 history rows.
        let err = materialize_offer_with(
            &runtime,
            reg_id,
            offer.offer_id,
            Instant::now() + Duration::from_millis(60),
            |_offer, _peer, _dev, _deadline| async {
                tokio::time::sleep(Duration::from_millis(220)).await;
                Ok(Arc::new(MaterializedPayload::Text("too-late".into())))
            },
        )
        .await
        .expect_err("slow fetch past deadline must fail");
        assert!(err.contains("timed out"), "unexpected error: {err}");
        tokio::time::sleep(Duration::from_millis(240)).await;
        assert!(runtime
            .database
            .lock()
            .await
            .get_all(None, None, 10, 0)
            .unwrap()
            .is_empty());

        // 2. Fetch succeeds after cooldown, but format rendering fails (or render tail times out,
        //    or helper reports ok=false / discards late result): MUST STILL write 0 history rows!
        let payload = materialize_offer_with(
            &runtime,
            reg_id,
            offer.offer_id,
            Instant::now() + Duration::from_secs(2),
            |_offer, _peer, _dev, _deadline| async {
                Ok(Arc::new(MaterializedPayload::Text(
                    "retry-succeeded".into(),
                )))
            },
        )
        .await
        .expect("retry after cooldown should materialize");
        assert!(matches!(payload.as_ref(), MaterializedPayload::Text(t) if t == "retry-succeeded"));

        // Unsupported format render fails -> no history written.
        assert!(fulfill_provide_request(
            &runtime,
            reg_id,
            offer.offer_id,
            0,
            "org.invalid.unrenderable-format",
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .is_err());

        // Expired deadline at render tail -> rejected, no history written.
        assert!(fulfill_provide_request(
            &runtime,
            reg_id,
            offer.offer_id,
            0,
            if cfg!(target_os = "macos") {
                "public.utf8-plain-text"
            } else {
                "CF_UNICODETEXT"
            },
            Instant::now(),
        )
        .await
        .is_err());

        // Helper reports OS write failed (ok = false) -> no history written.
        record_pending_provide_confirmation(
            &provides,
            101,
            reg_id,
            offer.offer_id,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(!handle_provided_event(
            &runtime,
            &provides,
            101,
            reg_id,
            offer.offer_id,
            false,
        ));
        // Helper discarded a late result (expired confirmation deadline) -> no history written.
        record_pending_provide_confirmation(
            &provides,
            102,
            reg_id,
            offer.offer_id,
            Instant::now() - Duration::from_millis(1),
        );
        assert!(!handle_provided_event(
            &runtime,
            &provides,
            102,
            reg_id,
            offer.offer_id,
            true,
        ));
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            runtime
                .database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .is_empty(),
            "failed render, render-tail timeout, or unconfirmed OS write must not write history"
        );

        // 3. Second paste actually renders in time and helper confirms Provided(ok=true):
        //    writes EXACTLY ONE history row!
        let valid_fmt = if cfg!(target_os = "macos") {
            "public.utf8-plain-text"
        } else {
            "CF_UNICODETEXT"
        };
        let rendered = fulfill_provide_request(
            &runtime,
            reg_id,
            offer.offer_id,
            0,
            valid_fmt,
            Instant::now() + Duration::from_secs(2),
        )
        .await
        .expect("second paste render should succeed");
        assert!(!rendered.is_empty());
        record_pending_provide_confirmation(
            &provides,
            103,
            reg_id,
            offer.offer_id,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(handle_provided_event(
            &runtime,
            &provides,
            103,
            reg_id,
            offer.offer_id,
            true,
        ));
        // A second format confirmation for the same paste must NOT duplicate history.
        record_pending_provide_confirmation(
            &provides,
            104,
            reg_id,
            offer.offer_id,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(!handle_provided_event(
            &runtime,
            &provides,
            104,
            reg_id,
            offer.offer_id,
            true,
        ));

        wait_for_history_count(&runtime.database, 1).await;
        let db = runtime.database.lock().await;
        let rows = db.get_all(None, None, 10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(db.get_data(rows[0].id).unwrap(), b"retry-succeeded");
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn lazy_paste_returns_without_blocking_on_history_db_and_dedups_multi_format() {
        let (runtime, root) = test_lazy_runtime(Duration::from_millis(10));
        let offer = make_text_offer(0x32);
        let reg_id = runtime.lazy_clipboard.install_offer(
            offer.clone(),
            "remote-mac".into(),
            "dev-remote".into(),
            [0x22; 16],
            Some(9),
        );
        let provides: PendingProvides = Arc::new(StdMutex::new(HashMap::new()));

        // Hold the database mutex across the paste callback and native Provided
        // confirmation to prove OS paste rendering does NOT block on SQLite I/O.
        let db_lock = runtime.database.lock().await;
        let fetch_count = Arc::new(AtomicUsize::new(0));
        let r1 = runtime.clone();
        let r2 = runtime.clone();
        let fc1 = fetch_count.clone();
        let fc2 = fetch_count.clone();
        let id = offer.offer_id;

        let t1 = tokio::spawn(async move {
            materialize_offer_with(
                &r1,
                reg_id,
                id,
                Instant::now() + Duration::from_secs(2),
                move |_, _, _, _| async move {
                    fc1.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    Ok(Arc::new(MaterializedPayload::Text("shared-body".into())))
                },
            )
            .await
        });
        let t2 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            materialize_offer_with(
                &r2,
                reg_id,
                id,
                Instant::now() + Duration::from_secs(2),
                move |_, _, _, _| async move {
                    fc2.fetch_add(1, Ordering::SeqCst);
                    Ok(Arc::new(MaterializedPayload::Text("should-not-run".into())))
                },
            )
            .await
        });

        let (res1, res2) = timeout(Duration::from_millis(500), async {
            (t1.await.unwrap(), t2.await.unwrap())
        })
        .await
        .expect("paste callbacks must not block while HistoryDB lock is held");
        assert!(
            matches!(res1.unwrap().as_ref(), MaterializedPayload::Text(t) if t == "shared-body")
        );
        assert!(
            matches!(res2.unwrap().as_ref(), MaterializedPayload::Text(t) if t == "shared-body")
        );
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);

        // Both formats confirm Provided(ok=true) while DB lock is still held:
        // neither blocks, and only the first claims background history persistence.
        record_pending_provide_confirmation(
            &provides,
            201,
            reg_id,
            id,
            Instant::now() + Duration::from_secs(2),
        );
        record_pending_provide_confirmation(
            &provides,
            202,
            reg_id,
            id,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(handle_provided_event(
            &runtime, &provides, 201, reg_id, id, true
        ));
        assert!(!handle_provided_event(
            &runtime, &provides, 202, reg_id, id, true
        ));

        drop(db_lock);
        wait_for_history_count(&runtime.database, 1).await;
        let db = runtime.database.lock().await;
        let rows = db.get_all(None, None, 10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(db.get_data(rows[0].id).unwrap(), b"shared-body");
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn same_offer_id_retry_isolates_timeout_ack_provide_finished_and_clear() {
        let (runtime, root) = test_lazy_runtime(Duration::from_millis(10));
        let offer = make_text_offer(0x71);
        let pending: PendingRegisters = Arc::new(StdMutex::new(VecDeque::new()));

        // Attempt A (reg_a) for `offer.offer_id` starts and times out before helper replies.
        let reg_a = runtime.lazy_clipboard.begin_registration(
            offer.clone(),
            "peer-1".into(),
            "dev-1".into(),
            [0x11; 16],
        );
        let (tx_a, _rx_a) = oneshot::channel();
        pending.lock().unwrap().push_back(PendingRegisterWaiter {
            registration_id: reg_a,
            offer_id: offer.offer_id,
            tx: tx_a,
        });
        pending
            .lock()
            .unwrap()
            .retain(|entry| entry.registration_id != reg_a);
        runtime.lazy_clipboard.abort_registration(reg_a);

        // Retry A' (reg_a_prime) for the EXACT SAME `offer.offer_id` registers.
        let reg_a_prime = runtime.lazy_clipboard.begin_registration(
            offer.clone(),
            "peer-1".into(),
            "dev-1".into(),
            [0x22; 16],
        );
        assert_ne!(reg_a, reg_a_prime);
        let (tx_a_prime, rx_a_prime) = oneshot::channel();
        pending.lock().unwrap().push_back(PendingRegisterWaiter {
            registration_id: reg_a_prime,
            offer_id: offer.offer_id,
            tx: tx_a_prime,
        });

        // 1. Late Registered(Ok) for timed-out A (reg_a, same offer_id) arrives:
        //    MUST NOT match A' waiter and MUST NOT commit A!
        assert!(!dispatch_registered_event(
            &pending,
            reg_a,
            offer.offer_id,
            LazyRegisterStatus::Ok,
            50,
        ));
        assert!(!runtime.lazy_clipboard.commit_registration(reg_a, Some(50)));
        assert!(runtime.lazy_clipboard.active_instance().is_none());

        // 2. Only A's own Registered(Ok) matches and commits A'!
        assert!(dispatch_registered_event(
            &pending,
            reg_a_prime,
            offer.offer_id,
            LazyRegisterStatus::Ok,
            51,
        ));
        let (status, rev) = rx_a_prime.await.unwrap();
        assert_eq!(status, LazyRegisterStatus::Ok);
        assert!(runtime
            .lazy_clipboard
            .commit_registration(reg_a_prime, Some(rev)));
        assert_eq!(
            runtime.lazy_clipboard.active_instance().unwrap().0,
            reg_a_prime
        );

        // 3. Stale Provide(reg_a, offer_id) from old instance A is rejected!
        assert!(matches!(
            runtime
                .lazy_clipboard
                .begin_fetch_or_wait_for_instance(reg_a, offer.offer_id),
            FetchClaim::Unavailable(_)
        ));

        // 4. Stale Finished(reg_a, offer_id) / Clear(reg_a, offer_id) MUST NOT clear A'!
        runtime
            .lazy_clipboard
            .clear_if_matching_instance(reg_a, offer.offer_id);
        assert_eq!(
            runtime.lazy_clipboard.active_instance().unwrap().0,
            reg_a_prime
        );

        // 5. A' remains fully pasteable and persists history once!
        let materialized = materialize_offer_with(
            &runtime,
            reg_a_prime,
            offer.offer_id,
            Instant::now() + Duration::from_secs(2),
            |_offer, _peer, _dev, _deadline| async {
                Ok(Arc::new(MaterializedPayload::Text("a-prime-ok".into())))
            },
        )
        .await
        .expect("A' must remain pasteable");
        assert!(matches!(materialized.as_ref(), MaterializedPayload::Text(t) if t == "a-prime-ok"));
        let provides: PendingProvides = Arc::new(StdMutex::new(HashMap::new()));
        record_pending_provide_confirmation(
            &provides,
            301,
            reg_a_prime,
            offer.offer_id,
            Instant::now() + Duration::from_secs(2),
        );
        assert!(handle_provided_event(
            &runtime,
            &provides,
            301,
            reg_a_prime,
            offer.offer_id,
            true,
        ));
        wait_for_history_count(&runtime.database, 1).await;

        // 6. User later copies locally (supersede_local), then sender reconnects
        //    and retries the same (dev-1, offer_id): idempotency returns Accepted
        //    WITHOUT reinstalling the offer or overwriting the user's new copy!
        let _ = runtime.lazy_clipboard.supersede_local();
        assert!(runtime.lazy_clipboard.active_instance().is_none());
        assert_eq!(
            runtime
                .lazy_clipboard
                .prior_terminal_status("dev-1", offer.offer_id),
            Some(LazyOfferAckStatus::Accepted)
        );
        // Even if a duplicate claim were attempted, history stays at 1 row.
        assert_eq!(
            runtime
                .database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_lazy_serve_promises_formats_and_fetches_only_on_paste() {
        let Ok(program) = crate::clipboard_composite::resolve_helper_path() else {
            return;
        };
        let pasteboard_name = format!(
            "tailsync-probe.lazy-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        );
        let mut child = TokioCommand::new(&program)
            .args(["--pasteboard", &pasteboard_name, "--lazy-serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn macOS clipboard-helper --lazy-serve");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();

        let registration_id = 7u64;
        let offer_id = MessageId([0x5a; 16]);
        let token = [0xa5; 16];
        let register = LazyHelperCommand::Register {
            registration_id,
            offer_id,
            token,
            expected_revision: -1,
            item_count: 1,
            formats: vec!["public.utf8-plain-text".into()],
        }
        .encode()
        .unwrap();
        stdin.write_all(&register).await.unwrap();
        stdin.flush().await.unwrap();

        // Read Registered reply bound to registration_id.
        let mut header = [0u8; 5];
        stdout.read_exact(&mut header).await.unwrap();
        let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let mut body = vec![0u8; len];
        stdout.read_exact(&mut body).await.unwrap();
        let event = LazyHelperEvent::decode_body(header[0], &body).unwrap();
        assert!(matches!(
            event,
            LazyHelperEvent::Registered {
                registration_id: 7,
                status: LazyRegisterStatus::Ok,
                ..
            }
        ));

        // TailSync's own --read-archive MUST see the lazy marker and return
        // Suppressed WITHOUT triggering a Provide callback!
        let probe_program = program.clone();
        let probe_pb = pasteboard_name.clone();
        let archive_bytes = tokio::task::spawn_blocking(move || {
            std::process::Command::new(probe_program)
                .args(["--pasteboard", &probe_pb, "--read-archive"])
                .output()
                .expect("run --read-archive")
                .stdout
        })
        .await
        .unwrap();
        let archive =
            tailsync_core::protocol::native_archive::NativeArchive::decode(&archive_bytes).unwrap();
        assert_eq!(
            archive.original.state,
            tailsync_core::protocol::native_clipboard::SnapshotState::Suppressed
        );

        // Simulate a real macOS app pasting (reading `public.utf8-plain-text`),
        // and verify helper emits Provide(reg=7) followed by Provided(reg=7, ok=true).
        let provide_calls = Arc::new(AtomicUsize::new(0));
        let provided_ok_calls = Arc::new(AtomicUsize::new(0));
        let provide_calls_for_server = provide_calls.clone();
        let provided_ok_for_server = provided_ok_calls.clone();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let server_task = tokio::spawn(async move {
            let mut h = [0u8; 5];
            stdout.read_exact(&mut h).await.unwrap();
            let l = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
            let mut b = vec![0u8; l];
            stdout.read_exact(&mut b).await.unwrap();
            let ev = LazyHelperEvent::decode_body(h[0], &b).unwrap();
            let got_req_id = match ev {
                LazyHelperEvent::Provide {
                    req_id,
                    registration_id: got_reg,
                    offer_id: got_id,
                    format,
                    ..
                } => {
                    assert_eq!(got_reg, registration_id);
                    assert_eq!(got_id, offer_id);
                    assert_eq!(format, "public.utf8-plain-text");
                    provide_calls_for_server.fetch_add(1, Ordering::SeqCst);
                    let reply = LazyHelperCommand::ProvideResult {
                        req_id,
                        ok: true,
                        body: b"lazy-paste-delivered!".to_vec(),
                    }
                    .encode()
                    .unwrap();
                    stdin.write_all(&reply).await.unwrap();
                    stdin.flush().await.unwrap();
                    req_id
                }
                other => panic!("expected Provide event, got {other:?}"),
            };
            // Helper MUST emit native Provided(ok=true) after item.setString succeeds.
            stdout.read_exact(&mut h).await.unwrap();
            let l = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
            let mut b = vec![0u8; l];
            stdout.read_exact(&mut b).await.unwrap();
            let confirm = LazyHelperEvent::decode_body(h[0], &b).unwrap();
            assert_eq!(
                confirm,
                LazyHelperEvent::Provided {
                    req_id: got_req_id,
                    registration_id,
                    offer_id,
                    ok: true,
                }
            );
            provided_ok_for_server.fetch_add(1, Ordering::SeqCst);

            let _ = done_rx.await;
            let shutdown = LazyHelperCommand::Shutdown.encode().unwrap();
            let _ = stdin.write_all(&shutdown).await;
            let _ = stdin.flush().await;
        });

        let pb_for_paste = pasteboard_name.clone();
        let pasted = tokio::task::spawn_blocking(move || {
            let script = format!(
                "import AppKit; let pb = NSPasteboard(name: NSPasteboard.Name({pb_for_paste:?})); print(pb.string(forType: .string) ?? \"\", terminator: \"\")"
            );
            let out = std::process::Command::new("swift")
                .args(["-e", &script])
                .output()
                .expect("run external swift paste probe");
            assert!(
                out.status.success(),
                "paste probe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        })
        .await
        .unwrap();

        let _ = done_tx.send(());
        server_task.await.unwrap();
        let _ = child.kill().await;
        assert_eq!(provide_calls.load(Ordering::SeqCst), 1);
        assert_eq!(provided_ok_calls.load(Ordering::SeqCst), 1);
        assert_eq!(pasted, "lazy-paste-delivered!");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_lazy_png_offer_provides_tiff_on_demand() {
        async fn compile_swift_probe(source: &std::path::Path, binary: &std::path::Path) {
            let output = timeout(
                Duration::from_secs(120),
                TokioCommand::new("swiftc")
                    .arg(source)
                    .arg("-o")
                    .arg(binary)
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .expect("Swift probe compilation timed out")
            .expect("run swiftc for clipboard probe");
            assert!(
                output.status.success(),
                "failed to compile {}: {}",
                source.display(),
                String::from_utf8_lossy(&output.stderr),
            );
        }

        async fn read_helper_event(stdout: &mut tokio::process::ChildStdout) -> LazyHelperEvent {
            let mut header = [0; 5];
            stdout.read_exact(&mut header).await.unwrap();
            let bytes = u32::from_be_bytes(header[1..].try_into().unwrap());
            let mut body = vec![0; bytes as usize];
            stdout.read_exact(&mut body).await.unwrap();
            LazyHelperEvent::decode_body(header[0], &body).unwrap()
        }

        let probe_id = format!("tailsync-probe.lazy-tiff-{:016x}", rand::random::<u64>());
        let probe_dir = std::env::temp_dir().join(&probe_id);
        std::fs::create_dir(&probe_dir).unwrap();
        let helper_binary = probe_dir.join("clipboard-helper");
        let reader_source = probe_dir.join("reader.swift");
        let reader_binary = probe_dir.join("reader");
        std::fs::write(
            &reader_source,
            format!(
                "import AppKit; let pb = NSPasteboard(name: NSPasteboard.Name({probe_id:?})); guard let bytes = pb.data(forType: .tiff) else {{ exit(1) }}; FileHandle.standardOutput.write(bytes)"
            ),
        )
        .unwrap();
        compile_swift_probe(
            std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/clipboard-helper.swift")),
            &helper_binary,
        )
        .await;
        compile_swift_probe(&reader_source, &reader_binary).await;

        let mut helper = TokioCommand::new(&helper_binary)
            .args(["--pasteboard", &probe_id, "--lazy-serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn().unwrap();
        let mut stdin = helper.stdin.take().unwrap();
        let mut stdout = helper.stdout.take().unwrap();
        let offer_id = MessageId([16; 16]);
        let registration = LazyHelperCommand::Register {
            registration_id: 1,
            offer_id,
            token: [22; 16],
            expected_revision: -1,
            item_count: 1,
            formats: vec!["public.png".into()],
        }.encode().unwrap();
        stdin.write_all(&registration).await.unwrap();
        assert!(matches!(
            timeout(Duration::from_secs(15), read_helper_event(&mut stdout)).await.unwrap(),
            LazyHelperEvent::Registered { status: LazyRegisterStatus::Ok, .. },
        ));

        let reader = tokio::spawn(async move {
            TokioCommand::new(reader_binary)
                .kill_on_drop(true)
                .output()
                .await
                .expect("run TIFF paste probe")
        });
        let LazyHelperEvent::Provide { req_id, format, .. } =
            timeout(Duration::from_secs(10), read_helper_event(&mut stdout)).await.unwrap()
        else { panic!("TIFF paste must request the promised PNG body") };
        assert_eq!(format, "public.png");
        let png = tailsync_core::composite::packed_to_png(2, 1, &[0, 255, 0, 255, 0, 0, 255, 255]).unwrap();
        let response = LazyHelperCommand::ProvideResult { req_id, ok: true, body: png }.encode().unwrap();
        stdin.write_all(&response).await.unwrap();

        let output = timeout(Duration::from_secs(10), reader).await.unwrap().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let image = tailsync_core::protocol::image::probe(&output.stdout).unwrap();
        assert_eq!(image.kind, tailsync_core::protocol::image::ImageKind::Tiff);
        assert_eq!((image.width, image.height), (2, 1));
        assert!(matches!(
            timeout(Duration::from_secs(5), read_helper_event(&mut stdout)).await.unwrap(),
            LazyHelperEvent::Provided { ok: true, .. },
        ));
        stdin.write_all(&LazyHelperCommand::Shutdown.encode().unwrap()).await.unwrap();
        std::fs::remove_dir_all(probe_dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_lazy_concurrent_register_failure_preserves_active_offer_and_targeted_clear() {
        let Ok(program) = crate::clipboard_composite::resolve_helper_path() else {
            return;
        };
        let (mut runtime, root) = test_lazy_runtime(Duration::from_millis(10));
        runtime.database = Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap()));
        let pasteboard_name = format!(
            "tailsync-probe.lazy-race-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        );
        let mut session = spawn_helper_process(&program, Some(&pasteboard_name), runtime.clone())
            .expect("spawn helper session");
        let transport = HelperTransport {
            stdin: session.stdin.clone(),
            registrations: session.registrations.clone(),
        };

        let copy = "offer-A-still-alive";
        let mut offer_a = make_text_offer(0x61);
        offer_a.total_bytes = copy.len() as u64;
        offer_a.content_digest = *blake3::hash(copy.as_bytes()).as_bytes();
        let offer_b = make_text_offer(0x62);
        let offer_c = make_text_offer(0x63);

        // 1. Register A unconditionally -> Accepted.
        let status_a = register_test_offer(
            &runtime,
            &transport,
            offer_a.clone(),
            "mac-a".into(),
            "dev-a".into(),
            None,
            REGISTER_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(status_a, LazyOfferAckStatus::Accepted);
        let (reg_a, active_a, _) = runtime.lazy_clipboard.active_instance().unwrap();
        assert_eq!(active_a.offer_id, offer_a.offer_id);

        // 2. Register B with a stale expected_revision -> Superseded, and A MUST stay active!
        let status_b = register_test_offer(
            &runtime,
            &transport,
            offer_b.clone(),
            "mac-b".into(),
            "dev-b".into(),
            Some(999_999),
            REGISTER_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(status_b, LazyOfferAckStatus::Superseded);
        assert_eq!(runtime.lazy_clipboard.active_instance().unwrap().0, reg_a);

        // Pre-materialize A in manager so an external macOS paste proves A is still live on NSPasteboard!
        match runtime
            .lazy_clipboard
            .begin_fetch_or_wait_for_instance(reg_a, offer_a.offer_id)
        {
            FetchClaim::Leader {
                registration_id,
                notifier,
                ..
            } => {
                assert!(runtime.lazy_clipboard.finish_fetch(
                    registration_id,
                    offer_a.offer_id,
                    Ok(Arc::new(MaterializedPayload::Text(copy.into()))),
                    notifier,
                ));
            }
            _ => panic!("offer A must remain claimable after offer B was superseded"),
        }
        let pb_for_paste = pasteboard_name.clone();
        let pasted_a = tokio::task::spawn_blocking(move || {
            let script = format!(
                "import AppKit; let pb = NSPasteboard(name: NSPasteboard.Name({pb_for_paste:?})); print(pb.string(forType: .string) ?? \"\", terminator: \"\")"
            );
            let out = std::process::Command::new("swift")
                .args(["-e", &script])
                .output()
                .expect("paste offer A");
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(pasted_a, copy);
        timeout(Duration::from_secs(5), async {
            while !tailsync_core::peer::lazy_history::has_confirmed(&runtime.receipt_root).unwrap() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("native helper confirmation must reach durable staging");
        let mut database = runtime.database.lock().await;
        assert!(database.get_all(None, None, 10, 0).unwrap().is_empty());
        *database = db::HistoryDB::open_isolated_for_test(&root.join("recovered-db")).unwrap();
        drop(database);
        schedule_pending_history_recovery(runtime.clone());
        wait_for_history_count(&runtime.database, 1).await;
        let database = runtime.database.lock().await;
        let rows = database.get_all(None, None, 10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(database.get_data(rows[0].id).unwrap(), copy.as_bytes());
        drop(database);

        // 3. Two back-to-back concurrent Register calls (B2 with new offer_id and C) BOTH get
        //    terminal outcomes, and a late Clear for A (reg_a) does NOT clear the active winner!
        let offer_b2 = make_text_offer(0x64);
        let r_b = register_test_offer(
            &runtime,
            &transport,
            offer_b2.clone(),
            "mac-b".into(),
            "dev-b".into(),
            None,
            REGISTER_TIMEOUT,
        );
        let r_c = register_test_offer(
            &runtime,
            &transport,
            offer_c.clone(),
            "mac-c".into(),
            "dev-c".into(),
            None,
            REGISTER_TIMEOUT,
        );
        let (st_b, st_c) = tokio::join!(r_b, r_c);
        let st_b = st_b.unwrap();
        let st_c = st_c.unwrap();
        assert!(matches!(
            st_b,
            LazyOfferAckStatus::Accepted | LazyOfferAckStatus::Superseded
        ));
        assert!(matches!(
            st_c,
            LazyOfferAckStatus::Accepted | LazyOfferAckStatus::Superseded
        ));
        let (winner_reg, winner_offer, _) = runtime.lazy_clipboard.active_instance().unwrap();
        assert!(
            winner_offer.offer_id == offer_b2.offer_id || winner_offer.offer_id == offer_c.offer_id
        );

        // Sending a late Clear for old instance A (reg_a) must NOT clear the active winner.
        send_targeted_clear(&session.stdin, reg_a, offer_a.offer_id).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            runtime.lazy_clipboard.active_instance().unwrap().0,
            winner_reg
        );

        // Retrying already-accepted offer A from dev-a returns Accepted idempotently
        // WITHOUT overwriting the active winner on the pasteboard!
        let retry_a = register_test_offer(
            &runtime,
            &transport,
            offer_a.clone(),
            "mac-a".into(),
            "dev-a".into(),
            None,
            REGISTER_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(retry_a, LazyOfferAckStatus::Accepted);
        assert_eq!(
            runtime.lazy_clipboard.active_instance().unwrap().0,
            winner_reg
        );

        session.child.kill().await.unwrap();
        timeout(REGISTER_TIMEOUT, &mut session.reader_task)
            .await
            .expect("helper reader must finish after child exit")
            .unwrap();
        assert!(runtime.lazy_clipboard.active_instance().is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn lazy_history_db_failure_releases_claim_without_version_bump_and_recovers_on_retry() {
        let (runtime, root) = test_lazy_runtime(Duration::from_secs(2));
        let offer = make_text_offer(0x71);
        let reg = runtime.lazy_clipboard.install_offer(
            offer.clone(),
            "mac-peer".into(),
            "dev-history-retry".into(),
            [0x71; 16],
            Some(10),
        );
        match runtime
            .lazy_clipboard
            .begin_fetch_or_wait_for_instance(reg, offer.offer_id)
        {
            FetchClaim::Leader { notifier, .. } => {
                assert!(runtime.lazy_clipboard.finish_fetch(
                    reg,
                    offer.offer_id,
                    Ok(Arc::new(MaterializedPayload::Text(
                        "recoverable-history-payload".into()
                    ))),
                    notifier,
                ));
            }
            _ => panic!("expected leader fetch"),
        }

        // 1. First persistence attempt fails deterministically: claim MUST be released back to
        //    NotStarted, version MUST NOT be bumped, and 0 rows are written.
        let bumps = Arc::new(AtomicUsize::new(0));
        let claim_1 = runtime
            .lazy_clipboard
            .claim_history_persistence(reg, offer.offer_id)
            .expect("initial claim must succeed");
        // While claim_1 is InProgress, a concurrent claim MUST be rejected (no double write).
        assert!(
            runtime
                .lazy_clipboard
                .claim_history_persistence(reg, offer.offer_id)
                .is_none(),
            "concurrent claim while InProgress must be rejected"
        );
        let bumps_for_fail = bumps.clone();
        let failed = persist_claimed_history_with_retry(
            runtime.lazy_clipboard.clone(),
            claim_1,
            1,
            Duration::ZERO,
            |_offer, _payload, _peer, _dev| async { Err("simulated sqlite busy".into()) },
            move || {
                bumps_for_fail.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert!(!failed);
        assert_eq!(
            bumps.load(Ordering::SeqCst),
            0,
            "failed DB persistence must NOT bump clipboard version"
        );
        assert_eq!(
            runtime
                .database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            0
        );

        // 2. Failed or overdue Provided events still MUST NOT claim or write history.
        let pending_provides: PendingProvides = Arc::new(StdMutex::new(HashMap::new()));
        record_pending_provide_confirmation(
            &pending_provides,
            101,
            reg,
            offer.offer_id,
            Instant::now() + Duration::from_secs(5),
        );
        assert!(!handle_provided_event(
            &runtime,
            &pending_provides,
            101,
            reg,
            offer.offer_id,
            false,
        ));
        record_pending_provide_confirmation(
            &pending_provides,
            102,
            reg,
            offer.offer_id,
            Instant::now() - Duration::from_millis(5),
        );
        assert!(!handle_provided_event(
            &runtime,
            &pending_provides,
            102,
            reg,
            offer.offer_id,
            true,
        ));

        // 3. Subsequent timely retry recovers: attempt 1 fails transiently, attempt 2 succeeds ->
        //    commits once, writes exactly 1 row, bumps version once, and blocks any further claims!
        let claim_2 = runtime
            .lazy_clipboard
            .claim_history_persistence(reg, offer.offer_id)
            .expect("released claim must be re-claimable on next timely paste");
        let attempt_counter = Arc::new(AtomicUsize::new(0));
        let attempts_for_cb = attempt_counter.clone();
        let db_for_cb = runtime.database.clone();
        let receipt_root_for_cb = runtime.receipt_root.clone();
        let bumps_for_ok = bumps.clone();
        let recovered = persist_claimed_history_with_retry(
            runtime.lazy_clipboard.clone(),
            claim_2,
            2,
            Duration::from_millis(5),
            move |offer, payload, peer, dev| {
                let attempts = attempts_for_cb.clone();
                let db = db_for_cb.clone();
                let receipt_root = receipt_root_for_cb.clone();
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                        return Err("transient sqlite lock".into());
                    }
                    persist_materialized_history(&db, &receipt_root, &offer, payload, &peer, &dev).await
                }
            },
            move || {
                bumps_for_ok.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert!(recovered);
        assert_eq!(attempt_counter.load(Ordering::SeqCst), 2);
        let receipt = tailsync_core::peer::effect_journal::EffectJournal::open(&runtime.receipt_root)
            .unwrap()
            .lookup("dev-history-retry", &offer.offer_id.as_hex())
            .unwrap()
            .expect("confirmed paste must be settled on disk");
        assert!(receipt.completed);
        assert_eq!(
            bumps.load(Ordering::SeqCst),
            1,
            "clipboard version must bump exactly once on durable DB commit"
        );
        assert_eq!(
            runtime
                .database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );
        assert!(
            runtime
                .lazy_clipboard
                .claim_history_persistence(reg, offer.offer_id)
                .is_none(),
            "committed history claim must never write a duplicate row on subsequent pastes"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ts_lazy_03_degraded_ram_history_db_never_settles_durable_receipt() {
        let (mut runtime, root) = test_lazy_runtime(Duration::from_secs(2));
        runtime.database = Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap()));
        let offer = make_text_offer(0x81);
        let payload = Arc::new(MaterializedPayload::Text("ram-only-must-not-settle".into()));

        let err = persist_materialized_history(
            &runtime.database,
            &runtime.receipt_root,
            &offer,
            payload.clone(),
            "remote-peer",
            "dev-ram-fallback",
        )
        .await
        .expect_err("degraded RAM-only HistoryDB must refuse durable settlement");
        assert!(
            tailsync_core::peer::delivery::peer_error_is_temporary(&err),
            "unavailable storage error must be retryable: {err}"
        );
        // EffectJournal must remain unresolved (NOT completed / NOT legacy_received),
        // so a restart + resend after storage recovers can still save history.
        let journal =
            tailsync_core::peer::effect_journal::EffectJournal::open(&runtime.receipt_root)
                .unwrap();
        let record = journal
            .lookup("dev-ram-fallback", &offer.offer_id.as_hex())
            .unwrap()
            .expect("write-ahead claim exists on disk");
        assert!(!record.completed, "RAM fallback must NEVER mark receipt completed");
        assert!(
            runtime
                .database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .is_empty(),
            "must not silently write into degraded RAM store"
        );

        // Once disk storage is available again, the same event settles durably once.
        let disk_db = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db-recovered")).unwrap(),
        ));
        persist_materialized_history(
            &disk_db,
            &runtime.receipt_root,
            &offer,
            payload,
            "remote-peer",
            "dev-ram-fallback",
        )
        .await
        .expect("recovered disk storage must persist and settle");
        assert_eq!(disk_db.lock().await.get_all(None, None, 10, 0).unwrap().len(), 1);
        let settled =
            tailsync_core::peer::effect_journal::EffectJournal::open(&runtime.receipt_root)
                .unwrap()
                .lookup("dev-ram-fallback", &offer.offer_id.as_hex())
                .unwrap()
                .unwrap();
        assert!(settled.completed);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ts_lazy_06_write_ahead_claim_commits_before_provide_result_leaves_daemon() {
        let (runtime, root) = test_lazy_runtime(Duration::from_secs(2));
        let body = "pasted-before-crash";
        let mut offer = make_text_offer(0x82);
        offer.total_bytes = body.len() as u64;
        offer.content_digest = *blake3::hash(body.as_bytes()).as_bytes();
        let reg = runtime.lazy_clipboard.install_offer(
            offer.clone(),
            "remote-peer".into(),
            "dev-crash-boundary".into(),
            [0x82; 16],
            Some(22),
        );
        match runtime
            .lazy_clipboard
            .begin_fetch_or_wait_for_instance(reg, offer.offer_id)
        {
            FetchClaim::Leader { notifier, .. } => {
                assert!(runtime.lazy_clipboard.finish_fetch(
                    reg,
                    offer.offer_id,
                    Ok(Arc::new(MaterializedPayload::Text(body.into()))),
                    notifier,
                ));
            }
            _ => panic!("expected leader fetch"),
        }

        // Fulfill format bytes — strictly BEFORE sending ProvideResult { ok: true }
        // to the helper or receiving Provided { ok: true }, the durable journal claim
        // MUST ALREADY be committed on disk.
        let fmt = if cfg!(target_os = "macos") {
            "public.utf8-plain-text"
        } else {
            "CF_UNICODETEXT"
        };
        let (rendered, source) = prepare_provide_request(
            &runtime,
            reg,
            offer.offer_id,
            0,
            fmt,
            Instant::now() + Duration::from_secs(5),
            true,
        )
        .await
        .expect("fulfill_provide_request must succeed");
        assert!(!rendered.is_empty());

        // Simulate immediate process crash before Provided / background persistence runs:
        // a fresh post-restart LazyClipboardManager querying the on-disk EffectJournal
        // sees an unresolved durable claim and refuses to re-register over a new local copy.
        let journal =
            tailsync_core::peer::effect_journal::EffectJournal::open(&runtime.receipt_root)
                .unwrap();
        let record = journal
            .lookup("dev-crash-boundary", &offer.offer_id.as_hex())
            .unwrap()
            .expect("write-ahead durable claim must already exist on disk before ProvideResult");
        assert!(!record.completed);
        let path = root.join("db-restarted");
        let mut db = db::HistoryDB::open_isolated_for_test(&path).unwrap();
        assert_eq!(
            tailsync_core::peer::lazy_history::recover(&runtime.receipt_root, &mut db).unwrap(),
            0
        );
        tailsync_core::peer::lazy_history::confirm(&runtime.receipt_root, &source, offer.offer_id)
            .unwrap();
        drop(db);
        let mut db = db::HistoryDB::open_with_policy_for_probe(&path, db::MigrationPolicy::LegacyOnly)
            .unwrap();
        assert_eq!(
            tailsync_core::peer::lazy_history::recover(&runtime.receipt_root, &mut db).unwrap(),
            1
        );
        let rows = db.get_all(None, None, 10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(db.get_data(rows[0].id).unwrap(), body.as_bytes());

        let restarted_mgr = LazyClipboardManager::new();
        let disposition = restarted_mgr.evaluate_offer_arrival(
            "dev-crash-boundary",
            offer.offer_id,
            false,
            tailsync_core::peer::effect_journal::DurableReceiptStatus::InFlightOrUnresolved,
        );
        assert!(matches!(
            disposition,
            tailsync_core::sync::lazy::LazyOfferArrivalDisposition::DurableInFlightOrUnresolved
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ts_lazy_07_deferred_history_recovery_persists_without_second_render_callback() {
        let (mut runtime, root) = test_lazy_runtime(Duration::from_secs(2));
        // Start with unavailable storage so immediate post-paste retries exhaust.
        runtime.database = Arc::new(Mutex::new(db::HistoryDB::new_unavailable().unwrap()));
        let offer = make_text_offer(0x83);
        let reg = runtime.lazy_clipboard.install_offer(
            offer.clone(),
            "win-peer".into(),
            "dev-deferred-recovery".into(),
            [0x83; 16],
            Some(33),
        );
        match runtime
            .lazy_clipboard
            .begin_fetch_or_wait_for_instance(reg, offer.offer_id)
        {
            FetchClaim::Leader { notifier, .. } => {
                assert!(runtime.lazy_clipboard.finish_fetch(
                    reg,
                    offer.offer_id,
                    Ok(Arc::new(MaterializedPayload::Text(
                        "materialized-once-on-windows".into()
                    ))),
                    notifier,
                ));
            }
            _ => panic!("expected leader fetch"),
        }

        // Native single-format render succeeded -> claim fails immediately -> deferred.
        let claim = runtime
            .lazy_clipboard
            .claim_history_persistence(reg, offer.offer_id)
            .expect("initial history claim");
        let backup = claim.clone();
        let saved = persist_claimed_history_with_retry(
            runtime.lazy_clipboard.clone(),
            claim,
            1,
            Duration::ZERO,
            {
                let db = runtime.database.clone();
                let root = runtime.receipt_root.clone();
                move |offer, payload, peer, dev| {
                    let db = db.clone();
                    let root = root.clone();
                    async move {
                        persist_materialized_history(&db, &root, &offer, payload, &peer, &dev).await
                    }
                }
            },
            || {},
        )
        .await;
        assert!(!saved);
        runtime.lazy_clipboard.defer_history_persistence(backup);
        assert!(runtime.lazy_clipboard.has_pending_history_recovery());

        // Even if the user copies something new (clearing `active`) and Win32 NEVER
        // emits another WM_RENDERFORMAT / Provided callback:
        let _ = runtime.lazy_clipboard.supersede_local();
        assert!(runtime.lazy_clipboard.active_instance().is_none());

        // Storage recovers -> deferred recovery persists exactly one history row.
        runtime.database = Arc::new(Mutex::new(
            db::HistoryDB::open_isolated_for_test(&root.join("db-restored")).unwrap(),
        ));
        assert_eq!(drain_pending_history_recovery_once(&runtime).await, 1);
        assert!(!runtime.lazy_clipboard.has_pending_history_recovery());
        assert_eq!(
            runtime
                .database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );
        // Running recovery again is strictly idempotent (still 1 row).
        assert_eq!(drain_pending_history_recovery_once(&runtime).await, 0);
        assert_eq!(
            runtime
                .database
                .lock()
                .await
                .get_all(None, None, 10, 0)
                .unwrap()
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "windows")]
    struct IsolatedTestClipboard;

    #[cfg(target_os = "windows")]
    impl IsolatedTestClipboard {
        fn verify_window_station() {
            use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
            use windows_sys::Win32::System::StationsAndDesktops::{
                GetProcessWindowStation, GetUserObjectInformationW, UOI_NAME,
            };

            let mut session = u32::MAX;
            let mut station_name = [0u16; 256];
            let mut needed = 0;
            assert_ne!(
                unsafe { ProcessIdToSessionId(std::process::id(), &mut session) },
                0
            );
            assert_eq!(session, 0, "requires an isolated service session");
            assert_ne!(
                unsafe {
                    GetUserObjectInformationW(
                        GetProcessWindowStation(),
                        UOI_NAME,
                        station_name.as_mut_ptr().cast(),
                        std::mem::size_of_val(&station_name) as u32,
                        &mut needed,
                    )
                },
                0
            );
            let name = String::from_utf16_lossy(&station_name);
            assert!(
                name.starts_with("Service-"),
                "refusing to touch the desktop clipboard"
            );
            println!(
                "Isolated Win32 clipboard: session={session} station={}",
                name.trim_end_matches('\0')
            );
        }

        fn open() -> Self {
            for _ in 0..25 {
                if unsafe {
                    windows_sys::Win32::System::DataExchange::OpenClipboard(std::ptr::null_mut())
                } != 0
                {
                    return Self;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("could not open the isolated clipboard");
        }

        async fn read_unicode() -> String {
            use windows_sys::Win32::System::DataExchange::GetClipboardData;
            use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
            use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

            timeout(
                Duration::from_secs(23),
                tokio::task::spawn_blocking(|| {
                    let _clipboard = Self::open();
                    let handle = unsafe { GetClipboardData(CF_UNICODETEXT.into()) };
                    assert!(!handle.is_null(), "Win32 could not render CF_UNICODETEXT");
                    let bytes = unsafe { GlobalSize(handle) };
                    assert!((2..=512 * 1024).contains(&bytes));
                    let buffer = unsafe { GlobalLock(handle) }.cast::<u16>();
                    assert!(!buffer.is_null());
                    let units = unsafe { std::slice::from_raw_parts(buffer, bytes / 2) };
                    let end = units
                        .iter()
                        .position(|&unit| unit == 0)
                        .unwrap_or(units.len());
                    let text = String::from_utf16(&units[..end]);
                    unsafe { GlobalUnlock(handle) };
                    text.unwrap()
                }),
            )
            .await
            .unwrap()
            .unwrap()
        }
    }

    #[cfg(target_os = "windows")]
    impl Drop for IsolatedTestClipboard {
        fn drop(&mut self) {
            unsafe { windows_sys::Win32::System::DataExchange::CloseClipboard() };
        }
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    #[ignore = "uses the real Win32 clipboard of an isolated Windows service session"]
    async fn windows_isolated_native_paste_recovers_history_after_storage_outage() {
        use tailsync_core::peer::lazy_history;
        use windows_sys::Win32::System::DataExchange::{
            CountClipboardFormats, EmptyClipboard, GetClipboardSequenceNumber,
        };

        let helper = PathBuf::from(
            std::env::var_os("TAILSYNC_WINDOWS_ISOLATED_HELPER")
                .expect("set the packaged helper for isolated acceptance"),
        );
        assert!(helper.is_absolute() && helper.is_file());
        IsolatedTestClipboard::verify_window_station();
        {
            let _clipboard = IsolatedTestClipboard::open();
            assert_eq!(
                unsafe { CountClipboardFormats() },
                0,
                "isolated clipboard must start empty"
            );
            assert_ne!(unsafe { EmptyClipboard() }, 0);
        }
        let expected_revision = i64::from(unsafe { GetClipboardSequenceNumber() });
        assert_ne!(expected_revision, 0);
        let (runtime, root) = test_lazy_runtime(Duration::from_secs(2));
        *runtime.database.lock().await = db::HistoryDB::new_unavailable().unwrap();
        let session = spawn_helper_process(&helper, None, runtime.clone()).unwrap();
        let transport = HelperTransport {
            stdin: session.stdin.clone(),
            registrations: session.registrations.clone(),
        };
        let body = "TailSync isolated Win32 history recovery fixture\n".repeat(1600);
        let offer = ClipboardOffer {
            total_bytes: body.len() as u64,
            content_digest: *blake3::hash(body.as_bytes()).as_bytes(),
            ..make_text_offer(0xc7)
        };
        let source = "isolated-windows-test-device";
        let accepted = register_test_offer(
            &runtime,
            &transport,
            offer.clone(),
            "isolated-windows-test-peer".into(),
            source.into(),
            Some(expected_revision),
            REGISTER_TIMEOUT,
        )
        .await
        .unwrap();
        assert_eq!(accepted, LazyOfferAckStatus::Accepted);
        let (registration_id, _, _) = runtime.lazy_clipboard.active_instance().unwrap();
        let FetchClaim::Leader { notifier, .. } = runtime
            .lazy_clipboard
            .begin_fetch_or_wait_for_instance(registration_id, offer.offer_id)
        else {
            panic!("expected to seed the fetched synthetic payload")
        };
        assert!(runtime.lazy_clipboard.finish_fetch(
            registration_id,
            offer.offer_id,
            Ok(Arc::new(MaterializedPayload::Text(body.clone()))),
            notifier,
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(session.provide_count.load(Ordering::SeqCst), 0);
        assert_eq!(IsolatedTestClipboard::read_unicode().await, body);
        assert_eq!(session.provide_count.load(Ordering::SeqCst), 1);
        timeout(Duration::from_secs(4), async {
            while !lazy_history::has_confirmed(&runtime.receipt_root).unwrap() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        {
            let mut database = runtime.database.lock().await;
            assert!(!database.is_storage_available());
            assert!(database.get_all(None, None, 10, 0).unwrap().is_empty());
            *database = db::HistoryDB::open_isolated_for_test(&root.join("db-restored")).unwrap();
        }
        println!("NATIVE_FIRST_READ_AND_DURABLE_CONFIRMATION_WHILE_HISTORY_OFFLINE");
        schedule_pending_history_recovery(runtime.clone());
        timeout(Duration::from_secs(5), async {
            while lazy_history::has_confirmed(&runtime.receipt_root).unwrap() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(session.provide_count.load(Ordering::SeqCst), 1);
        assert_eq!(IsolatedTestClipboard::read_unicode().await, body);
        assert_eq!(session.provide_count.load(Ordering::SeqCst), 1);
        {
            let database = runtime.database.lock().await;
            let rows = database.get_all(None, None, 10, 0).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(database.get_data(rows[0].id).unwrap(), body.as_bytes());
        }
        println!("PRODUCTION_HISTORY_RECOVERED_EXACTLY_ONCE_AND_NATIVE_REPASTE_USED_CACHED_BODY");
        session.terminate().await;
        {
            let _clipboard = IsolatedTestClipboard::open();
            assert_ne!(unsafe { EmptyClipboard() }, 0);
        }
        drop(runtime);
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(target_os = "macos")]
    async fn read_test_helper_event(stdout: &mut tokio::process::ChildStdout) -> LazyHelperEvent {
        let mut header = [0u8; 5];
        stdout.read_exact(&mut header).await.unwrap();
        let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let mut body = vec![0u8; len];
        stdout.read_exact(&mut body).await.unwrap();
        LazyHelperEvent::decode_body(header[0], &body).unwrap()
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn ts_lazy_05_macos_blocked_renderer_cancels_queued_register_without_clearing_pasteboard()
    {
        let Ok(program) = crate::clipboard_composite::resolve_helper_path() else {
            return;
        };
        let pasteboard_name = format!(
            "tailsync-probe.lazy-cancel-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        );
        // Spawn a raw helper process so we can hold its main thread blocked inside
        // provideDataForType for Offer A while sending Register(Offer B) + CancelRegister(Offer B).
        let mut child = TokioCommand::new(&program)
            .args(["--pasteboard", &pasteboard_name, "--lazy-serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn macOS helper");
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();

        let offer_a = make_text_offer(0x91);
        let offer_b = make_text_offer(0x92);
        stdin
            .write_all(
                &(LazyHelperCommand::Register {
                    registration_id: 1,
                    offer_id: offer_a.offer_id,
                    token: [0x91; 16],
                    expected_revision: -1,
                    item_count: 1,
                    formats: vec!["public.utf8-plain-text".into()],
                })
                .encode()
                .unwrap(),
            )
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        let reg_a_rev = match timeout(Duration::from_secs(5), read_test_helper_event(&mut stdout))
            .await
            .unwrap()
        {
            LazyHelperEvent::Registered {
                registration_id: 1,
                status: LazyRegisterStatus::Ok,
                revision,
                ..
            } => revision,
            other => panic!("expected Registered(Ok) for offer A, got {other:?}"),
        };

        // Trigger a paste of Offer A from a separate reader process so the helper's
        // main thread blocks inside provideDataForType waiting for ProvideResult.
        let helper_for_read = program.clone();
        let pb_for_read = pasteboard_name.clone();
        let reader = tokio::task::spawn_blocking(move || {
            std::process::Command::new("swift")
                .args([
                    "-e",
                    &format!(
                        "import AppKit; let pb = NSPasteboard(name: NSPasteboard.Name(\"{}\")); \
                         if let s = pb.string(forType: .string) {{ FileHandle.standardOutput.write(Data(s.utf8)) }} else {{ exit(1) }}",
                        pb_for_read
                    ),
                ])
                .output()
                .unwrap()
        });
        let _ = helper_for_read;
        let provide_req_id =
            match timeout(Duration::from_secs(10), read_test_helper_event(&mut stdout))
                .await
                .unwrap()
            {
                LazyHelperEvent::Provide {
                    req_id,
                    registration_id: 1,
                    ..
                } => req_id,
                other => panic!("expected Provide for offer A, got {other:?}"),
            };

        // Main thread is now blocked inside provideDataForType(offer A)!
        // Queue Register(offer B) with expected_revision == reg_a_rev, then cancel it
        // immediately via CancelRegister (simulating daemon timeout).
        stdin
            .write_all(
                &(LazyHelperCommand::Register {
                    registration_id: 2,
                    offer_id: offer_b.offer_id,
                    token: [0x92; 16],
                    expected_revision: reg_a_rev,
                    item_count: 1,
                    formats: vec!["public.utf8-plain-text".into()],
                })
                .encode()
                .unwrap(),
            )
            .await
            .unwrap();
        stdin
            .write_all(
                &(LazyHelperCommand::CancelRegister {
                    registration_id: 2,
                    offer_id: offer_b.offer_id,
                })
                .encode()
                .unwrap(),
            )
            .await
            .unwrap();
        stdin.flush().await.unwrap();

        // Helper's stdin thread MUST immediately confirm Failed for reg=2 even while
        // the main thread is STILL blocked inside Offer A's provideDataForType!
        match timeout(Duration::from_secs(2), read_test_helper_event(&mut stdout))
            .await
            .unwrap()
        {
            LazyHelperEvent::Registered {
                registration_id: 2,
                status: LazyRegisterStatus::Failed,
                revision: 0,
                ..
            } => {}
            other => panic!("expected immediate Cancelled/Failed for reg=2, got {other:?}"),
        }

        // Now unblock Offer A's provideDataForType and verify Offer A's paste succeeds
        // AND the late cancelled Register(2) NEVER clears or overwrites the pasteboard!
        stdin
            .write_all(
                &(LazyHelperCommand::ProvideResult {
                    req_id: provide_req_id,
                    ok: true,
                    body: b"offer-a-intact".to_vec(),
                })
                .encode()
                .unwrap(),
            )
            .await
            .unwrap();
        stdin.flush().await.unwrap();
        match timeout(Duration::from_secs(5), read_test_helper_event(&mut stdout))
            .await
            .unwrap()
        {
            LazyHelperEvent::Provided {
                req_id,
                registration_id: 1,
                ok: true,
                ..
            } if req_id == provide_req_id => {}
            other => panic!("expected Provided(ok=true) for offer A, got {other:?}"),
        }
        let read_output = timeout(Duration::from_secs(10), reader).await.unwrap().unwrap();
        assert!(read_output.status.success());
        assert_eq!(read_output.stdout, b"offer-a-intact");

        // Verify the private pasteboard still has Offer A's content at the exact same
        // changeCount (reg_a_rev) — late Register(2) never cleared the pasteboard!
        let pb_for_check = pasteboard_name.clone();
        let check = tokio::task::spawn_blocking(move || {
            std::process::Command::new("swift")
                .args([
                    "-e",
                    &format!(
                        "import AppKit; let pb = NSPasteboard(name: NSPasteboard.Name(\"{}\")); \
                         print(\"\\(pb.changeCount)|\\(pb.string(forType: .string) ?? \"\")\")",
                        pb_for_check
                    ),
                ])
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(check.status.success());
        let observed = String::from_utf8(check.stdout).unwrap();
        assert_eq!(observed.trim(), format!("{reg_a_rev}|offer-a-intact"));

        let _ = stdin
            .write_all(&LazyHelperCommand::Shutdown.encode().unwrap())
            .await;
        let _ = child.wait().await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn ts_lazy_02_and_08_macos_separate_process_copy_supersedes_and_rtfd_renders_inline_png()
    {
        let Ok(program) = crate::clipboard_composite::resolve_helper_path() else {
            return;
        };
        let (runtime, root) = test_lazy_runtime(Duration::from_millis(10));
        let pasteboard_name = format!(
            "tailsync-probe.lazy-ts02-{}-{:08x}",
            std::process::id(),
            rand::random::<u32>()
        );
        let session = spawn_helper_process(&program, Some(&pasteboard_name), runtime.clone())
            .expect("spawn helper session");
        let transport = HelperTransport {
            stdin: session.stdin.clone(),
            registrations: session.registrations.clone(),
        };

        // 1. TS-LAZY-02: Normal registration succeeds on private pasteboard, then an
        //    independent process copies new text -> a later Register using the stale
        //    pre-copy revision returns Superseded and preserves the independent copy!
        let offer_1 = make_text_offer(0x95);
        assert_eq!(
            register_test_offer(
                &runtime,
                &transport,
                offer_1,
                "peer".into(),
                "dev-ts02".into(),
                None,
                REGISTER_TIMEOUT,
            )
            .await
            .unwrap(),
            LazyOfferAckStatus::Accepted
        );
        let stale_rev = runtime
            .lazy_clipboard
            .active_instance()
            .and_then(|_| {
                let pb_name = pasteboard_name.clone();
                std::process::Command::new("swift")
                    .args([
                        "-e",
                        &format!(
                            "import AppKit; print(NSPasteboard(name: NSPasteboard.Name(\"{}\")).changeCount)",
                            pb_name
                        ),
                    ])
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .and_then(|s| s.trim().parse::<i64>().ok())
            })
            .expect("read private pasteboard changeCount");

        // Independent process writes a new local copy to the private pasteboard.
        let mut writer = std::process::Command::new(&program)
            .args(["--pasteboard", &pasteboard_name, "--write-text"])
            .stdin(Stdio::piped())
            .spawn()
            .expect("spawn independent clipboard writer");
        use std::io::Write as _;
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(b"independent-local-copy")
            .unwrap();
        assert!(writer.wait().unwrap().success());

        // Remote offer sampled before the independent copy MUST be Superseded and MUST NOT
        // clear or overwrite "independent-local-copy".
        let offer_2 = make_text_offer(0x96);
        assert_eq!(
            register_test_offer(
                &runtime,
                &transport,
                offer_2,
                "peer".into(),
                "dev-ts02".into(),
                Some(stale_rev),
                REGISTER_TIMEOUT,
            )
            .await
            .unwrap(),
            LazyOfferAckStatus::Superseded
        );
        let read_back = std::process::Command::new(&program)
            .args(["--pasteboard", &pasteboard_name, "--read-text"])
            .output()
            .expect("read back private pasteboard");
        assert!(read_back.status.success());
        assert_eq!(read_back.stdout, b"independent-local-copy");

        let png = tailsync_core::composite::packed_to_png(
            2,
            1,
            &[255, 0, 0, 255, 0, 255, 0, 255],
        )
        .unwrap();
        let html = b"<p>Article <img src=\"tailsync-resource:1\"> end</p>";
        let token = b"tailsync-resource:1";
        let start = html.windows(token.len()).position(|w| w == token).unwrap();
        let bundle = tailsync_core::composite::PortableBundle {
            representations: vec![
                tailsync_core::composite::Representation {
                    mime: tailsync_core::composite::Mime::Rtf,
                    bytes: br"{\rtf1 Article end without image}".to_vec(),
                },
                tailsync_core::composite::Representation {
                    mime: tailsync_core::composite::Mime::Html,
                    bytes: html.to_vec(),
                },
                tailsync_core::composite::Representation {
                    mime: tailsync_core::composite::Mime::Text,
                    bytes: b"Article end".to_vec(),
                },
            ],
            resources: vec![tailsync_core::composite::Resource { id: 1, png }],
            bindings: vec![tailsync_core::composite::ResourceBinding {
                representation: 1,
                offset: start as u32,
                length: token.len() as u32,
                resource: 1,
            }],
            completeness: tailsync_core::composite::Completeness::Complete,
        };
        let encoded = bundle.encode().unwrap();
        assert!(tailsync_core::sync::lazy::build_offer_for_event(
            true,
            tailsync_core::protocol::Command::CompositePayload,
            MessageId([0x97; 16]),
            crate::protocol::unix_timestamp_ms(),
            &encoded,
        )
        .unwrap().is_none());
        use tailsync_core::composite::restore::{RestoreInput, RestorePlan, RestoreTarget};
        let plan = RestorePlan::portable_default(
            &bundle,
            RestoreInput { source_platform: None, requested_format: None },
            RestoreTarget::Macos,
        )
        .unwrap();
        let plan = crate::clipboard_composite::prepare_readable_restore(plan, &false.into()).unwrap();
        let rtfd = plan.native().unwrap().formats.iter()
            .find(|format| format.name == "com.apple.flat-rtfd").unwrap();
        assert!(
            rtfd.bytes.starts_with(b"rtfd"),
            "output must be a valid Apple flat-rtfd stream"
        );

        session.terminate().await;
        let _ = std::fs::remove_dir_all(root);
    }
}
