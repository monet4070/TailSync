use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use crate::db::HistoryDB;
use crate::protocol::{
    lazy::{ClipboardOffer, LazyOfferKind},
    MessageId,
};

const STORE_NAME: &str = "lazy-history-v1.db";
const MAX_PENDING_BYTES: i64 = 128 * 1024 * 1024;
const MAX_PENDING_ITEMS: i64 = 64;
const UNCONFIRMED_RETENTION_MS: i64 = 24 * 60 * 60 * 1000;
static STORE_WRITER: Mutex<()> = Mutex::new(());

fn open(root: &Path) -> Result<Connection, String> {
    crate::private_fs::create_private_dir_all(root).map_err(|error| error.to_string())?;
    let path = root.join(STORE_NAME);
    let conn = Connection::open(&path).map_err(|error| error.to_string())?;
    crate::private_fs::enforce_private_database(&path).map_err(|error| error.to_string())?;
    conn.busy_timeout(std::time::Duration::from_secs(2))
        .map_err(|error| error.to_string())?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = FULL;
         PRAGMA secure_delete = ON;
         CREATE TABLE IF NOT EXISTS pending (
            source TEXT NOT NULL,
            event_id TEXT NOT NULL,
            source_peer TEXT NOT NULL,
            offer BLOB NOT NULL,
            body BLOB NOT NULL,
            staged_at_ms INTEGER NOT NULL,
            confirmed INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (source, event_id)
         );",
    )
    .map_err(|error| error.to_string())?;
    crate::private_fs::enforce_private_database(&path).map_err(|error| error.to_string())?;
    Ok(conn)
}

fn history_key(source: &str, offer: &ClipboardOffer) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(source.as_bytes());
    hasher.update(&offer.offer_id.0);
    hasher.finalize().to_hex().to_string()
}

pub fn stage(
    root: &Path,
    source: &str,
    source_peer: &str,
    offer: &ClipboardOffer,
    body: &[u8],
) -> Result<(), String> {
    if body.len() as u64 != offer.total_bytes
        || *blake3::hash(body).as_bytes() != offer.content_digest
    {
        return Err("Lazy history payload does not match its offer".into());
    }
    let event_id = offer.offer_id.as_hex();
    let _writer = STORE_WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut conn = open(root)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| error.to_string())?;
    let now = crate::protocol::unix_timestamp_ms();
    tx.execute(
        "DELETE FROM pending WHERE confirmed = 0 AND staged_at_ms < ?1",
        [now.saturating_sub(UNCONFIRMED_RETENTION_MS)],
    )
    .map_err(|error| error.to_string())?;
    let existing: Option<Vec<u8>> = tx
        .query_row(
            "SELECT offer FROM pending WHERE source = ?1 AND event_id = ?2",
            params![source, event_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    if let Some(existing) = existing {
        let staged = ClipboardOffer::decode(&existing).map_err(|error| error.to_string())?;
        if staged.content_digest != offer.content_digest
            || staged.kind != offer.kind
            || staged.timestamp_ms != offer.timestamp_ms
        {
            return Err("Lazy history identity collision".into());
        }
        return Ok(());
    }
    let (items, occupied): (i64, i64) = tx
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(body)), 0) FROM pending",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|error| error.to_string())?;
    if items >= MAX_PENDING_ITEMS
        || occupied.saturating_add(body.len() as i64 + 28) > MAX_PENDING_BYTES
    {
        return Err(
            "Lazy history staging is full; previously pasted items remain recoverable".into(),
        );
    }
    let _work = crate::composite::budgets::lazy_paste()
        .reserve_pipeline((body.len() as u64).saturating_mul(2) + 28)
        .map_err(|error| error.to_string())?;
    let encrypted = crate::crypto::encrypt(body).map_err(|error| error.to_string())?;
    let encoded_offer = offer.encode().map_err(|error| error.to_string())?;
    tx.execute(
        "INSERT INTO pending (source, event_id, source_peer, offer, body, staged_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![source, event_id, source_peer, encoded_offer, encrypted, now],
    )
    .map_err(|error| error.to_string())?;
    tx.commit().map_err(|error| error.to_string())
}

pub fn confirm(root: &Path, source: &str, id: MessageId) -> Result<(), String> {
    let _writer = STORE_WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    open(root)?
        .execute(
            "UPDATE pending SET confirmed = 1 WHERE source = ?1 AND event_id = ?2",
            params![source, id.as_hex()],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub(super) fn awaits_confirmation_or_history(
    root: &Path,
    source: &str,
    event_id: &str,
) -> Result<bool, String> {
    if !root
        .join(STORE_NAME)
        .try_exists()
        .map_err(|error| error.to_string())?
    {
        return Ok(false);
    }
    open(root)?
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pending WHERE source = ?1 AND event_id = ?2
          AND (confirmed = 1 OR staged_at_ms >= ?3))",
            params![
                source,
                event_id,
                crate::protocol::unix_timestamp_ms().saturating_sub(UNCONFIRMED_RETENTION_MS)
            ],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())
}

pub fn has_confirmed(root: &Path) -> Result<bool, String> {
    if !root
        .join(STORE_NAME)
        .try_exists()
        .map_err(|error| error.to_string())?
    {
        return Ok(false);
    }
    open(root)?
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pending WHERE confirmed = 1)",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())
}

pub fn recover(root: &Path, db: &mut HistoryDB) -> Result<usize, String> {
    if !db.is_storage_available() || !has_confirmed(root)? {
        return Ok(0);
    }
    let conn = open(root)?;
    let mut selection = conn
        .prepare(
            "SELECT source, event_id FROM pending WHERE confirmed = 1 ORDER BY staged_at_ms, rowid",
        )
        .map_err(|error| error.to_string())?;
    let keys: Vec<(String, String)> = selection
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(|error| error.to_string())?
        .collect::<Result<_, _>>()
        .map_err(|error| error.to_string())?;
    let mut recovered = 0;
    for (source, event_id) in keys {
        let record: Option<(String, Vec<u8>, Vec<u8>)> = conn.query_row(
            "SELECT source_peer, offer, body FROM pending WHERE source = ?1 AND event_id = ?2 AND confirmed = 1",
            params![source, event_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(|error| error.to_string())?;
        let Some((source_peer, encoded, encrypted)) = record else {
            continue;
        };
        let result = (|| {
            let offer = ClipboardOffer::decode(&encoded).map_err(|error| error.to_string())?;
            let _work = crate::composite::budgets::lazy_paste()
                .reserve_pipeline((encrypted.len() as u64).saturating_mul(2))
                .map_err(|error| error.to_string())?;
            let body = crate::crypto::decrypt(&encrypted).map_err(|error| error.to_string())?;
            if offer.offer_id.as_hex() != event_id
                || body.len() as u64 != offer.total_bytes
                || *blake3::hash(&body).as_bytes() != offer.content_digest
            {
                return Err("Staged lazy history body does not match its offer".to_string());
            }
            let key = history_key(&source, &offer);
            super::effect_journal::persist_confirmed_lazy_paste(
                root,
                &source,
                &offer,
                &body,
                || {
                    match offer.kind {
                        LazyOfferKind::Text => db.save_lazy_text(
                            &key,
                            std::str::from_utf8(&body).map_err(|error| error.to_string())?,
                            &source_peer,
                        ),
                        LazyOfferKind::Image => db.save_lazy_image(&key, &body, &source_peer),
                        LazyOfferKind::Composite => db
                            .add_composite_event(
                                &crate::composite::PortableBundle::decode(&body)
                                    .map_err(|error| error.to_string())?,
                                None,
                                &source_peer,
                                Some((&source, offer.offer_id, offer.timestamp_ms)),
                            )
                            .map(|_| ()),
                        LazyOfferKind::FileBatch => {
                            return Err("File batches cannot be staged as lazy history".into())
                        }
                    }
                    .map_err(|error| error.to_string())
                },
            )?;
            conn.execute(
                "DELETE FROM pending WHERE source = ?1 AND event_id = ?2",
                params![source, event_id],
            )
            .map_err(|error| error.to_string())?;
            if let Err(error) = db.forget_lazy_history_write(&key) {
                tracing::warn!("Could not clear committed lazy history write marker: {error}");
            }
            Ok(())
        })();
        match result {
            Ok(()) => recovered += 1,
            Err(error) => tracing::warn!("Could not recover confirmed lazy history: {error}"),
        }
    }
    Ok(recovered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::effect_journal::claim_lazy_paste;
    use crate::protocol::lazy::{LazyFormatMask, LAZY_OFFER_TTL_MS};

    struct TestRoot(std::path::PathBuf);

    impl TestRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "tailsync-lazy-history-{:032x}",
                rand::random::<u128>()
            ));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn text_offer(id: u8, body: &[u8]) -> ClipboardOffer {
        ClipboardOffer {
            offer_id: MessageId([id; 16]),
            timestamp_ms: crate::protocol::unix_timestamp_ms(),
            ttl_ms: LAZY_OFFER_TTL_MS,
            kind: LazyOfferKind::Text,
            formats: LazyFormatMask::from_bits(LazyFormatMask::PLAIN_TEXT).unwrap(),
            total_bytes: body.len() as u64,
            content_digest: *blake3::hash(body).as_bytes(),
            image_dimensions: None,
            files: Vec::new(),
        }
    }

    #[test]
    fn confirmed_history_survives_reopen_and_unconfirmed_does_not_enter_history() {
        let root = TestRoot::new();
        let receipts = root.path().join("receipts");
        let storage = root.path().join("history");
        let copied = b"confirmed remote paste body";
        let unknown = b"this paste has no OS confirmation";
        for (offer, body) in [
            (text_offer(1, copied), copied.as_slice()),
            (text_offer(2, unknown), unknown.as_slice()),
        ] {
            claim_lazy_paste(&receipts, "device", &offer, body).unwrap();
            stage(&receipts, "device", "peer", &offer, body).unwrap();
        }
        confirm(&receipts, "device", MessageId([1; 16])).unwrap();
        assert!(!std::fs::read(receipts.join(STORE_NAME))
            .unwrap()
            .windows(copied.len())
            .any(|window| window == copied));
        let mut unavailable = HistoryDB::open_at(&storage).unwrap();
        unavailable.mark_storage_unavailable();
        assert_eq!(recover(&receipts, &mut unavailable).unwrap(), 0);
        assert!(has_confirmed(&receipts).unwrap());
        drop(unavailable);

        let mut db = HistoryDB::open_at(&storage).unwrap();
        assert_eq!(recover(&receipts, &mut db).unwrap(), 1);
        let rows = db.get_all(None, None, 10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(db.get_data(rows[0].id).unwrap(), copied);
        assert_eq!(recover(&receipts, &mut db).unwrap(), 0);
    }

    #[test]
    fn recovery_after_history_commit_does_not_recreate_a_deleted_row() {
        let root = TestRoot::new();
        let receipts = root.path().join("receipts");
        let storage = root.path().join("history");
        let body = b"already written history";
        let offer = text_offer(1, body);
        claim_lazy_paste(&receipts, "device", &offer, body).unwrap();
        stage(&receipts, "device", "peer", &offer, body).unwrap();
        confirm(&receipts, "device", offer.offer_id).unwrap();
        let mut db = HistoryDB::open_at(&storage).unwrap();
        db.save_lazy_text(
            &history_key("device", &offer),
            std::str::from_utf8(body).unwrap(),
            "peer",
        )
        .unwrap();
        let rows = db.get_all(None, None, 10, 0).unwrap();
        db.delete(rows[0].id).unwrap();
        drop(db);

        let mut db = HistoryDB::open_at(&storage).unwrap();
        assert_eq!(recover(&receipts, &mut db).unwrap(), 1);
        assert!(db.get_all(None, None, 10, 0).unwrap().is_empty());
        assert!(!has_confirmed(&receipts).unwrap());
    }

    #[test]
    fn lazy_recovery_does_not_discard_confirmed_body_after_older_eager_settlement() {
        use crate::peer::effect_journal::EffectJournal;
        use crate::protocol::composite::AckResult;

        let root = TestRoot::new();
        let receipts = root.path().join("receipts");
        let body = b"native paste confirmed before an eager retry settled";
        let offer = text_offer(1, body);
        let event_id = offer.offer_id.as_hex();
        claim_lazy_paste(&receipts, "device", &offer, body).unwrap();
        stage(&receipts, "device", "peer", &offer, body).unwrap();
        confirm(&receipts, "device", offer.offer_id).unwrap();
        let journal = EffectJournal::open(&receipts).unwrap();
        journal
            .report("device", &event_id, AckResult::ApplyUnknown as u8)
            .unwrap();
        journal.complete("device", &event_id).unwrap();
        journal.mark_legacy("device", &event_id, true).unwrap();
        let mut db = HistoryDB::open_at(&root.path().join("history")).unwrap();
        assert_eq!(recover(&receipts, &mut db).unwrap(), 1);
        let rows = db.get_all(None, None, 10, 0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(db.get_data(rows[0].id).unwrap(), body);
        assert_eq!(recover(&receipts, &mut db).unwrap(), 0);
    }

    #[test]
    fn full_pending_store_rejects_new_body_without_evicting_confirmed_history() {
        let root = TestRoot::new();
        let body = b"bounded staging fixture";
        for id in 0..MAX_PENDING_ITEMS as u8 {
            let offer = text_offer(id, body);
            stage(root.path(), "device", "peer", &offer, body).unwrap();
            confirm(root.path(), "device", offer.offer_id).unwrap();
        }
        let offer = text_offer(MAX_PENDING_ITEMS as u8, body);
        let error = stage(root.path(), "device", "peer", &offer, body).unwrap_err();
        assert!(error.contains("staging is full"));
        let count: i64 = open(root.path())
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM pending WHERE confirmed = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, MAX_PENDING_ITEMS);
    }
}
