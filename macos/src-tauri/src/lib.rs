mod api;
pub(crate) mod audio;
mod automatic_images;
mod clipboard;
mod clipboard_change;
mod clipboard_composite;
mod clipboard_file;
#[cfg_attr(target_os = "macos", allow(dead_code))]
mod commands;
mod lazy_clipboard;
mod network;
mod sync_adapter;
mod updates;

pub use tailsync_core::{
    crypto, db, history_classifier, identity, pairing, protocol, secure, sync,
};

use log::info;
use std::sync::{Arc, Mutex as StdMutex};
#[cfg(not(target_os = "macos"))]
use tauri::Manager;
use tokio::sync::{watch, Mutex};
use tracing_subscriber::{fmt::format::FmtSpan, EnvFilter};

type BackgroundTasks = Arc<StdMutex<Vec<tauri::async_runtime::JoinHandle<()>>>>;
const PEER_DISCONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
const BACKGROUND_TASK_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(750);

pub struct AppState {
    pub db: Arc<Mutex<db::HistoryDB>>,
    pub image_archive: Arc<automatic_images::AutomaticImageArchive>,
    pub sync_engine: Arc<Mutex<sync::SyncEngine>>,
    pub settings: Arc<Mutex<crypto::Settings>>,
    pub identity: Arc<identity::DeviceIdentity>,
    pub pool: Arc<Mutex<network::ConnectionPool>>,
    pub pairing: Arc<pairing::PairingManager>,
    pub remote_invites: Arc<pairing::RemotePairingInviteManager>,
    pub shutdown: watch::Sender<bool>,
    pub pending_storage_cleanup: Arc<Mutex<Option<std::path::PathBuf>>>,
}

fn track_task(tasks: &BackgroundTasks, task: tauri::async_runtime::JoinHandle<()>) {
    tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(task);
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    while shutdown.changed().await.is_ok() {
        if *shutdown.borrow() {
            return;
        }
    }
}

fn start_file_history_encryption_migration(
    shutdown: watch::Receiver<bool>,
) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        const BATCH_SIZE: usize = 8;
        let mut after_id = 0_i64;
        let mut scanned = 0_usize;
        let mut migrated = 0_usize;
        let mut failed = 0_usize;

        loop {
            if *shutdown.borrow() {
                return;
            }
            let result = tauri::async_runtime::spawn_blocking(move || {
                db::HistoryDB::migrate_file_history_encryption_batch(after_id, BATCH_SIZE)
                    .map_err(|error| error.to_string())
            })
            .await;
            let batch = match result {
                Ok(Ok(batch)) => batch,
                Ok(Err(error)) => {
                    log::error!("File-history encryption migration failed: {error}");
                    return;
                }
                Err(error) => {
                    log::error!("File-history encryption worker stopped unexpectedly: {error}");
                    return;
                }
            };
            scanned += batch.scanned;
            migrated += batch.migrated;
            failed += batch.failed;
            if batch.complete {
                if scanned > 0 {
                    log::info!(
                        "File-history encryption scan completed: {scanned} checked, {migrated} migrated, {failed} pending"
                    );
                }
                return;
            }
            let Some(last_id) = batch.last_id else {
                log::error!("File-history encryption migration made no cursor progress");
                return;
            };
            after_id = last_id;
            tokio::task::yield_now().await;
        }
    })
}

#[cfg(not(target_os = "macos"))]
async fn coordinate_shutdown(
    handle: tauri::AppHandle,
    pool: Arc<Mutex<network::ConnectionPool>>,
    mut shutdown: watch::Receiver<bool>,
    tasks: BackgroundTasks,
) {
    wait_for_shutdown(&mut shutdown).await;
    info!("Application shutdown coordinator started");
    // The process is closing: mark it so an abandoned in-flight delivery is
    // reported as interrupted by shutdown rather than by a reconnect.
    tailsync_core::sync_warning::begin_shutdown();
    let close_connections = async {
        if tokio::time::timeout(PEER_DISCONNECT_TIMEOUT, async {
            pool.lock().await.disconnect_all();
        })
        .await
        .is_err()
        {
            log::warn!("Timed out while closing peer connections");
        }
    };
    tokio::join!(
        close_connections,
        lazy_clipboard::shutdown(),
        stop_background_tasks(tasks, BACKGROUND_TASK_SHUTDOWN_TIMEOUT)
    );
    info!("Background services stopped");
    handle.exit(0);
}

async fn stop_background_tasks(tasks: BackgroundTasks, timeout: std::time::Duration) {
    let running = tasks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
        .collect::<Vec<_>>();
    let deadline = tokio::time::Instant::now() + timeout;
    for mut task in running {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            task.abort();
            let _ = task.await;
            continue;
        }
        match tokio::time::timeout(remaining, &mut task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log::debug!("Background task ended with an error: {error}"),
            Err(_) => {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn start_parent_monitor(
    shutdown: tokio::sync::watch::Sender<bool>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    let parent_pid = std::env::var("TAILSYNC_PARENT_PID")
        .ok()
        .and_then(|value| value.parse::<libc::pid_t>().ok())?;
    Some(tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
                _ = wait_for_shutdown(&mut shutdown_rx) => return,
            }
            let current_parent = unsafe { libc::getppid() };
            if current_parent != parent_pid {
                log::info!("TailSync UI parent exited; stopping daemon");
                let _ = shutdown.send(true);
                break;
            }
        }
    }))
}

#[cfg(not(target_os = "macos"))]
fn start_parent_monitor(
    _shutdown: tokio::sync::watch::Sender<bool>,
    _shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    None
}

#[cfg(not(target_os = "macos"))]
fn hide_bundled_daemon_from_dock() {}

fn start_storage_monitor(
    database: Arc<Mutex<db::HistoryDB>>,
    _app: Option<tauri::AppHandle>,
    settings: Arc<Mutex<crypto::Settings>>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tauri::async_runtime::JoinHandle<()> {
    tauri::async_runtime::spawn(async move {
        let mut warned = false;
        loop {
            tokio::select! {
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() { return; }
                    continue;
                }
            }
            let storage_status = db::storage_status_async(&database).await;
            if storage_status.available {
                warned = false;
                continue;
            }
            let language = settings.lock().await.language.clone();
            let mut history = database.lock().await;
            history.mark_storage_unavailable();
            let reopen = history.reopen_configured_storage();
            // Release the database lock before touching the version counters: a
            // wakeup probe serving a runtime snapshot needs this same lock, and
            // holding it across the bump would block that client for no reason.
            drop(history);
            match reopen {
                Ok(()) => {
                    warned = false;
                    crate::lazy_clipboard::trigger_pending_history_recovery();
                    // The recovery merges any RAM-only history into the reopened
                    // store, so the visible list changed. History/Favorites windows
                    // reload on `history_version`, not on the runtime revision, so
                    // this bump is what refreshes an already-open window without
                    // waiting for the next unrelated clipboard event.
                    // `bump_clipboard_version` also bumps the runtime revision.
                    api::bump_clipboard_version();
                    api::push_system_notification(
                        "info",
                        tailsync_runtime::notification_text::SystemNotification::StorageRecovered,
                        &language,
                    );
                }
                Err(error) if !warned => {
                    warned = true;
                    api::bump_runtime_revision();
                    log::warn!("TailSync storage unavailable: {error}");
                    api::push_system_notification(
                        "error",
                        tailsync_runtime::notification_text::SystemNotification::StorageUnavailable,
                        &language,
                    );
                }
                Err(_) => {}
            }
        }
    })
}

#[cfg(target_os = "macos")]
pub fn run() -> i32 {
    if let Some(code) = clipboard_composite::helper_check_cli() {
        return code;
    }
    if let Some(operation) = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|args| (args[0] == "--tailsync-updater-helper").then(|| args[1].clone()))
    {
        if let Err(error) = updates::run_macos_updater_helper(&operation) {
            log::error!("TailSync updater helper failed: {error}");
            eprintln!("TailSync updater helper failed: {error}");
            return 1;
        }
        return 0;
    }
    init_logging();
    match tauri::async_runtime::block_on(run_headless_app()) {
        Ok(()) => 0,
        Err(error) => report_startup_failure(&db::get_data_dir(), error.as_ref()),
    }
}

#[cfg(not(target_os = "macos"))]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() -> i32 {
    if let Some(code) = clipboard_composite::helper_check_cli() {
        return code;
    }
    init_logging();
    match run_app() {
        Ok(()) => 0,
        Err(error) => report_startup_failure(&db::get_data_dir(), error.as_ref()),
    }
}

/// Install one structured subscriber for both the headless daemon and the
/// SwiftUI-launched process. Existing `log` records are bridged by
/// `LogTracer`, so the migration can instrument hot paths incrementally
/// without dropping legacy diagnostics.
fn init_logging() {
    let _ = tracing_log::LogTracer::init();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_span_events(FmtSpan::CLOSE)
        .with_target(true)
        .json()
        .with_current_span(true)
        .with_ansi(false)
        .try_init();
}

/// Record a fatal startup failure and return the process exit code.
///
/// The message goes to the logger and stderr, and is appended to
/// `{data dir}/startup-error.log` so headless or release launches still
/// leave a reliable, documented failure trace.
/// Startup order for the composite clipboard (ADR-004 K8, repair plan R1-04):
/// the no-body helper self-check runs **before** the migration policy is frozen and
/// before the database is opened, so capability, schema policy and capture all see
/// the same answer. A helper that is missing, not executable or the wrong protocol
/// keeps the database at v11 instead of advertising a capability this machine
/// cannot service.
fn probe_clipboard_helper() {
    let health = crate::clipboard_composite::helper_health();
    tailsync_core::secure::set_helper_health(health.is_healthy());
    tailsync_core::secure::set_origin_health(crate::clipboard_composite::origin_health());
    if health.is_healthy() {
        log::info!("Clipboard helper ready ({})", health.reason());
    } else {
        log::warn!("Composite clipboard disabled: {}", health.reason());
    }
}

fn report_startup_failure(data_dir: &std::path::Path, error: &dyn std::error::Error) -> i32 {
    let message = format!("TailSync failed to start: {error}");
    log::error!("{message}");
    eprintln!("{message}");
    if let Err(log_error) = write_startup_error_log(data_dir, &message) {
        eprintln!("Could not write startup error log: {log_error}");
    }
    1
}

/// Append one startup-failure line to `{data dir}/startup-error.log`,
/// creating the data directory when needed.
fn write_startup_error_log(data_dir: &std::path::Path, message: &str) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join("startup-error.log");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(
        file,
        "[{}] {message}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    )
}

#[cfg(target_os = "macos")]
async fn run_headless_app() -> Result<(), Box<dyn std::error::Error>> {
    info!("TailSync v2 headless daemon starting...");
    crypto::initialize()?;
    let loaded_settings = crypto::Settings::load()?;
    let storage_available = db::configure_storage_dir(
        loaded_settings
            .storage_root
            .as_deref()
            .map(std::path::Path::new),
    )
    .map(|_| true)
    .unwrap_or_else(|error| {
        log::error!("Configured storage is unavailable: {error}");
        false
    });
    sync::cleanup_expired_transfers();
    probe_clipboard_helper();

    let mut history_db = if storage_available {
        db::HistoryDB::new()?
    } else {
        db::HistoryDB::new_unavailable()?
    };
    if let Err(error) = tailsync_core::peer::effect_journal::recover_prepared_history(
        &db::get_data_dir(),
        &mut history_db,
    ) {
        tailsync_core::secure::set_journal_health(false);
        tailsync_core::sync_warning::record_clipboard_unavailable();
        log::error!("Clipboard journal recovery unavailable: {error}");
    }
    history_db.set_storage_quota(loaded_settings.storage_quota_bytes);
    history_db.set_max_history(loaded_settings.history_limit as i64);
    let db = Arc::new(Mutex::new(history_db));
    let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
    let settings = Arc::new(Mutex::new(loaded_settings));
    let identity = Arc::new(identity::DeviceIdentity::load_or_create()?);
    let api_token = api::load_api_token().map_err(std::io::Error::other)?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let background_tasks: BackgroundTasks = Arc::new(StdMutex::new(Vec::new()));

    let db_for_classification = db.clone();
    track_task(
        &background_tasks,
        tauri::async_runtime::spawn(async move {
            const MAX_BACKFILL_RETRIES: u8 = 3;
            let mut total = 0_usize;
            let mut consecutive_failures = 0_u8;
            loop {
                let result = {
                    let mut db = db_for_classification.lock().await;
                    db.backfill_classifications(50)
                        .map_err(|error| error.to_string())
                };
                let processed = match result {
                    Ok(processed) => {
                        consecutive_failures = 0;
                        processed
                    }
                    Err(error) if consecutive_failures < MAX_BACKFILL_RETRIES => {
                        consecutive_failures += 1;
                        let delay_ms = 250 * u64::from(consecutive_failures);
                        log::warn!(
                            "History classification backfill failed; retrying {consecutive_failures}/{MAX_BACKFILL_RETRIES} in {delay_ms} ms: {error}"
                        );
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        continue;
                    }
                    Err(error) => {
                        log::error!("History classification backfill failed: {error}");
                        break;
                    }
                };
                if processed == 0 {
                    break;
                }
                total += processed;
                tokio::task::yield_now().await;
            }
            if total > 0 {
                api::bump_clipboard_version();
                log::info!("Classified {total} existing history entries");
            }
        }),
    );
    track_task(
        &background_tasks,
        start_file_history_encryption_migration(shutdown_rx.clone()),
    );

    let pool = Arc::new(Mutex::new(network::ConnectionPool::new(
        identity.clone(),
        settings.clone(),
    )));
    let pairing = pairing::PairingManager::new(settings.clone(), identity.clone());
    let remote_invites = Arc::new(pairing::RemotePairingInviteManager::new());
    let pending_storage_cleanup = Arc::new(Mutex::new(None));
    let (image_archive, archive_task) = automatic_images::start(
        db.clone(),
        settings.lock().await.auto_save_network_images,
        pool.clone(),
        settings.clone(),
        shutdown_rx.clone(),
    );
    track_task(&background_tasks, archive_task);
    let runtime = clipboard::ClipboardRuntime::Headless;
    sync_engine
        .lock()
        .await
        .set_platform(Arc::new(sync_adapter::TauriSyncPlatform::new(
            runtime.clone(),
            db.clone(),
            settings.clone(),
        )));

    let api_state = Arc::new(api::ApiState {
        documents: Default::default(),
        db: db.clone(),
        image_archive: image_archive.clone(),
        sync_engine: sync_engine.clone(),
        settings: settings.clone(),
        identity: identity.clone(),
        pool: pool.clone(),
        pairing: pairing.clone(),
        remote_invites: remote_invites.clone(),
        token: api_token,
        shutdown: shutdown_tx.clone(),
        pending_storage_cleanup: pending_storage_cleanup.clone(),
        imports: Mutex::new(api::ImportRegistry::default()),
    });
    let api_shutdown = shutdown_rx.clone();
    track_task(
        &background_tasks,
        tauri::async_runtime::spawn(async move {
            if let Err(error) = api::start(api_state, api_shutdown).await {
                log::error!("API server error: {error}");
            }
        }),
    );
    if let Some(task) = start_parent_monitor(shutdown_tx, shutdown_rx.clone()) {
        track_task(&background_tasks, task);
    }
    {
        let sync = sync_engine.lock().await;
        lazy_clipboard::configure(
            sync.lazy_offers(),
            sync.lazy_clipboard(),
            db.clone(),
            settings.clone(),
            identity.clone(),
        );
    }
    track_task(
        &background_tasks,
        clipboard::start_monitor(
            runtime,
            db.clone(),
            sync_engine.clone(),
            pool.clone(),
            settings.clone(),
            image_archive.clone(),
            shutdown_rx.clone(),
        ),
    );

    let server_task = tauri::async_runtime::spawn({
        let sync_engine = sync_engine.clone();
        let db = db.clone();
        let settings = settings.clone();
        let identity = identity.clone();
        let pairing = pairing.clone();
        let shutdown = shutdown_rx.clone();
        async move {
            if let Err(error) =
                network::start_server(sync_engine, db, settings, identity, pairing, shutdown).await
            {
                log::error!("Network server error: {error}");
            }
        }
    });
    track_task(&background_tasks, server_task);
    let iroh_task = tauri::async_runtime::spawn({
        let db = db.clone();
        let settings = settings.clone();
        let identity = identity.clone();
        let shutdown = shutdown_rx.clone();
        async move {
            if let Err(error) = network::start_iroh_server(
                sync_engine,
                db,
                settings,
                identity,
                pairing,
                remote_invites,
                shutdown,
            )
            .await
            {
                log::error!("Iroh server error: {error}");
            }
        }
    });
    track_task(&background_tasks, iroh_task);
    track_task(
        &background_tasks,
        tauri::async_runtime::spawn(network::start_discovery_responder(
            identity,
            shutdown_rx.clone(),
        )),
    );
    track_task(
        &background_tasks,
        tauri::async_runtime::spawn(network::peer_cache_refresh_loop(
            settings.clone(),
            pool.clone(),
            None,
            shutdown_rx.clone(),
        )),
    );
    track_task(
        &background_tasks,
        start_storage_monitor(db, None, settings, shutdown_rx.clone()),
    );

    info!("TailSync v2 headless daemon initialized successfully");
    let mut shutdown_wait = shutdown_rx;
    wait_for_shutdown(&mut shutdown_wait).await;
    // From here the daemon is closing. Only now may an abandoned in-flight
    // delivery be reported to the user as interrupted by shutdown; a forced
    // reconnect must not raise that warning.
    tailsync_core::sync_warning::begin_shutdown();
    if tokio::time::timeout(PEER_DISCONNECT_TIMEOUT, async {
        pool.lock().await.disconnect_all();
    })
    .await
    .is_err()
    {
        log::warn!("Timed out while closing peer connections");
    }
    lazy_clipboard::shutdown().await;
    stop_background_tasks(background_tasks, BACKGROUND_TASK_SHUTDOWN_TIMEOUT).await;
    info!("TailSync headless daemon stopped");
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn run_app() -> Result<(), Box<dyn std::error::Error>> {
    hide_bundled_daemon_from_dock();
    info!("TailSync v2 starting...");

    // Encryption is foundational: never start with a new key after an existing
    // key could not be read, because that would make history permanently
    // undecryptable.
    crypto::initialize()?;
    let loaded_settings = crypto::Settings::load()?;
    let storage_available = db::configure_storage_dir(
        loaded_settings
            .storage_root
            .as_deref()
            .map(std::path::Path::new),
    )
    .map(|_| true)
    .unwrap_or_else(|error| {
        log::error!("Configured storage is unavailable: {error}");
        false
    });
    sync::cleanup_expired_transfers();
    probe_clipboard_helper();

    let mut history_db = if storage_available {
        db::HistoryDB::new()?
    } else {
        db::HistoryDB::new_unavailable()?
    };
    if let Err(error) = tailsync_core::peer::effect_journal::recover_prepared_history(
        &db::get_data_dir(),
        &mut history_db,
    ) {
        tailsync_core::secure::set_journal_health(false);
        tailsync_core::sync_warning::record_clipboard_unavailable();
        log::error!("Clipboard journal recovery unavailable: {error}");
    }
    history_db.set_storage_quota(loaded_settings.storage_quota_bytes);
    let db = Arc::new(Mutex::new(history_db));
    let db_for_classification = db.clone();
    let classification_task = tauri::async_runtime::spawn(async move {
        const MAX_BACKFILL_RETRIES: u8 = 3;
        let mut total = 0_usize;
        let mut consecutive_failures = 0_u8;
        loop {
            let result = {
                let mut db = db_for_classification.lock().await;
                db.backfill_classifications(50)
                    .map_err(|error| error.to_string())
            };
            let processed = match result {
                Ok(processed) => {
                    consecutive_failures = 0;
                    processed
                }
                Err(error) if consecutive_failures < MAX_BACKFILL_RETRIES => {
                    consecutive_failures += 1;
                    let delay_ms = 250 * u64::from(consecutive_failures);
                    log::warn!(
                        "History classification backfill failed; retrying {consecutive_failures}/{MAX_BACKFILL_RETRIES} in {delay_ms} ms: {error}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    continue;
                }
                Err(error) => {
                    log::error!("History classification backfill failed: {error}");
                    break;
                }
            };
            if processed == 0 {
                break;
            }
            total += processed;
            tokio::task::yield_now().await;
        }
        if total > 0 {
            api::bump_clipboard_version();
            log::info!("Classified {total} existing history entries");
        }
    });
    let sync_engine = Arc::new(Mutex::new(sync::SyncEngine::new()));
    let settings = Arc::new(Mutex::new(loaded_settings));
    let identity = Arc::new(identity::DeviceIdentity::load_or_create()?);
    let api_token = api::load_api_token().map_err(std::io::Error::other)?;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let shutdown_for_parent = shutdown_tx.clone();
    let background_tasks: BackgroundTasks = Arc::new(StdMutex::new(Vec::new()));
    track_task(&background_tasks, classification_task);
    track_task(
        &background_tasks,
        start_file_history_encryption_migration(shutdown_rx.clone()),
    );
    db.blocking_lock()
        .set_max_history(settings.blocking_lock().history_limit as i64);
    let pool = Arc::new(Mutex::new(network::ConnectionPool::new(
        identity.clone(),
        settings.clone(),
    )));
    let pairing = pairing::PairingManager::new(settings.clone(), identity.clone());
    let remote_invites = Arc::new(pairing::RemotePairingInviteManager::new());
    let pending_storage_cleanup = Arc::new(Mutex::new(None));
    let settings_for_monitor = settings.clone();
    let (image_archive, archive_task) = automatic_images::start(
        db.clone(),
        settings.blocking_lock().auto_save_network_images,
        pool.clone(),
        settings.clone(),
        shutdown_rx.clone(),
    );
    track_task(&background_tasks, archive_task);
    let settings_for_server = settings.clone();
    let settings_for_iroh = settings.clone();
    let settings_for_discovery = settings.clone();
    let settings_for_storage = settings.clone();
    let identity_for_server = identity.clone();
    let identity_for_iroh = identity.clone();
    let identity_for_discovery = identity.clone();

    // Start JSON API server
    let api_state = Arc::new(api::ApiState {
        documents: Default::default(),
        db: db.clone(),
        image_archive: image_archive.clone(),
        sync_engine: sync_engine.clone(),
        settings: settings.clone(),
        identity: identity.clone(),
        pool: pool.clone(),
        pairing: pairing.clone(),
        remote_invites: remote_invites.clone(),
        token: api_token,
        shutdown: shutdown_tx.clone(),
        pending_storage_cleanup: pending_storage_cleanup.clone(),
        imports: Mutex::new(api::ImportRegistry::default()),
    });
    let api_shutdown = shutdown_rx.clone();
    let api_task = tauri::async_runtime::spawn(async move {
        if let Err(e) = api::start(api_state, api_shutdown).await {
            log::error!("API server error: {}", e);
        }
    });
    track_task(&background_tasks, api_task);

    let db_for_setup = db.clone();
    let sync_for_setup = sync_engine.clone();
    let pool_for_setup = pool.clone();
    let tasks_for_setup = background_tasks.clone();
    let shutdown_for_setup = shutdown_rx.clone();
    let shutdown_for_state = shutdown_tx.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(updates::plugin_builder().build())
        .setup(move |app| {
            hide_bundled_daemon_from_dock();
            let handle = app.handle().clone();
            updates::register_app_handle(handle.clone());
            if let Some(task) =
                start_parent_monitor(shutdown_for_parent, shutdown_for_setup.clone())
            {
                track_task(&tasks_for_setup, task);
            }

            // Inject platform clipboard, progress, and file-history services.
            {
                let mut sync = sync_for_setup.blocking_lock();
                sync.set_platform(Arc::new(sync_adapter::TauriSyncPlatform::new(
                    clipboard::ClipboardRuntime::Tauri(handle.clone()),
                    db_for_setup.clone(),
                    settings.clone(),
                )));
                lazy_clipboard::configure(
                    sync.lazy_offers(),
                    sync.lazy_clipboard(),
                    db_for_setup.clone(),
                    settings.clone(),
                    identity.clone(),
                );
            }

            let state = AppState {
                db: db_for_setup.clone(),
                image_archive: image_archive.clone(),
                sync_engine: sync_for_setup.clone(),
                settings,
                identity,
                pool: pool_for_setup.clone(),
                pairing: pairing.clone(),
                remote_invites: remote_invites.clone(),
                shutdown: shutdown_for_state,
                pending_storage_cleanup,
            };
            app.manage(state);
            app.manage(tailsync_runtime::document_preview::DocumentSession::default());

            // Start clipboard monitor (file → text → image)
            let clipboard_task = clipboard::start_monitor(
                clipboard::ClipboardRuntime::Tauri(handle.clone()),
                db_for_setup.clone(),
                sync_for_setup.clone(),
                pool_for_setup.clone(),
                settings_for_monitor,
                image_archive.clone(),
                shutdown_for_setup.clone(),
            );
            track_task(&tasks_for_setup, clipboard_task);

            // Start P2P network server
            let db_for_storage_monitor = db_for_setup.clone();
            let db_for_iroh = db_for_setup.clone();
            let sync_for_iroh = sync_for_setup.clone();
            let pairing_for_server = pairing.clone();
            let pairing_for_iroh = pairing.clone();
            let remote_invites_for_iroh = remote_invites.clone();
            let server_shutdown = shutdown_for_setup.clone();
            let server_task = tauri::async_runtime::spawn(async move {
                if let Err(e) = network::start_server(
                    sync_for_setup,
                    db_for_setup,
                    settings_for_server,
                    identity_for_server,
                    pairing_for_server,
                    server_shutdown,
                )
                .await
                {
                    log::error!("Network server error: {}", e);
                }
            });
            track_task(&tasks_for_setup, server_task);
            let iroh_shutdown = shutdown_for_setup.clone();
            let iroh_task = tauri::async_runtime::spawn(async move {
                if let Err(error) = network::start_iroh_server(
                    sync_for_iroh,
                    db_for_iroh,
                    settings_for_iroh,
                    identity_for_iroh,
                    pairing_for_iroh,
                    remote_invites_for_iroh,
                    iroh_shutdown,
                )
                .await
                {
                    log::error!("Iroh server error: {error}");
                }
            });
            track_task(&tasks_for_setup, iroh_task);
            let discovery_task = tauri::async_runtime::spawn(network::start_discovery_responder(
                identity_for_discovery,
                shutdown_for_setup.clone(),
            ));
            track_task(&tasks_for_setup, discovery_task);
            let health_task = tauri::async_runtime::spawn(network::peer_cache_refresh_loop(
                settings_for_discovery,
                pool_for_setup.clone(),
                Some(handle.clone()),
                shutdown_for_setup.clone(),
            ));
            track_task(&tasks_for_setup, health_task);
            track_task(
                &tasks_for_setup,
                start_storage_monitor(
                    db_for_storage_monitor,
                    Some(handle.clone()),
                    settings_for_storage,
                    shutdown_for_setup.clone(),
                ),
            );

            tauri::async_runtime::spawn(coordinate_shutdown(
                handle.clone(),
                pool_for_setup,
                shutdown_for_setup,
                tasks_for_setup,
            ));

            info!("TailSync v2 initialized successfully");
            Ok(())
        })
        .invoke_handler(include!("tauri-handler.generated.rs"))
        .run(tauri::generate_context!())?;
    Ok(())
}

#[cfg(test)]
mod shutdown_tests {
    use super::{
        stop_background_tasks, track_task, BackgroundTasks, BACKGROUND_TASK_SHUTDOWN_TIMEOUT,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    };

    struct DropSignal(Arc<AtomicBool>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn tasks() -> BackgroundTasks {
        Arc::new(StdMutex::new(Vec::new()))
    }

    #[tokio::test]
    async fn completed_shutdown_tasks_are_not_polled_twice() {
        let tasks = tasks();
        track_task(
            &tasks,
            tauri::async_runtime::JoinHandle::Tokio(tokio::spawn(async {})),
        );

        stop_background_tasks(tasks.clone(), std::time::Duration::from_secs(1)).await;

        assert!(tasks.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn overdue_shutdown_tasks_are_aborted() {
        let tasks = tasks();
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_for_task = dropped.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        track_task(
            &tasks,
            tauri::async_runtime::JoinHandle::Tokio(tokio::spawn(async move {
                let _drop_signal = DropSignal(dropped_for_task);
                let _ = started_tx.send(());
                std::future::pending::<()>().await;
            })),
        );
        started_rx.await.expect("background task should start");

        stop_background_tasks(tasks, std::time::Duration::from_millis(1)).await;

        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn stalled_shutdown_tasks_stay_within_the_interactive_exit_budget() {
        let tasks = tasks();
        track_task(
            &tasks,
            tauri::async_runtime::JoinHandle::Tokio(tokio::spawn(std::future::pending())),
        );

        let started = tokio::time::Instant::now();
        stop_background_tasks(tasks, BACKGROUND_TASK_SHUTDOWN_TIMEOUT).await;

        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "stalled shutdown took {:?}",
            started.elapsed()
        );
    }
}
