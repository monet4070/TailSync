//! Encrypted, immutable retry bodies. Queue owners retain small file references;
//! plaintext and compression workspaces exist only during an active attempt.
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fs2::FileExt;

use crate::composite::budgets::{self, PipelineLease};

const DISK_LIMIT: u64 = 512 * 1024 * 1024;
const LAZY_IMAGE_DISK_LIMIT: u64 = 128 * 1024 * 1024;
const FILE_LIMIT: usize = 4096;
const ITEM_LIMIT: usize = 64 * 1024 * 1024;
const CRYPTO_WORKSPACE: u64 = 2 * 1024 * 1024;
const PRIVATE_PREFIX: usize = 16;

static STORE: Mutex<Option<Arc<Store>>> = Mutex::new(None);
static LAZY_IMAGE_STORE: Mutex<Option<Arc<Store>>> = Mutex::new(None);

fn store_at(
    root: &Path,
    limit: u64,
    slot: &Mutex<Option<Arc<Store>>>,
) -> Result<Arc<Store>, String> {
    let mut current = slot.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(store) = current.as_ref() {
        return Ok(store.clone());
    }
    // Cache successful initialization only. A full/unavailable filesystem can
    // recover without leaving sending permanently disabled until app restart.
    let store = Store::open(root, limit)?;
    *current = Some(store.clone());
    Ok(store)
}

#[derive(Default)]
struct Usage {
    bytes: u64,
    files: usize,
}

struct Store {
    directory: PathBuf,
    limit: u64,
    usage: Mutex<Usage>,
    // One streaming writer uses at most two 1 MiB crypto buffers. Keeping this
    // independent of active network admission lets new local events enqueue
    // while every outgoing decode slot is occupied.
    writer: Mutex<()>,
    // Held until process exit. Another process only collects unlocked sessions.
    _owner: File,
}

impl Store {
    fn open(root: &Path, limit: u64) -> Result<Arc<Self>, String> {
        crate::private_fs::create_private_dir_all(root)
            .map_err(|_| "Outbox directory unavailable")?;
        // Serialize startup collection and owner-lock creation across processes.
        // A collector must never mistake a not-yet-locked new session for garbage.
        let coordinator = crate::private_fs::open_private_file(&root.join("sessions.lock"), false)
            .map_err(|_| "Outbox coordinator unavailable")?;
        coordinator
            .lock_exclusive()
            .map_err(|_| "Outbox coordinator is busy")?;
        collect_abandoned(root);
        let directory = root.join(format!(
            "{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        crate::private_fs::create_private_dir_all(&directory)
            .map_err(|_| "Outbox session unavailable")?;
        let owner = crate::private_fs::create_private_file(&directory.join("owner.lock"))
            .map_err(|_| "Outbox session lock unavailable")?;
        owner
            .try_lock_exclusive()
            .map_err(|_| "Outbox session is busy")?;
        Ok(Arc::new(Self {
            directory,
            limit,
            usage: Mutex::new(Usage::default()),
            writer: Mutex::new(()),
            _owner: owner,
        }))
    }

    fn write(self: &Arc<Self>, parts: &[&[u8]]) -> Result<DiskPayload, String> {
        let length = parts
            .iter()
            .try_fold(0usize, |n, p| n.checked_add(p.len()))
            .filter(|n| *n <= ITEM_LIMIT)
            .ok_or("Outbox payload exceeds limit")?;
        let stored_length = length + PRIVATE_PREFIX;
        let disk_bytes =
            stored_length as u64 + 128 + (stored_length as u64).div_ceil(1024 * 1024) * 16;
        {
            let mut usage = self.usage.lock().unwrap_or_else(|p| p.into_inner());
            if usage.bytes.saturating_add(disk_bytes) > self.limit || usage.files >= FILE_LIMIT {
                return Err(format!(
                    "{}Outbox disk budget exhausted",
                    crate::protocol::TEMPORARY_PRESSURE_MARKER
                ));
            }
            usage.bytes += disk_bytes;
            usage.files += 1;
        }
        let path = self
            .directory
            .join(format!("{:032x}.payload", rand::random::<u128>()));
        let charge = DiskPayload(Arc::new(Stored {
            store: self.clone(),
            path,
            length,
            disk_bytes,
        }));
        let _writer = self.writer.lock().unwrap_or_else(|p| p.into_inner());
        // The shared file container authenticates a public plaintext digest.
        // Hide deterministic fingerprints of short legacy text by including an
        // unpredictable prefix inside the encrypted plaintext itself.
        let prefix: [u8; PRIVATE_PREFIX] = rand::random();
        let mut private_parts = Vec::with_capacity(parts.len() + 1);
        private_parts.push(prefix.as_slice());
        private_parts.extend_from_slice(parts);
        let mut hasher = blake3::Hasher::new();
        for part in &private_parts {
            hasher.update(part);
        }
        let digest = hasher.finalize().to_hex().to_string();
        let mut reader = PartsReader {
            parts: &private_parts,
            index: 0,
            offset: 0,
        };
        crate::db::file_encryption::encrypt_reader_atomic(
            &mut reader,
            stored_length as u64,
            &digest,
            &charge.0.path,
        )
        .map_err(|_| "Outbox encrypted write failed")?;
        Ok(charge)
    }
}

struct PartsReader<'a> {
    parts: &'a [&'a [u8]],
    index: usize,
    offset: usize,
}
impl Read for PartsReader<'_> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while let Some(part) = self.parts.get(self.index) {
            let n = Cursor::new(&part[self.offset..]).read(output)?;
            if n > 0 {
                self.offset += n;
                return Ok(n);
            }
            self.index += 1;
            self.offset = 0;
        }
        Ok(0)
    }
}

struct Stored {
    store: Arc<Store>,
    path: PathBuf,
    length: usize,
    disk_bytes: u64,
}
impl Drop for Stored {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                // Keep failed deletions charged rather than growing disk usage
                // without a bound. Next process startup collects the session.
                log::warn!("Outbox payload cleanup failed: {}", error.kind());
                return;
            }
        }
        let mut usage = self.store.usage.lock().unwrap_or_else(|p| p.into_inner());
        usage.bytes = usage.bytes.saturating_sub(self.disk_bytes);
        usage.files = usage.files.saturating_sub(1);
    }
}

#[derive(Clone)]
pub(crate) struct DiskPayload(Arc<Stored>);

pub(crate) struct Loaded {
    pub bytes: Vec<u8>,
    pub memory: PipelineLease,
}

impl DiskPayload {
    pub fn store(parts: &[&[u8]]) -> Result<Self, String> {
        store_at(
            &crate::db::get_data_dir().join("clipboard-outbox-v1"),
            DISK_LIMIT,
            &STORE,
        )?
        .write(parts)
    }

    pub fn store_lazy_image(bytes: &[u8]) -> Result<Self, String> {
        store_at(
            &crate::db::get_data_dir().join("clipboard-lazy-image-cache-v1"),
            LAZY_IMAGE_DISK_LIMIT,
            &LAZY_IMAGE_STORE,
        )?
        .write(&[bytes])
    }

    pub fn len(&self) -> usize {
        self.0.length
    }
    pub fn read(&self) -> Result<Loaded, String> {
        self.read_in(&budgets::outbound())
    }

    pub fn read_in(&self, ledger: &Arc<budgets::BudgetLedger>) -> Result<Loaded, String> {
        let mut memory = ledger
            .reserve_pipeline((self.len() + PRIVATE_PREFIX) as u64 + CRYPTO_WORKSPACE)
            .map_err(|e| e.to_string())?;
        let metadata =
            std::fs::symlink_metadata(&self.0.path).map_err(|_| "Outbox payload unavailable")?;
        if !metadata.is_file() {
            return Err("Outbox payload is not a regular file".into());
        }
        let mut file = File::open(&self.0.path).map_err(|_| "Outbox payload unavailable")?;
        let mut bytes = Vec::with_capacity(self.len() + PRIVATE_PREFIX);
        crate::db::file_encryption::decrypt_open_file(
            &mut file,
            &mut bytes,
            (self.len() + PRIVATE_PREFIX) as u64,
            &crate::cancellation::Cancellation::default(),
        )
        .map_err(|_| "Outbox payload authentication failed")?;
        if bytes.len() != self.len() + PRIVATE_PREFIX {
            return Err("Outbox payload length changed".into());
        }
        bytes.drain(..PRIVATE_PREFIX);
        memory.shrink_to(bytes.capacity() as u64);
        Ok(Loaded { bytes, memory })
    }
    pub async fn read_async(&self) -> Result<Loaded, String> {
        let payload = self.clone();
        tokio::task::spawn_blocking(move || payload.read())
            .await
            .map_err(|_| "Outbox read worker failed")?
    }
    #[cfg(test)]
    pub fn same_file(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.0.path
    }
}

fn collect_abandoned(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some((pid, nonce)) = name.to_str().and_then(|s| s.split_once('-')) else {
            continue;
        };
        if pid.parse::<u32>().is_err()
            || nonce.len() != 16
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
        {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() || kind.is_symlink() {
            continue;
        }
        let lock = entry.path().join("owner.lock");
        let Ok(kind) = std::fs::symlink_metadata(&lock) else {
            continue;
        };
        if !kind.is_file() {
            continue;
        }
        let Ok(owner) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
        else {
            continue;
        };
        if owner.try_lock_exclusive().is_err() {
            continue;
        }
        // Sessions are never reopened for delivery. Close the lock handle before
        // deletion so Windows can remove its directory as well.
        drop(owner);
        // All files in this private, recognizably named abandoned session are
        // disposable encrypted caches. No history or file-resume journals live here.
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            log::warn!("Abandoned outbox cleanup failed: {}", error.kind());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(limit: u64) -> (PathBuf, Arc<Store>) {
        let root = std::env::temp_dir().join(format!(
            "tailsync-outbox-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let store = Store::open(&root, limit).unwrap();
        (root, store)
    }

    #[test]
    fn encrypted_body_round_trips_parts_and_last_owner_reclaims_disk() {
        let _pipeline = budgets::pipeline_budget_test_lock();
        let (root, store) = fixture(1024);
        let data = b"private clipboard fixture";
        let first = store.write(&[&data[..8], &[], &data[8..]]).unwrap();
        let path = first.path().to_owned();
        let second = first.clone();
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.windows(data.len()).any(|bytes| bytes == data));
        assert_eq!(first.read().unwrap().bytes, data);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(first);
        assert!(path.is_file());
        drop(second);
        assert!(!path.exists());
        assert_eq!(store.usage.lock().unwrap().bytes, 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn encrypted_headers_do_not_expose_deterministic_short_text_fingerprints() {
        let (root, store) = fixture(4096);
        let text = b"123456";
        let a = store.write(&[text]).unwrap();
        let b = store.write(&[text]).unwrap();
        let a_header = std::fs::read(a.path()).unwrap();
        let b_header = std::fs::read(b.path()).unwrap();
        // TSFENC1: magic, chunk size, length and salt precede the 32-byte digest.
        let digest = 8 + 4 + 8 + 16;
        assert_ne!(
            &a_header[digest..digest + 32],
            blake3::hash(text).as_bytes()
        );
        assert_ne!(
            &a_header[digest..digest + 32],
            &b_header[digest..digest + 32]
        );
        drop(a);
        drop(b);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disk_quota_rejects_without_leaking_and_recovers_after_release() {
        let (root, store) = fixture(200);
        let first = store.write(&[b"one"]).unwrap();
        let Err(error) = store.write(&[b"two"]) else {
            panic!("a second payload must exceed the disk quota");
        };
        assert!(super::super::peer_error_is_temporary(&error));
        assert_eq!(store.usage.lock().unwrap().files, 1);
        drop(first);
        let second = store.write(&[b"two"]).unwrap();
        drop(second);
        assert_eq!(store.usage.lock().unwrap().files, 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn corrupt_or_truncated_cache_is_never_returned_as_plaintext() {
        let _pipeline = budgets::pipeline_budget_test_lock();
        let (root, store) = fixture(4096);
        for truncate in [false, true] {
            let body = store.write(&[b"authenticated fixture"]).unwrap();
            let mut raw = std::fs::read(body.path()).unwrap();
            if truncate {
                raw.pop();
            } else {
                *raw.last_mut().unwrap() ^= 1;
            }
            std::fs::write(body.path(), raw).unwrap();
            assert!(body.read().is_err());
            drop(body);
        }
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn abandoned_sessions_are_collected_while_active_sessions_and_unrelated_files_survive() {
        let (root, first) = fixture(4096);
        let first_directory = first.directory.clone();
        let body = first.write(&[b"active"]).unwrap();
        let second = Store::open(&root, 4096).unwrap();
        assert!(body.path().exists());
        assert!(first_directory.exists());
        let unrelated = root.join("unrelated");
        std::fs::create_dir(&unrelated).unwrap();
        drop(body);
        drop(first);
        let third = Store::open(&root, 4096).unwrap();
        assert!(!first_directory.exists());
        assert!(second.directory.exists());
        assert!(unrelated.exists());
        drop(second);
        drop(third);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initialization_can_recover_after_the_directory_becomes_available() {
        let root = std::env::temp_dir().join(format!(
            "tailsync-outbox-init-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::write(&root, b"blocked directory").unwrap();
        let cache = Mutex::new(None);
        assert!(store_at(&root, DISK_LIMIT, &cache).is_err());
        assert!(cache.lock().unwrap().is_none());
        std::fs::remove_file(&root).unwrap();
        let store = store_at(&root, DISK_LIMIT, &cache).unwrap();
        let body = store.write(&[b"recovered"]).unwrap();
        assert!(body.path().exists());
        drop(body);
        drop(store);
        drop(cache);
        std::fs::remove_dir_all(root).unwrap();
    }
}
