use super::*;
use rusqlite::Transaction;

pub(super) struct ExternalHistoryPayload {
    pub(super) path: PathBuf,
}

impl HistoryDB {
    /// Add a text entry to history. Duplicate: delete old, insert new at top.
    pub fn add_text(
        &mut self,
        text: &str,
        source_peer: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.add_text_inner(text, source_peer, false, None)
            .map(|_| ())
    }

    pub fn prepare_legacy_text(
        &mut self,
        text: &str,
        source_peer: &str,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        self.add_text_inner(text, source_peer, true, None)
    }

    fn add_text_inner(
        &mut self,
        text: &str,
        source_peer: &str,
        protected: bool,
        lazy_key: Option<&str>,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        let data_hash = blake3::hash(text.as_bytes()).to_hex().to_string();
        // Replace the duplicate and insert the new row in one SQLite
        // transaction so a process exit cannot leave the history gap between
        // those two operations.
        let duplicate_ids = self.unfavorited_duplicate_ids(&self.entry_ids_by_hash(&data_hash)?)?;

        let encrypted = crypto::encrypt(text.as_bytes())?;
        let timestamp = crate::timestamp::now_rfc3339();
        let classification = history_classifier::classify_text(text);
        let categories = serde_json::to_string(&classification.categories())?;

        // Read the capability before the transaction borrows `self.conn`.
        let has_composite_schema = self.has_composite_schema();
        let tx = self.conn.transaction()?;
        Self::delete_rows_in_transaction(&tx, &duplicate_ids, has_composite_schema)?;
        tx.execute(
            "INSERT INTO history
                (timestamp, type, description, data, size_bytes, source_peer, data_hash,
                 category, categories, category_confidence, classifier_version)
             VALUES (?1, 'text', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                timestamp,
                TEXT_DESCRIPTION_PLACEHOLDER,
                encrypted,
                text.len() as i64,
                source_peer,
                data_hash,
                classification.category,
                categories,
                classification.confidence as i64,
                history_classifier::CLASSIFIER_VERSION,
            ],
        )?;
        Self::remember_lazy_history_write(&tx, lazy_key)?;
        tx.commit()?;

        let id = self.conn.last_insert_rowid();
        if protected {
            self.protect_history(id);
        }
        self.trim("text")?;
        Ok(id)
    }

    /// Add an image entry to history. Duplicate: delete old, insert new.
    pub fn add_image(
        &mut self,
        image_data: &[u8],
        source_peer: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.add_image_inner(image_data, source_peer, false, None)
            .map(|_| ())
    }

    pub fn prepare_legacy_image(
        &mut self,
        image_data: &[u8],
        source_peer: &str,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        self.add_image_inner(image_data, source_peer, true, None)
    }

    fn add_image_inner(
        &mut self,
        image_data: &[u8],
        source_peer: &str,
        protected: bool,
        lazy_key: Option<&str>,
    ) -> Result<i64, Box<dyn std::error::Error>> {
        crate::protocol::PackedImage::try_from(image_data)?;
        let data_hash = blake3::hash(image_data).to_hex().to_string();
        // Keep the payload outside SQLite, but make row replacement and row
        // insertion atomic. Old payloads are removed only after commit.
        let duplicate_ids = self.unfavorited_duplicate_ids(&self.entry_ids_by_hash(&data_hash)?)?;
        let reference = persist_image_at(&self.image_history_dir, &data_hash, image_data)?;
        let new_path = decode_image_reference(&reference)
            .map(|reference| resolve_file_reference_at(&self.image_history_dir, &reference))
            .transpose()?
            .ok_or("Could not resolve persisted image reference")?;
        let old_payloads = self.external_payloads_for_ids(&duplicate_ids)?;
        let timestamp = crate::timestamp::now_rfc3339();
        let description = format!("Image {} bytes", image_data.len());

        // Read the capability before the transaction borrows `self.conn`.
        let has_composite_schema = self.has_composite_schema();
        let tx = self.conn.transaction()?;
        Self::delete_rows_in_transaction(&tx, &duplicate_ids, has_composite_schema)?;
        let write_result = tx
            .execute(
                "INSERT INTO history
                (timestamp, type, description, data, size_bytes, source_peer, data_hash,
                 category, categories, category_confidence, classifier_version)
             VALUES (?1, 'image', ?2, ?3, ?4, ?5, ?6, 'image', '[\"image\"]', 100, ?7)",
                params![
                    timestamp,
                    description,
                    reference,
                    image_data.len() as i64,
                    source_peer,
                    data_hash,
                    history_classifier::CLASSIFIER_VERSION,
                ],
            )
            .and_then(|_| Self::remember_lazy_history_write(&tx, lazy_key));
        if let Err(error) = write_result {
            drop(tx);
            let mut payloads = old_payloads;
            payloads.push(ExternalHistoryPayload { path: new_path });
            self.cleanup_external_payloads(&payloads, None);
            return Err(error.into());
        }
        if let Err(error) = tx.commit() {
            let mut payloads = old_payloads;
            payloads.push(ExternalHistoryPayload {
                path: new_path.clone(),
            });
            self.cleanup_external_payloads(&payloads, None);
            return Err(error.into());
        }
        self.cleanup_external_payloads(&old_payloads, Some(&new_path));

        let id = self.conn.last_insert_rowid();
        if protected {
            self.protect_history(id);
        }
        self.trim("image")?;
        Ok(id)
    }

    pub(crate) fn save_lazy_text(
        &mut self,
        key: &str,
        text: &str,
        source_peer: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.has_lazy_history_write(key)? {
            self.add_text_inner(text, source_peer, false, Some(key))?;
        }
        Ok(())
    }

    pub(crate) fn save_lazy_image(
        &mut self,
        key: &str,
        bytes: &[u8],
        source_peer: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if !self.has_lazy_history_write(key)? {
            self.add_image_inner(bytes, source_peer, false, Some(key))?;
        }
        Ok(())
    }

    fn has_lazy_history_write(&self, key: &str) -> rusqlite::Result<bool> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS lazy_history_writes (key TEXT PRIMARY KEY)",
        )?;
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM lazy_history_writes WHERE key = ?1)",
            [key],
            |row| row.get(0),
        )
    }

    fn remember_lazy_history_write(
        tx: &Transaction<'_>,
        key: Option<&str>,
    ) -> rusqlite::Result<()> {
        if let Some(key) = key {
            tx.execute("INSERT INTO lazy_history_writes (key) VALUES (?1)", [key])?;
        }
        Ok(())
    }

    pub(crate) fn forget_lazy_history_write(&self, key: &str) -> rusqlite::Result<()> {
        if self.has_lazy_history_write(key)? {
            self.conn
                .execute("DELETE FROM lazy_history_writes WHERE key = ?1", [key])?;
        }
        Ok(())
    }

    /// Check if an entry with the given hash already exists
    pub(super) fn exists_by_hash(&self, hash: &str) -> Result<bool, Box<dyn std::error::Error>> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM history WHERE data_hash = ?1",
            params![hash],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Get history entries with optional keyword search
    /// Get entry bytes. File entries backed by the history folder are read
    /// from disk; legacy file blobs remain readable through decryption.
    pub fn get_data(&self, id: i64) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let (entry_type, stored): (String, Vec<u8>) = self.conn.query_row(
            "SELECT type, data FROM history WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if entry_type == "composite" {
            if let Some(archived) = self.get_composite_archived(id)? {
                return Ok(archived.encode()?);
            }
            return Ok(self.get_composite(id)?.encode()?);
        }
        if entry_type == "text" {
            return self.read_text_payload_compat(&stored);
        }
        if entry_type == "file" {
            if let Some(reference) = decode_file_reference(&stored) {
                let path = resolve_file_reference_at(&self.file_history_dir, &reference)?;
                if reference.version == 2 || file_encryption::is_encrypted_file(&path)? {
                    return file_encryption::decrypt_file_to_vec(&path);
                }
                return Ok(std::fs::read(path)?);
            }
        }
        if entry_type == "image" {
            if let Some(reference) = decode_image_reference(&stored) {
                let encrypted = std::fs::read(resolve_file_reference_at(
                    &self.image_history_dir,
                    &reference,
                )?)?;
                return crypto::decrypt(&encrypted);
            }
        }
        crypto::decrypt(&stored)
    }

    pub(super) fn external_payloads_for_ids(
        &self,
        ids: &[i64],
    ) -> Result<Vec<ExternalHistoryPayload>, Box<dyn std::error::Error>> {
        let mut payloads = self.composite_part_payloads(ids)?;
        for id in ids {
            let stored = self.conn.query_row(
                "SELECT type, data FROM history WHERE id = ?1",
                params![id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)),
            );
            let Ok((entry_type, stored)) = stored else {
                continue;
            };
            let reference = match entry_type.as_str() {
                "file" => decode_file_reference(&stored),
                "image" => decode_image_reference(&stored),
                _ => None,
            };
            if let Some(reference) = reference {
                let directory = if entry_type == "file" {
                    &self.file_history_dir
                } else {
                    &self.image_history_dir
                };
                payloads.push(ExternalHistoryPayload {
                    path: resolve_file_reference_at(directory, &reference)?,
                });
            }
        }
        Ok(payloads)
    }

    pub(super) fn delete_rows_in_transaction(
        tx: &Transaction<'_>,
        ids: &[i64],
        has_composite_schema: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if ids.is_empty() {
            return Ok(());
        }
        let mut affected_batches = std::collections::BTreeSet::new();
        for id in ids {
            let batch_id: Option<String> = tx.query_row(
                "SELECT batch_id FROM history WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )?;
            if let Some(batch_id) = batch_id {
                affected_batches.insert(batch_id);
            }
            if has_composite_schema {
                tx.execute(
                    "UPDATE history_composite_events SET history_id=NULL WHERE history_id=?1",
                    params![id],
                )?;
                tx.execute("DELETE FROM history_parts WHERE history_id=?1", params![id])?;
            }
            tx.execute("DELETE FROM history WHERE id = ?1", params![id])?;
        }
        for batch_id in affected_batches {
            tx.execute(
                "UPDATE history SET batch_status = 'incomplete'
                 WHERE batch_id = ?1
                   AND (SELECT COUNT(*) FROM history WHERE batch_id = ?1) < batch_total",
                params![batch_id],
            )?;
        }
        Ok(())
    }

    pub(super) fn cleanup_external_payloads(
        &self,
        payloads: &[ExternalHistoryPayload],
        preserve_path: Option<&Path>,
    ) {
        let paths: Vec<_> = payloads
            .iter()
            .map(|payload| payload.path.clone())
            .collect();
        self.remove_unreferenced_payload_paths(&paths, preserve_path);
    }
}
