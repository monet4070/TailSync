use super::*;
use crate::crypto::Settings;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{BufReader, Read, Write};

const OWNER_FILE_NAME: &str = "storage-owner-v1";
const STORAGE_MARKER_NAME: &str = ".tailsync-storage-v1";
const STORAGE_FREE_SPACE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
const STORAGE_STATUS_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(5);

/// Serializes storage-tree migration with the background file-encryption
/// worker. Both operations use an independent SQLite connection and therefore
/// cannot rely on `HistoryDB`'s application mutex for a consistent snapshot.
pub(super) static STORAGE_MAINTENANCE_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

pub type PersistStorageSettings =
    std::sync::Arc<dyn Fn(&Settings) -> Result<(), String> + Send + Sync>;

/// Platform hooks for [`migrate_storage_with_rollback`]. Everything that
/// lives outside the core crate (transfer-progress state, notifications,
/// settings persistence) is injected so the orchestration stays testable.
/// The hook references must be `Send + Sync` because the orchestration is
/// awaited from Tauri command futures.
pub struct StorageMigrationHooks<'a> {
    /// How long to wait for active transfers to become idle.
    pub wait_timeout: std::time::Duration,
    /// Reports whether file transfers are still active; polled until idle.
    pub has_active_transfers: &'a (dyn Fn() -> bool + Send + Sync),
    /// Called once transfers are idle, right before the migration starts.
    pub notify: Option<&'a (dyn Fn() + Send + Sync)>,
    /// Persists the settings after the new root has been assigned.
    pub persist_settings: PersistStorageSettings,
}

/// Reasons a storage-parent migration can fail once the platform surfaces
/// have been peeled away. The platform formats these into user-facing
/// messages so each surface keeps its exact error strings.
#[derive(Debug)]
pub enum StorageMigrationFailure {
    /// Transfers never became idle within `wait_timeout`.
    TimedOutWaitingForTransfers,
    /// The migration itself failed.
    Migrate(String),
    /// The new root could not be persisted; the active store was not switched.
    SaveFailed { save_error: String },
}

/// Wait for active transfers to finish, migrate the storage to a new parent
/// directory, and persist the new root before switching the active store.
pub async fn migrate_storage_with_rollback(
    database: &std::sync::Arc<tokio::sync::Mutex<HistoryDB>>,
    settings: &std::sync::Arc<tokio::sync::Mutex<Settings>>,
    parent: &Path,
    hooks: StorageMigrationHooks<'_>,
) -> Result<StorageMigrationResult, StorageMigrationFailure> {
    let wait_deadline = tokio::time::Instant::now() + hooks.wait_timeout;
    while (hooks.has_active_transfers)() {
        if tokio::time::Instant::now() >= wait_deadline {
            return Err(StorageMigrationFailure::TimedOutWaitingForTransfers);
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    if let Some(notify) = hooks.notify {
        notify();
    }
    let mut settings_guard = settings.clone().lock_owned().await;
    let parent = parent.to_path_buf();
    let database_for_migration = database.clone();
    let persist_settings = hooks.persist_settings;
    tokio::task::spawn_blocking(move || {
        let _maintenance_guard = STORAGE_MAINTENANCE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut database_guard = database_for_migration.blocking_lock();
        database_guard.migrate_storage_parent(&parent, |result| {
            let previous_storage_root = settings_guard.storage_root.clone();
            settings_guard.storage_root = Some(result.new_root.clone());
            if let Err(error) = persist_settings(&settings_guard) {
                settings_guard.storage_root = previous_storage_root;
                return Err(error);
            }
            Ok(())
        })
    })
    .await
    .map_err(|error| StorageMigrationFailure::Migrate(error.to_string()))?
}

#[derive(Serialize, Deserialize)]
struct StorageMarker {
    owner_id: String,
}

impl HistoryDB {
    fn storage_status_snapshot(&self) -> StorageStatusSnapshot {
        StorageStatusSnapshot {
            root: self
                .image_history_dir
                .parent()
                .unwrap_or(&self.image_history_dir)
                .to_path_buf(),
            quota_bytes: self.storage_quota_bytes,
            available: self.storage_available,
        }
    }

    pub fn storage_status(&self) -> StorageStatus {
        storage_status_for(self.storage_status_snapshot())
    }

    /// Ensure a complete incoming batch can be retained without exceeding the
    /// configured quota. The oldest unpinned external payload is evicted first;
    /// inline rows cannot make physical room without a database compaction.
    pub fn reserve_for_file_batch(
        &mut self,
        incoming_bytes: u64,
        encrypted_copy_bytes: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(observer) = &self.storage_work_observer {
            observer("quota");
        }
        if !self.storage_available {
            return Err("Configured storage is unavailable; file transfer is paused".into());
        }
        let required_free = required_free_space_for_batch(incoming_bytes, encrypted_copy_bytes);
        let storage_root = self.storage_status_snapshot().root;
        crate::private_fs::create_private_dir_all(&storage_root)?;
        let available = fs2::available_space(&storage_root)?;
        if available < required_free {
            return Err(format!(
                "Not enough free disk space for this file batch ({} bytes available, {} bytes required)",
                available, required_free
            )
            .into());
        }
        // Measure the physical baseline ONCE, then subtract the bytes each
        // eviction provably removed. Rescanning the whole storage tree per
        // eviction held the database lock and blocked history queries
        // (S4-P1-3). If an eviction frees nothing provable, re-measure so the
        // loop cannot spin on a stale baseline.
        let mut used = bulk_storage_size(&storage_root)?;
        loop {
            if used.saturating_add(incoming_bytes) <= self.storage_quota_bytes {
                return Ok(());
            }
            // Unlink fails closed if any live identity is uncertain. Stop
            // before deleting rows that could not reclaim their payloads.
            self.validate_live_payload_references()?;
            let Some(id) = self.oldest_evictable_external_payload_id()? else {
                return Err(format!(
                    "Storage quota is full: {} bytes are used against a {} byte quota and the remaining evictable history is inline only, so cleanup cannot reduce disk usage; file transfer is paused",
                    used, self.storage_quota_bytes
                ).into());
            };
            let ids = self.expand_batch_groups(vec![id])?;
            // The delete also truncates the WAL, which the baseline counted, so
            // credit both the payload bytes that provably left the disk and the
            // WAL bytes the checkpoint reclaimed. Without the latter the loop
            // over-estimates usage and evicts more history than the quota needs.
            let files_before = bulk_storage_file_bytes(&storage_root);
            let freed = self.delete_entries(&ids)?;
            let files_after = bulk_storage_file_bytes(&storage_root);
            // Credit the payload bytes that left the disk plus the NET change of
            // the db/wal/shm trio: the delete truncates the WAL but also grows the
            // database. Crediting only the payload bytes (or only the WAL) leaves
            // `used` under-stated and lets the loop exit above the quota.
            let credited = i128::from(freed) + i128::from(files_before) - i128::from(files_after);
            if credited <= 0 {
                used = bulk_storage_size(&storage_root)?;
                if used.saturating_add(incoming_bytes) > self.storage_quota_bytes {
                    return Err(
                        "Storage cleanup did not reclaim physical space; file transfer is paused"
                            .into(),
                    );
                }
            } else {
                used = used.saturating_sub(u64::try_from(credited).unwrap_or(u64::MAX));
            }
        }
    }

    pub(super) fn check_archive_storage_reservation(
        &self,
        incoming_bytes: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let root = self.storage_status_snapshot().root;
        let required = required_free_space_for_batch(incoming_bytes, 0);
        if fs2::available_space(&root)? < required {
            return Err("Insufficient free storage for resource archive".into());
        }
        if bulk_storage_size(&root)?.saturating_add(incoming_bytes) > self.storage_quota_bytes {
            return Err("Storage quota exceeded for resource archive".into());
        }
        Ok(())
    }

    /// Find the oldest unpinned row that owns an external encrypted payload.
    /// Inline text and images remain intact when the physical quota is full.
    fn oldest_evictable_external_payload_id(
        &self,
    ) -> Result<Option<i64>, Box<dyn std::error::Error>> {
        let mut statement = self.conn.prepare(
            "SELECT id, type, data FROM history WHERE pinned = 0 ORDER BY timestamp ASC, id ASC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in rows {
            let (id, entry_type, stored) = row?;
            if self.protected_history.contains(&id) {
                continue;
            }
            let external = match entry_type.as_str() {
                "file" => decode_file_reference(&stored).is_some(),
                "image" => decode_image_reference(&stored).is_some(),
                "composite" => !self.composite_part_payloads(&[id])?.is_empty(),
                _ => false,
            };
            if external {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    pub fn set_pinned(&mut self, id: i64, pinned: bool) -> Result<(), Box<dyn std::error::Error>> {
        // Legacy callers retain the old name, but must use the same atomic
        // logical-item semantics as the favorites API.
        self.set_favorite(id, pinned)
            .map(|_| ())
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)?;
        Ok(())
    }

    /// Copy all bulk data into `<parent>/TailSync Data`, verify every file and
    /// SQLite, persist the new root, then switch this open database to the new
    /// location. The old location is retained for explicit user cleanup.
    pub fn migrate_storage_parent(
        &mut self,
        parent: &Path,
        persist_settings: impl FnOnce(&StorageMigrationResult) -> Result<(), String>,
    ) -> Result<StorageMigrationResult, StorageMigrationFailure> {
        let target = parent.join(STORAGE_DIRECTORY_NAME);
        let (result, mut replacement) = self
            .prepare_storage_parent(parent)
            .map_err(|error| StorageMigrationFailure::Migrate(error.to_string()))?;
        if let Err(save_error) = persist_settings(&result) {
            drop(replacement);
            let _ = fs::remove_dir_all(&target);
            return Err(StorageMigrationFailure::SaveFailed { save_error });
        }
        replacement.max_history = self.max_history;
        replacement.storage_quota_bytes = self.storage_quota_bytes;
        paths::set_storage_dir(target);
        *self = replacement;
        Ok(result)
    }

    fn prepare_storage_parent(
        &self,
        parent: &Path,
    ) -> Result<(StorageMigrationResult, Self), Box<dyn std::error::Error>> {
        // A disk-tree copy cannot carry RAM-only acknowledged history. Fail
        // before touching either root or settings; configured recovery adopts
        // those rows first, after which ordinary relocation is safe.
        if !self.storage_available {
            return Err("StorageUnavailableWithPendingHistory: restore access to the current storage location and wait for history recovery before moving TailSync data; keep TailSync running to preserve in-memory history".into());
        }
        if !self.protected_history.is_empty() {
            return Err("Pending clipboard history must settle before changing storage".into());
        }
        validate_storage_dir(parent)?;
        let old_root = get_storage_dir();
        let target = parent.join(STORAGE_DIRECTORY_NAME);
        if paths_overlap(&old_root, &target)? {
            return Err("The new TailSync storage must not overlap the active storage".into());
        }

        fs::create_dir_all(parent)?;
        let owner_id = load_or_create_owner_id()?;
        validate_existing_target(&target, &owner_id)?;
        // Busy semantics: continue. A blocked TRUNCATE returns busy=1 (not an
        // error). The copy below includes -wal and -shm and replays the WAL, so a
        // skipped truncation does not lose committed frames. See
        // docs/remediation/wal-checkpoint-semantics.md for the separate,
        // pre-existing non-atomic copy hazard.
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
        let old_size_bytes = bulk_storage_size(&old_root)?;
        let required_free = old_size_bytes.saturating_add(STORAGE_FREE_SPACE_MARGIN_BYTES);
        let available = fs2::available_space(parent)?;
        if available < required_free {
            return Err(format!(
                "Not enough free disk space to move TailSync data ({} bytes available, {} bytes required)",
                available, required_free
            )
            .into());
        }
        let staging = parent.join(format!(
            ".tailsync-migrating-{:016x}",
            rand::random::<u64>()
        ));
        crate::private_fs::create_private_dir_all(&staging)?;

        let migration = (|| -> Result<(), Box<dyn std::error::Error>> {
            copy_bulk_storage_verified(&old_root, &staging)?;
            write_marker(&staging, &owner_id)?;
            verify_sqlite(&staging.join("history-v2.db"))?;
            fs::rename(&staging, &target)?;
            Ok(())
        })();
        if let Err(error) = migration {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }

        let replacement = match Self::open_at_with_policy(&target, MigrationPolicy::LegacyOnly) {
            Ok(replacement) => replacement,
            Err(error) => {
                let _ = fs::remove_dir_all(&target);
                return Err(error);
            }
        };

        Ok((
            StorageMigrationResult {
                new_root: target.to_string_lossy().into_owned(),
                old_root: old_root.to_string_lossy().into_owned(),
                old_size_bytes,
            },
            replacement,
        ))
    }

    pub fn reopen_storage_at(&mut self, root: &Path) -> Result<(), Box<dyn std::error::Error>> {
        if !self.protected_history.is_empty() {
            return Err("Pending clipboard history must settle before changing storage".into());
        }
        let previous_root = get_storage_dir();
        if !self.storage_available && !paths_equivalent(&previous_root, root) {
            return Err("StorageUnavailableWithPendingHistory: recover the current storage location before switching roots".into());
        }
        configure_storage_dir(Some(root))?;
        // Relocation copies an already-open store. Preserve its schema; startup
        // upgrades run outside the maintenance lock and make their own snapshots.
        let replacement = match Self::open_at_with_policy(root, MigrationPolicy::LegacyOnly) {
            Ok(database) => database,
            Err(error) => {
                let _ = configure_storage_dir(Some(&previous_root));
                return Err(error);
            }
        };
        if let Err(error) = self.adopt_replacement(replacement) {
            let _ = configure_storage_dir(Some(&previous_root));
            return Err(error);
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Eq)]
struct StorageStatusSnapshot {
    root: PathBuf,
    quota_bytes: u64,
    available: bool,
}

struct StorageStatusCacheEntry {
    snapshot: StorageStatusSnapshot,
    measured_at: std::time::Instant,
    status: StorageStatus,
}

static STORAGE_STATUS_SCAN_CACHE: std::sync::LazyLock<
    tokio::sync::Mutex<Option<StorageStatusCacheEntry>>,
> = std::sync::LazyLock::new(|| tokio::sync::Mutex::new(None));

/// Measure storage outside the application DB mutex. The snapshot contains
/// only immutable configuration; recursive directory walking happens on a
/// blocking worker and cannot delay history queries or runtime snapshots.
pub async fn storage_status_async(
    database: &std::sync::Arc<tokio::sync::Mutex<HistoryDB>>,
) -> StorageStatus {
    loop {
        let snapshot = database.lock().await.storage_status_snapshot();
        let mut cache = STORAGE_STATUS_SCAN_CACHE.lock().await;
        if let Some(entry) = cache.as_ref() {
            if entry.snapshot == snapshot && entry.measured_at.elapsed() < STORAGE_STATUS_CACHE_TTL
            {
                return entry.status.clone();
            }
        }

        // Holding only the scan-cache mutex coalesces concurrent status
        // requests without blocking database queries. The database mutex was
        // released before the recursive walk starts.
        let measured_snapshot = snapshot.clone();
        let fallback = snapshot.clone();
        let status = match tokio::task::spawn_blocking(move || {
            storage_status_for(measured_snapshot)
        })
        .await
        {
            Ok(status) => status,
            Err(error) => StorageStatus {
                root: fallback.root.to_string_lossy().into_owned(),
                used_bytes: 0,
                quota_bytes: fallback.quota_bytes,
                available: false,
                error: Some(format!("storage measurement task failed: {error}")),
            },
        };

        // A storage migration may have completed during the walk. Never
        // publish or cache a measurement for an obsolete root/configuration.
        if database.lock().await.storage_status_snapshot() != snapshot {
            drop(cache);
            continue;
        }
        *cache = Some(StorageStatusCacheEntry {
            snapshot,
            measured_at: std::time::Instant::now(),
            status: status.clone(),
        });
        return status;
    }
}

fn storage_status_for(snapshot: StorageStatusSnapshot) -> StorageStatus {
    let root = snapshot.root;
    if !snapshot.available {
        return StorageStatus {
            root: root.to_string_lossy().into_owned(),
            used_bytes: 0,
            quota_bytes: snapshot.quota_bytes,
            available: false,
            error: Some("Configured storage is unavailable".to_string()),
        };
    }
    match bulk_storage_size(&root) {
        Ok(used_bytes) => StorageStatus {
            root: root.to_string_lossy().into_owned(),
            used_bytes,
            quota_bytes: snapshot.quota_bytes,
            available: true,
            error: None,
        },
        Err(error) => StorageStatus {
            root: root.to_string_lossy().into_owned(),
            used_bytes: 0,
            quota_bytes: snapshot.quota_bytes,
            available: false,
            error: Some(error.to_string()),
        },
    }
}

fn required_free_space_for_batch(incoming_bytes: u64, encrypted_copy_bytes: u64) -> u64 {
    incoming_bytes
        .saturating_add(encrypted_copy_bytes)
        .saturating_add(STORAGE_FREE_SPACE_MARGIN_BYTES)
}

pub fn delete_old_storage(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let current = get_storage_dir();
    if paths_overlap(path, &current)? {
        return Err("Cannot delete the active TailSync storage".into());
    }
    if paths_equivalent(path, &get_data_dir()) {
        for name in bulk_storage_names() {
            let target = path.join(name);
            if target.is_dir() {
                match fs::remove_dir_all(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            } else {
                match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        return Ok(());
    }
    let owner_id = load_or_create_owner_id()?;
    let marker: StorageMarker = serde_json::from_slice(&fs::read(path.join(STORAGE_MARKER_NAME))?)?;
    if marker.owner_id != owner_id {
        return Err("The old storage directory belongs to another installation".into());
    }
    fs::remove_dir_all(path)?;
    Ok(())
}

fn load_or_create_owner_id() -> Result<String, Box<dyn std::error::Error>> {
    let path = get_data_dir().join(OWNER_FILE_NAME);
    match fs::read_to_string(&path) {
        Ok(value) if !value.trim().is_empty() => return Ok(value.trim().to_string()),
        Ok(_) => return Err("Storage owner marker is empty".into()),
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        Err(_) => {}
    }
    let value = hex::encode(rand::random::<[u8; 16]>());
    crate::private_fs::write_private_file(&path, value.as_bytes())?;
    Ok(value)
}

fn validate_existing_target(
    target: &Path,
    owner_id: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if !target.exists() {
        return Ok(());
    }
    let marker_path = target.join(STORAGE_MARKER_NAME);
    let marker: StorageMarker = serde_json::from_slice(&fs::read(&marker_path).map_err(|_| {
        format!(
            "{} already exists and is not an owned TailSync storage directory",
            target.display()
        )
    })?)?;
    if marker.owner_id != owner_id {
        return Err("The selected TailSync storage belongs to another installation".into());
    }
    Err("The selected TailSync storage already contains data".into())
}

fn write_marker(root: &Path, owner_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    let marker = serde_json::to_vec_pretty(&StorageMarker {
        owner_id: owner_id.to_string(),
    })?;
    crate::private_fs::write_private_file(&root.join(STORAGE_MARKER_NAME), &marker)?;
    Ok(())
}

fn paths_equivalent(left: &Path, right: &Path) -> bool {
    let left = left.canonicalize().unwrap_or_else(|_| left.to_path_buf());
    let right = right.canonicalize().unwrap_or_else(|_| right.to_path_buf());
    if cfg!(windows) {
        left.to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    } else {
        left == right
    }
}

fn paths_overlap(left: &Path, right: &Path) -> std::io::Result<bool> {
    fn resolve(path: &Path) -> std::io::Result<PathBuf> {
        let mut resolved = PathBuf::new();
        for component in std::path::absolute(path)?.components() {
            match component {
                std::path::Component::ParentDir => {
                    resolved.pop();
                }
                std::path::Component::CurDir => {}
                std::path::Component::Normal(name) => {
                    resolved.push(name);
                    match resolved.canonicalize() {
                        Ok(canonical) => resolved = canonical,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                }
                component => resolved.push(component.as_os_str()),
            }
        }
        Ok(if cfg!(windows) {
            PathBuf::from(resolved.to_string_lossy().to_lowercase())
        } else {
            resolved
        })
    }
    let left = resolve(left)?;
    let right = resolve(right)?;
    Ok(left.starts_with(&right) || right.starts_with(&left))
}

fn copy_directory_verified(source: &Path, target: &Path) -> Result<(), Box<dyn std::error::Error>> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let source_path = entry.path();
        if source_path.file_name().and_then(|name| name.to_str()) == Some(STORAGE_MARKER_NAME) {
            continue;
        }
        let target_path = target.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            return Err(format!(
                "Storage migration refuses symbolic link {}",
                source_path.display()
            )
            .into());
        }
        if file_type.is_dir() {
            crate::private_fs::create_private_dir_all(&target_path)?;
            copy_directory_verified(&source_path, &target_path)?;
        } else if file_type.is_file() {
            copy_file_verified(&source_path, &target_path)?;
        } else {
            return Err(format!(
                "Storage migration refuses unsupported entry {}",
                source_path.display()
            )
            .into());
        }
    }
    Ok(())
}

fn bulk_storage_names() -> [&'static str; 7] {
    [
        "history-v2.db",
        "history-v2.db-wal",
        "history-v2.db-shm",
        "file-history",
        "image-history",
        "incoming",
        "clipboard-files",
    ]
}

fn copy_bulk_storage_verified(
    source: &Path,
    target: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    for name in bulk_storage_names() {
        let source_path = source.join(name);
        if !source_path.exists() {
            continue;
        }
        let target_path = target.join(name);
        let metadata = fs::symlink_metadata(&source_path)?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "Storage migration refuses symbolic link {}",
                source_path.display()
            )
            .into());
        }
        if metadata.is_dir() {
            crate::private_fs::create_private_dir_all(&target_path)?;
            copy_directory_verified(&source_path, &target_path)?;
        } else if metadata.is_file() {
            copy_file_verified(&source_path, &target_path)?;
        } else {
            return Err(format!(
                "Storage migration refuses unsupported entry {}",
                source_path.display()
            )
            .into());
        }
    }
    Ok(())
}

/// Test-only observability for S4-P1-3: the quota loop must measure a physical
/// baseline once and then subtract provably freed bytes, rather than rescanning
/// the whole storage tree (while holding the database lock) after every eviction.
/// Scoped per storage root so parallel unit tests scanning their own temp dirs
/// cannot contaminate this assertion.
#[cfg(test)]
static BULK_STORAGE_SIZE_SCANS_BY_ROOT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
fn bulk_storage_scan_key(root: &Path) -> PathBuf {
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

#[cfg(test)]
fn reset_bulk_storage_size_scans_for(root: &Path) {
    BULK_STORAGE_SIZE_SCANS_BY_ROOT
        .lock()
        .unwrap()
        .insert(bulk_storage_scan_key(root), 0);
}

#[cfg(test)]
fn bulk_storage_size_scans_for(root: &Path) -> usize {
    BULK_STORAGE_SIZE_SCANS_BY_ROOT
        .lock()
        .unwrap()
        .get(&bulk_storage_scan_key(root))
        .copied()
        .unwrap_or(0)
}

/// Combined size of the three single-file bulk entries (db, wal, shm). Three
/// stats, so the quota loop can credit their net change per eviction — the delete
/// truncates the WAL but also grows the database — without rescanning the storage
/// tree.
fn bulk_storage_file_bytes(root: &Path) -> u64 {
    ["history-v2.db", "history-v2.db-wal", "history-v2.db-shm"]
        .into_iter()
        .filter_map(|name| fs::metadata(root.join(name)).ok())
        .map(|meta| meta.len())
        .sum()
}

/// Size of the WAL file, or 0 when it is absent. Test-only now that the quota
/// loop credits the whole db/wal/shm trio.
#[cfg(test)]
fn wal_bytes(root: &Path) -> u64 {
    fs::metadata(root.join("history-v2.db-wal"))
        .map(|meta| meta.len())
        .unwrap_or(0)
}

fn bulk_storage_size(root: &Path) -> std::io::Result<u64> {
    #[cfg(test)]
    {
        *BULK_STORAGE_SIZE_SCANS_BY_ROOT
            .lock()
            .unwrap()
            .entry(bulk_storage_scan_key(root))
            .or_insert(0) += 1;
    }
    let _ = fs::read_dir(root)?;
    let mut total = 0_u64;
    for name in bulk_storage_names() {
        let path = root.join(name);
        if !path.exists() {
            continue;
        }
        total = total.saturating_add(if path.is_dir() {
            directory_size(&path)?
        } else {
            path.metadata()?.len()
        });
    }
    Ok(total)
}

pub(super) fn copy_file_verified(
    source: &Path,
    target: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut reader = BufReader::new(fs::File::open(source)?);
    let mut writer = crate::private_fs::create_private_file(target)?;
    let mut source_hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        source_hasher.update(&buffer[..count]);
        writer.write_all(&buffer[..count])?;
    }
    writer.sync_all()?;
    let copied_hash = hash_file(target)?;
    if source_hasher.finalize() != copied_hash {
        return Err(format!(
            "Storage migration verification failed for {}",
            source.display()
        )
        .into());
    }
    Ok(())
}

pub(super) fn hash_file(path: &Path) -> std::io::Result<blake3::Hash> {
    let mut reader = BufReader::new(fs::File::open(path)?);
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(hasher.finalize())
}

fn verify_sqlite(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if !path.exists() {
        return Ok(());
    }
    let connection = Connection::open(path)?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(
            format!("Migrated history database failed integrity check: {integrity}").into(),
        );
    }
    Ok(())
}

fn directory_size(path: &Path) -> std::io::Result<u64> {
    let mut total = 0_u64;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        total = if metadata.is_dir() {
            total.saturating_add(directory_size(&entry.path())?)
        } else if metadata.is_file() {
            total.saturating_add(metadata.len())
        } else {
            total
        };
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_preflight_accounts_for_encrypted_history_copy_and_margin() {
        assert_eq!(
            required_free_space_for_batch(1024, 1024),
            2 * 1024 + STORAGE_FREE_SPACE_MARGIN_BYTES
        );
        assert_eq!(required_free_space_for_batch(u64::MAX, 1024), u64::MAX);
        // A resumed 1 GiB batch with 512 MiB already on disk still needs
        // room for the remaining plaintext and the complete encrypted copy.
        assert_eq!(
            required_free_space_for_batch(512 * 1024 * 1024, 1024 * 1024 * 1024),
            1536 * 1024 * 1024 + STORAGE_FREE_SPACE_MARGIN_BYTES
        );
    }

    #[test]
    fn corrupt_sqlite_is_rejected_during_migration_verification() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-corrupt-migration-{:016x}",
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("history-v2.db");
        fs::write(&path, b"not a sqlite database").unwrap();
        assert!(verify_sqlite(&path).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verified_storage_copy_preserves_files_and_valid_sqlite() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-valid-migration-{:016x}",
            rand::random::<u64>()
        ));
        let source = root.join("source");
        let target = root.join("target");
        fs::create_dir_all(source.join("file-history")).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(source.join("file-history").join("payload.bin"), b"payload").unwrap();
        let connection = Connection::open(source.join("history-v2.db")).unwrap();
        connection
            .execute_batch("CREATE TABLE history (id INTEGER PRIMARY KEY);")
            .unwrap();
        drop(connection);

        copy_bulk_storage_verified(&source, &target).unwrap();
        verify_sqlite(&target.join("history-v2.db")).unwrap();
        assert_eq!(
            fs::read(target.join("file-history").join("payload.bin")).unwrap(),
            b"payload"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&target.join("file-history")), 0o700);
            assert_eq!(
                mode(&target.join("file-history").join("payload.bin")),
                0o600
            );
            assert_eq!(mode(&target.join("history-v2.db")), 0o600);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn verified_storage_copy_rejects_symlink_entries() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-symlink-migration-{:016x}",
            rand::random::<u64>()
        ));
        let source = root.join("source");
        let target = root.join("target");
        let outside = root.join("outside.bin");
        fs::create_dir_all(source.join("file-history")).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, source.join("file-history").join("linked.bin"))
            .unwrap();

        assert!(copy_bulk_storage_verified(&source, &target).is_err());
        assert!(!target.join("file-history").join("linked.bin").exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn existing_target_requires_the_same_owner_marker() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-storage-owner-{:016x}",
            rand::random::<u64>()
        ));
        fs::create_dir_all(&root).unwrap();
        write_marker(&root, "another-owner").unwrap();
        let error = validate_existing_target(&root, "this-owner").unwrap_err();
        assert!(error.to_string().contains("another installation"));
        fs::remove_dir_all(root).unwrap();
    }

    fn temp_migration_base(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tailsync-{name}-{:016x}", rand::random::<u64>()))
    }

    fn test_database(root: &Path) -> std::sync::Arc<tokio::sync::Mutex<HistoryDB>> {
        std::sync::Arc::new(tokio::sync::Mutex::new(HistoryDB::open_at(root).unwrap()))
    }

    /// Serializes the tests that reconfigure the process-global storage
    /// directory so concurrent migration tests cannot steal each other's
    /// storage root.
    fn migration_global_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[test]
    fn storage_paths_overlap_through_missing_children_and_parent_components() {
        let base = temp_migration_base("storage-overlap");
        let root = base.join("store");
        fs::create_dir_all(&root).unwrap();
        for candidate in [
            root.clone(),
            base.clone(),
            root.join("missing").join("child"),
            base.join("missing").join("..").join("store"),
        ] {
            assert!(paths_overlap(&root, &candidate).unwrap(), "{candidate:?}");
            assert!(paths_overlap(&candidate, &root).unwrap(), "{candidate:?}");
        }
        assert!(!paths_overlap(&root, &base.join("store-other")).unwrap());
        #[cfg(windows)]
        assert!(paths_overlap(
            &root,
            &PathBuf::from(root.to_string_lossy().to_uppercase()).join("missing")
        )
        .unwrap());
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn storage_paths_overlap_through_a_symlink_with_missing_children() {
        let base = temp_migration_base("storage-overlap-symlink");
        let root = base.join("store");
        let alias = base.join("alias");
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        assert!(paths_overlap(&root, &alias.join("missing").join("child")).unwrap());
        assert!(paths_overlap(&alias, &root.join("missing")).unwrap());
        assert!(paths_overlap(
            &root,
            &base.join("missing").join("..").join("alias").join("child")
        )
        .unwrap());
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn storage_migration_rejects_equal_ancestor_and_descendant_targets() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("migration-overlap");
        let old_root = base
            .join(STORAGE_DIRECTORY_NAME)
            .join("nested")
            .join(STORAGE_DIRECTORY_NAME);
        configure_storage_dir(Some(&old_root)).unwrap();
        let database = test_database(&old_root);
        let id = database
            .lock()
            .await
            .prepare_legacy_text("keep history", "self")
            .unwrap();
        database.lock().await.release_history(id);
        for parent in [
            base.clone(),
            old_root.parent().unwrap().to_path_buf(),
            old_root.join("missing"),
        ] {
            let error = database
                .lock()
                .await
                .migrate_storage_parent(&parent, |_| {
                    panic!("overlapping storage must not save settings")
                })
                .unwrap_err();
            assert!(
                matches!(error, StorageMigrationFailure::Migrate(ref detail) if detail.contains("overlap"))
            );
            assert_eq!(get_storage_dir(), old_root);
            assert_eq!(database.lock().await.get_data(id).unwrap(), b"keep history");
        }
        assert!(!old_root.join("missing").exists());
        #[cfg(unix)]
        {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&old_root, &alias).unwrap();
            assert!(
                matches!(database.lock().await.migrate_storage_parent(&alias.join("missing"), |_| panic!("aliased storage must not save settings")), Err(StorageMigrationFailure::Migrate(ref error)) if error.contains("overlap"))
            );
            assert!(!old_root.join("missing").exists());
        }
        drop(database);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn old_storage_cleanup_rejects_the_active_tree_and_its_ancestors() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("cleanup-overlap");
        let current = base.join("active");
        let child = current.join("child");
        configure_storage_dir(Some(&current)).unwrap();
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("keep.bin"), b"keep").unwrap();
        for candidate in [&base, &current, &child] {
            assert!(delete_old_storage(candidate)
                .unwrap_err()
                .to_string()
                .contains("active TailSync storage"));
            assert_eq!(fs::read(child.join("keep.bin")).unwrap(), b"keep");
        }
        #[cfg(unix)]
        {
            let alias = base.join("alias");
            std::os::unix::fs::symlink(&current, &alias).unwrap();
            assert!(delete_old_storage(&alias)
                .unwrap_err()
                .to_string()
                .contains("active TailSync storage"));
        }
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn batch_preflight_stops_when_only_inline_history_can_be_evicted() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("preflight-inline");
        configure_storage_dir(Some(&base)).unwrap();
        let database = test_database(&base);
        for index in 0..3 {
            database
                .lock()
                .await
                .add_text(&format!("inline {index}"), "self")
                .unwrap();
        }
        database.lock().await.set_storage_quota(1);

        // SQLite does not shrink its file for inline deletes, so the preflight
        // must report a physical shortage rather than delete the whole history.
        let error = database
            .lock()
            .await
            .reserve_for_file_batch(1024, 1024)
            .unwrap_err()
            .to_string();
        assert!(error.contains("inline only"), "unexpected error: {error}");
        let count: i64 = database
            .lock()
            .await
            .conn
            .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 3, "quota preflight must preserve inline history");

        drop(database);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn quota_preflight_preserves_rows_when_live_payload_references_are_invalid() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("quota-invalid-reference");
        configure_storage_dir(Some(&base)).unwrap();
        let mut database = HistoryDB::open_at(&base).unwrap();
        let keep = database.add_file("keep.bin", b"keep me", "self").unwrap();
        database
            .add_file("broken.bin", b"broken reference", "self")
            .unwrap();
        let id = database.conn.last_insert_rowid();
        database
            .conn
            .execute(
                "UPDATE history SET data=?1, pinned=1 WHERE id=?2",
                params![b"TSFILE1\0invalid".as_slice(), id],
            )
            .unwrap();
        database.set_storage_quota(1);
        assert!(database.reserve_for_file_batch(1024, 1024).is_err());
        let count: i64 = database
            .conn
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
            .unwrap();
        drop(database);
        configure_storage_dir(Some(&original)).unwrap();
        assert!(keep.exists());
        fs::remove_dir_all(base).unwrap();
        assert_eq!(
            count, 2,
            "quota must stop before deleting rows when unlink is fail-closed"
        );
    }

    /// S4-P1-3: the delete truncates the WAL, and the baseline counted it. If the
    /// loop does not credit that reclaimed space it over-estimates usage and evicts
    /// more history than the quota requires.
    #[tokio::test]
    async fn quota_eviction_credits_the_wal_the_delete_reclaims() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("quota-wal-credit");
        configure_storage_dir(Some(&base)).unwrap();
        let database = test_database(&base);

        let payload_size = 1_u64 << 20;
        let source_dir = base.join("payload-sources");
        fs::create_dir_all(&source_dir).unwrap();
        for index in 0..4_u8 {
            let payload = vec![index + 1; usize::try_from(payload_size).unwrap()];
            let source = source_dir.join(format!("payload-{index}.bin"));
            fs::write(&source, &payload).unwrap();
            database
                .lock()
                .await
                .add_file_from_path(
                    &format!("payload-{index}.bin"),
                    &source,
                    blake3::hash(&payload).to_hex().as_ref(),
                    payload_size,
                    "peer",
                )
                .unwrap();
        }
        // Grow the WAL so the reclaimed space is large enough to matter. Inline
        // entries stay inside SQLite, so only the WAL moves.
        for index in 0..160 {
            database
                .lock()
                .await
                .add_text(&format!("inline {index} {}", "x".repeat(2048)), "self")
                .unwrap();
        }

        let dir = get_storage_dir();
        let live = bulk_storage_size(&dir).unwrap();
        let wal = wal_bytes(&dir);
        assert!(wal > 100_000, "the test needs a non-trivial WAL, got {wal}");

        // One eviction plus the reclaimed WAL satisfies this quota; payload bytes
        // alone do not.
        // The shortfall is one payload plus 1.5 WALs, so the true credit
        // (payload + the reclaimed WAL) needs TWO evictions, while an
        // over-credited WAL (counted twice) would stop after one and breach the
        // quota.
        let quota = live
            .saturating_sub(payload_size)
            .saturating_sub(wal.saturating_mul(3) / 2)
            + 1024;
        database.lock().await.set_storage_quota(quota);
        let before: i64 = database
            .lock()
            .await
            .conn
            .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
            .unwrap();

        database
            .lock()
            .await
            .reserve_for_file_batch(1024, 1024)
            .expect("eviction plus the reclaimed WAL should make room");

        let after: i64 = database
            .lock()
            .await
            .conn
            .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
            .unwrap();
        // Quota compliance is the robust check: an over-credited WAL lets the loop
        // exit an eviction early, leaving real usage above the quota, while an
        // under-credited WAL makes it evict until the payloads run out and the
        // reserve above fails instead.
        let used_after = bulk_storage_size(&dir).unwrap();
        assert!(
            used_after + 1024 <= quota,
            "the quota must hold after eviction: used={used_after} quota={quota}"
        );
        assert!(
            after < before,
            "the reserve was expected to evict something: before={before} after={after}"
        );

        drop(database);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    /// S4-P1-3: several evictions must not rescan the whole storage tree on every
    /// iteration while the database lock is held — and the accounting must not
    /// over-credit, which would evict too little and breach the quota.
    #[tokio::test]
    async fn quota_eviction_measures_the_storage_tree_once_per_reserve() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("quota-scan-count");
        configure_storage_dir(Some(&base)).unwrap();
        let database = test_database(&base);

        let payload_size = 1_u64 << 20;
        let source_dir = base.join("payload-sources");
        fs::create_dir_all(&source_dir).unwrap();
        for index in 0..4_u8 {
            // Distinct contents, otherwise the payload store deduplicates them.
            let payload = vec![index + 1; usize::try_from(payload_size).unwrap()];
            let source = source_dir.join(format!("payload-{index}.bin"));
            fs::write(&source, &payload).unwrap();
            database
                .lock()
                .await
                .add_file_from_path(
                    &format!("payload-{index}.bin"),
                    &source,
                    blake3::hash(&payload).to_hex().as_ref(),
                    payload_size,
                    "peer",
                )
                .unwrap();
        }

        // Zero the WAL first: the baseline then has no WAL slack to hide an
        // over-credit, so the quota must be met by payload eviction alone.
        let dir = get_storage_dir();
        database
            .lock()
            .await
            .conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let live = bulk_storage_size(&dir).unwrap();
        assert!(
            wal_bytes(&dir) < 4096,
            "the WAL should be near zero before the reserve"
        );
        // 2.5 payloads of shortfall: exactly three evictions are required.
        let quota = live
            .saturating_sub(payload_size.saturating_mul(2))
            .saturating_sub(payload_size / 2);
        database.lock().await.set_storage_quota(quota);
        let before: i64 = database
            .lock()
            .await
            .conn
            .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
            .unwrap();

        reset_bulk_storage_size_scans_for(&dir);
        database
            .lock()
            .await
            .reserve_for_file_batch(1024, 1024)
            .expect("eviction should make room for the batch");
        assert_eq!(
            bulk_storage_size_scans_for(&dir),
            1,
            "the quota loop must measure the baseline once, not rescan the tree per eviction"
        );

        let after: i64 = database
            .lock()
            .await
            .conn
            .query_row("SELECT COUNT(*) FROM history", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            after,
            before - 3,
            "the loop must evict exactly what the quota requires and no more"
        );
        let used = bulk_storage_size(&dir).unwrap();
        assert!(
            used + 1024 <= quota,
            "the quota must hold after eviction: used={used} quota={quota}"
        );

        drop(database);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn storage_migration_times_out_when_transfers_never_become_idle() {
        let base = temp_migration_base("migration-timeout");
        let old_root = base.join("old");
        let database = test_database(&old_root);
        let settings = std::sync::Arc::new(tokio::sync::Mutex::new(Settings::default()));
        let busy = || true;
        let persist = |_settings: &Settings| -> Result<(), String> { Ok(()) };

        let error = migrate_storage_with_rollback(
            &database,
            &settings,
            &base.join("parent"),
            StorageMigrationHooks {
                wait_timeout: std::time::Duration::from_millis(20),
                has_active_transfers: &busy,
                notify: None,
                persist_settings: std::sync::Arc::new(persist),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            StorageMigrationFailure::TimedOutWaitingForTransfers
        ));
        drop(database);
        drop(settings);
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn storage_migration_succeeds_and_persists_the_new_root() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("migration-success");
        let old_root = base.join("old");
        let parent = base.join("parent");
        configure_storage_dir(Some(&old_root)).unwrap();
        let database = test_database(&old_root);
        database
            .lock()
            .await
            .add_text("before migration", "self")
            .unwrap();
        let settings = std::sync::Arc::new(tokio::sync::Mutex::new(Settings::default()));
        let previous_root = settings.lock().await.storage_root.clone();
        let idle = || false;
        let database_for_persist = database.clone();
        let settings_for_persist = settings.clone();
        let old_root_for_persist = old_root.clone();
        let persist = move |settings: &Settings| -> Result<(), String> {
            assert!(database_for_persist.try_lock().is_err());
            assert!(settings_for_persist.try_lock().is_err());
            assert!(STORAGE_MAINTENANCE_LOCK.try_lock().is_err());
            assert_eq!(get_storage_dir(), old_root_for_persist);
            let target = Path::new(settings.storage_root.as_ref().unwrap());
            verify_sqlite(&target.join("history-v2.db")).unwrap();
            Ok(())
        };

        let result = migrate_storage_with_rollback(
            &database,
            &settings,
            &parent,
            StorageMigrationHooks {
                wait_timeout: std::time::Duration::from_secs(60),
                has_active_transfers: &idle,
                notify: None,
                persist_settings: std::sync::Arc::new(persist),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            PathBuf::from(&result.new_root),
            parent.join(STORAGE_DIRECTORY_NAME)
        );
        assert_ne!(
            settings.lock().await.storage_root,
            previous_root,
            "the new root must be persisted into settings"
        );
        assert_eq!(
            settings.lock().await.storage_root.as_deref(),
            Some(result.new_root.as_str())
        );
        database
            .lock()
            .await
            .add_text("after migration", "self")
            .unwrap();

        drop(database);
        drop(settings);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn storage_migration_keeps_the_old_connection_when_persistence_fails() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("migration-rollback");
        let old_root = base.join("old");
        let parent = base.join("parent");
        configure_storage_dir(Some(&old_root)).unwrap();
        let database = test_database(&old_root);
        database
            .lock()
            .await
            .add_text("before migration", "self")
            .unwrap();
        let settings = std::sync::Arc::new(tokio::sync::Mutex::new(Settings::default()));
        let previous_root = settings.lock().await.storage_root.clone();
        let idle = || false;
        let database_for_persist = database.clone();
        let settings_for_persist = settings.clone();
        let old_root_for_persist = old_root.clone();
        let writer = std::sync::Arc::new(std::sync::Mutex::new(None));
        let writer_for_persist = writer.clone();
        let fail_persist = move |_settings: &Settings| -> Result<(), String> {
            assert!(database_for_persist.try_lock().is_err());
            assert!(settings_for_persist.try_lock().is_err());
            assert!(STORAGE_MAINTENANCE_LOCK.try_lock().is_err());
            assert_eq!(get_storage_dir(), old_root_for_persist);
            let database_for_writer = database_for_persist.clone();
            let (started, waiting) = std::sync::mpsc::channel();
            *writer_for_persist.lock().unwrap() = Some(std::thread::spawn(move || {
                started.send(()).unwrap();
                database_for_writer
                    .blocking_lock()
                    .add_text("concurrent write", "self")
                    .unwrap();
            }));
            waiting
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            Err("simulated save failure".to_string())
        };

        let error = migrate_storage_with_rollback(
            &database,
            &settings,
            &parent,
            StorageMigrationHooks {
                wait_timeout: std::time::Duration::from_secs(60),
                has_active_transfers: &idle,
                notify: None,
                persist_settings: std::sync::Arc::new(fail_persist),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            StorageMigrationFailure::SaveFailed { ref save_error }
                if save_error == "simulated save failure"
        ));
        assert_eq!(settings.lock().await.storage_root, previous_root);
        writer.lock().unwrap().take().unwrap().join().unwrap();
        assert_eq!(
            database
                .lock()
                .await
                .count_all_filtered(None, None, None, None)
                .unwrap(),
            2
        );
        assert_eq!(
            get_storage_dir(),
            old_root,
            "storage must stay at the old root"
        );
        assert!(
            !parent.join(STORAGE_DIRECTORY_NAME).exists(),
            "the partially migrated data must be deleted"
        );
        database
            .lock()
            .await
            .add_text("still works after save failure", "self")
            .unwrap();

        drop(database);
        drop(settings);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn storage_migration_rejects_pending_history_before_persisting() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("migration-pending-history");
        let old_root = base.join("old");
        let parent = base.join("parent");
        configure_storage_dir(Some(&old_root)).unwrap();
        let database = test_database(&old_root);
        let pending_id = database
            .lock()
            .await
            .prepare_legacy_text("pending history", "self")
            .unwrap();
        let settings = std::sync::Arc::new(tokio::sync::Mutex::new(Settings::default()));
        let previous_root = settings.lock().await.storage_root.clone();
        let idle = || false;
        let error = migrate_storage_with_rollback(
            &database,
            &settings,
            &parent,
            StorageMigrationHooks {
                wait_timeout: std::time::Duration::from_secs(60),
                has_active_transfers: &idle,
                notify: None,
                persist_settings: std::sync::Arc::new(|_| {
                    panic!("pending history must block migration")
                }),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            StorageMigrationFailure::Migrate(ref error)
                if error.contains("Pending clipboard history")
        ));
        assert_eq!(settings.lock().await.storage_root, previous_root);
        assert_eq!(get_storage_dir(), old_root);
        assert!(!parent.exists());
        assert_eq!(
            database.lock().await.get_data(pending_id).unwrap(),
            b"pending history"
        );
        database.lock().await.release_history(pending_id);

        drop(database);
        drop(settings);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn storage_migration_calls_the_notify_hook_once_transfers_are_idle() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("migration-notify");
        let old_root = base.join("old");
        let parent = base.join("parent");
        configure_storage_dir(Some(&old_root)).unwrap();
        let database = test_database(&old_root);
        database
            .lock()
            .await
            .add_text("before migration", "self")
            .unwrap();
        let settings = std::sync::Arc::new(tokio::sync::Mutex::new(Settings::default()));
        use std::sync::atomic::{AtomicUsize, Ordering};
        let polls = std::sync::Arc::new(AtomicUsize::new(0));
        let polls_hook = polls.clone();
        let busy_once = move || {
            polls_hook.fetch_add(1, Ordering::SeqCst);
            polls_hook.load(Ordering::SeqCst) <= 1
        };
        let notified = std::sync::Arc::new(AtomicUsize::new(0));
        let notify_hook = notified.clone();
        let notify = move || {
            notify_hook.fetch_add(1, Ordering::SeqCst);
        };
        let persist = |_settings: &Settings| -> Result<(), String> { Ok(()) };

        migrate_storage_with_rollback(
            &database,
            &settings,
            &parent,
            StorageMigrationHooks {
                wait_timeout: std::time::Duration::from_secs(60),
                has_active_transfers: &busy_once,
                notify: Some(&notify),
                persist_settings: std::sync::Arc::new(persist),
            },
        )
        .await
        .unwrap();
        assert_eq!(
            notified.load(Ordering::SeqCst),
            1,
            "notify must fire exactly once"
        );

        drop(database);
        drop(settings);
        configure_storage_dir(Some(&original)).unwrap();
        fs::remove_dir_all(base).unwrap();
    }
    #[tokio::test]
    async fn degraded_relocation_rejects_without_losing_favorites_or_disk_history() {
        let _guard = migration_global_lock().lock().await;
        let original = get_storage_dir();
        let base = temp_migration_base("p35-degraded-relocation");
        let old_root = base.join("old");
        configure_storage_dir(Some(&old_root)).unwrap();
        let disk = test_database(&old_root);
        disk.lock()
            .await
            .add_text("persistent old", "self")
            .unwrap();
        drop(disk);
        let mut degraded = HistoryDB::new_unavailable().unwrap();
        degraded.add_text("ACKed unique", "peer").unwrap();
        let id = degraded.get_all(None, None, 10, 0).unwrap()[0].id;
        degraded.set_favorite(id, true).unwrap();
        let image = crate::protocol::pack_rgba_image(1, 1, &[6; 4]).unwrap();
        degraded.add_image(&image, "peer").unwrap();
        degraded
            .add_file("offline.bin", b"file while degraded", "peer")
            .unwrap();
        for entry in degraded.get_all(None, None, 10, 0).unwrap() {
            degraded.set_favorite(entry.id, true).unwrap();
        }
        let database = std::sync::Arc::new(tokio::sync::Mutex::new(degraded));
        let settings = std::sync::Arc::new(tokio::sync::Mutex::new(Settings::default()));
        for _ in 0..3 {
            let result = migrate_storage_with_rollback(
                &database,
                &settings,
                &base.join("parent"),
                StorageMigrationHooks {
                    wait_timeout: std::time::Duration::from_secs(1),
                    has_active_transfers: &|| false,
                    notify: None,
                    persist_settings: std::sync::Arc::new(|_| {
                        panic!("rejected migration must not save settings")
                    }),
                },
            )
            .await;
            assert!(result.is_err(), "degraded relocation must fail safely");
            let db = database.lock().await;
            assert_eq!(db.get_data(id).unwrap(), b"ACKed unique");
            for entry in db.get_all(None, None, 10, 0).unwrap() {
                assert!(entry.pinned);
                let bytes = db.get_data(entry.id).unwrap();
                assert!(!bytes.is_empty());
            }
            assert_eq!(db.count_all_filtered(None, None, None, None).unwrap(), 3);
            assert_eq!(get_storage_dir(), old_root);
            assert!(!base.join("parent").exists());
        }
        database.lock().await.reopen_configured_storage().unwrap();
        database.lock().await.reopen_configured_storage().unwrap();
        assert_eq!(
            database
                .lock()
                .await
                .count_all_filtered(None, None, None, None)
                .unwrap(),
            4
        );
        // Recovery persisted all payload/reference pairs. A failed Settings save
        // now preserves the healthy store without losing the adopted rows.
        let error = migrate_storage_with_rollback(
            &database,
            &settings,
            &base.join("parent"),
            StorageMigrationHooks {
                wait_timeout: std::time::Duration::from_secs(1),
                has_active_transfers: &|| false,
                notify: None,
                persist_settings: std::sync::Arc::new(|_| Err("injected settings failure".into())),
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(error, StorageMigrationFailure::SaveFailed { .. }));
        assert_eq!(get_storage_dir(), old_root);
        let result = migrate_storage_with_rollback(
            &database,
            &settings,
            &base.join("parent"),
            StorageMigrationHooks {
                wait_timeout: std::time::Duration::from_secs(1),
                has_active_transfers: &|| false,
                notify: None,
                persist_settings: std::sync::Arc::new(|_| Ok(())),
            },
        )
        .await
        .unwrap();
        let db = database.lock().await;
        let entries = db.get_all(None, None, 10, 0).unwrap();
        assert_eq!(entries.len(), 4);
        for entry in entries {
            let bytes = db.get_data(entry.id).unwrap();
            match entry.entry_type.as_str() {
                "image" => assert_eq!(bytes, image),
                "file" => assert_eq!(bytes, b"file while degraded"),
                "text" => assert!(bytes == b"persistent old" || bytes == b"ACKed unique"),
                _ => panic!("unexpected history type"),
            }
        }
        assert_eq!(get_storage_dir(), PathBuf::from(result.new_root));
        drop(db);
        configure_storage_dir(Some(&original)).unwrap();
    }
}

#[cfg(test)]
mod composite_quota_tests {
    use super::*;

    #[test]
    fn reused_composite_part_is_reserved_again_after_its_last_reference_is_evicted() {
        use crate::composite::{Completeness, Mime, PortableBundle, Representation};
        use crate::protocol::native_clipboard::*;
        use rand::{RngCore, SeedableRng};
        let image = |seed| {
            let mut pixels = vec![0; 200 * 200 * 4];
            rand::rngs::StdRng::seed_from_u64(seed).fill_bytes(&mut pixels);
            crate::composite::packed_to_png(200, 200, &pixels).unwrap()
        };
        let first = image(401);
        let second = image(402);
        let root = std::env::temp_dir().join(format!(
            "tailsync-shared-part-quota-{:016x}",
            rand::random::<u64>()
        ));
        let mut db = HistoryDB::open_isolated_for_test_composite(&root).unwrap();
        let bundle = PortableBundle {
            representations: vec![Representation {
                mime: Mime::Png,
                bytes: first.clone(),
            }],
            resources: vec![],
            bindings: vec![],
            completeness: Completeness::Complete,
        };
        db.add_composite(&bundle, None, "fixture").unwrap();
        db.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        let quota = bulk_storage_size(&root).unwrap() + 80 * 1024;
        db.set_storage_quota(quota);
        let native = NativeSnapshot {
            before: 0,
            after: 0,
            items: 1,
            state: SnapshotState::Stable,
            formats: vec![NativeFormat {
                item: 0,
                name: "public.png".into(),
                state: FormatState::Captured,
                bytes: second,
            }],
        };
        assert!(db.add_composite(&bundle, Some(&native), "fixture").is_err());
        assert!(bulk_storage_size(&root).unwrap() <= quota);
        assert_eq!(
            std::fs::read_dir(root.join("image-history"))
                .unwrap()
                .count(),
            0
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn physical_quota_uses_the_open_database_storage_tree() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-owned-quota-{:016x}",
            rand::random::<u64>()
        ));
        let mut db = HistoryDB::open_isolated_for_test_composite(&root).unwrap();
        crate::private_fs::write_private_file(
            &root.join("image-history/quota-fixture.bin"),
            &vec![0; 192 * 1024],
        )
        .unwrap();
        let own_usage = bulk_storage_size(&root).unwrap();
        db.set_storage_quota(1);
        let error = db.reserve_for_file_batch(1, 0).unwrap_err().to_string();
        assert!(
            error.contains(&format!("{own_usage} bytes are used")),
            "{error}"
        );
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
