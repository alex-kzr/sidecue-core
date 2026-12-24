//! Dataset-only storage. No session, meeting, ASR, model or capture device is touched.
use super::Store;
use crate::error::{identifier, require};
use crate::training::{
    training_text, training_uuid, MAX_TRAINING_ITEMS, MAX_TRAINING_SAMPLES,
    MAX_TRAINING_STORAGE_BYTES, MAX_TRAINING_TAKES,
};
use crate::{
    CoreError, CreateTrainingItem, QuarantinedTrainingItem, Result, TrainingItem, TrainingItemKind,
    TrainingItemSource, TrainingQuality, TrainingTake, TrainingTakeState,
};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::BTreeMap;

pub(super) fn initialize_schema(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS training_items (
            id TEXT PRIMARY KEY, payload TEXT NOT NULL, created_at TEXT NOT NULL,
            trashed INTEGER NOT NULL CHECK(trashed IN (0,1))
        );
        CREATE TABLE IF NOT EXISTS training_takes (
            id TEXT PRIMARY KEY, item_id TEXT NOT NULL REFERENCES training_items(id) ON DELETE RESTRICT,
            payload TEXT NOT NULL, created_at TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('recording','ready','failed','interrupted'))
        );
        CREATE INDEX IF NOT EXISTS training_takes_item ON training_takes(item_id,created_at,id);
        CREATE UNIQUE INDEX IF NOT EXISTS training_takes_active ON training_takes(item_id) WHERE state='recording';
        CREATE TABLE IF NOT EXISTS training_item_quarantine (
            quarantine_id TEXT PRIMARY KEY, item_id TEXT NOT NULL UNIQUE,
            payload TEXT NOT NULL, created_at TEXT NOT NULL,
            manifest_token TEXT NOT NULL, audio_file_count INTEGER NOT NULL,
            total_bytes INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

fn read_item(connection: &Connection, id: &str) -> Result<Option<TrainingItem>> {
    let json: Option<String> = connection
        .query_row(
            "SELECT payload FROM training_items WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| {
        let mut item: TrainingItem = serde_json::from_str(&json)?;
        let mut statement = connection.prepare(
            "SELECT payload FROM training_takes WHERE item_id=?1 ORDER BY created_at,id",
        )?;
        let rows = statement.query_map([id], |row| row.get::<_, String>(0))?;
        item.takes.clear();
        for row in rows {
            item.takes.push(serde_json::from_str(&row?)?);
        }
        Ok(item)
    })
    .transpose()
}

fn require_item(connection: &Connection, id: &str) -> Result<TrainingItem> {
    training_uuid(id)?;
    read_item(connection, id)?.ok_or_else(|| CoreError::Validation("unknown training item".into()))
}

fn archived_item_id_exists(connection: &Connection, id: &str) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM training_item_quarantine WHERE item_id=?1)",
        [id],
        |row| row.get(0),
    )?)
}

fn read_quarantined_item(
    connection: &Connection,
    quarantine_id: &str,
) -> Result<Option<QuarantinedTrainingItem>> {
    let row: Option<(String, String, String, String, usize, u64)> = connection
        .query_row(
            "SELECT item_id,payload,created_at,manifest_token,audio_file_count,total_bytes FROM training_item_quarantine WHERE quarantine_id=?1",
            [quarantine_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?)),
        )
        .optional()?;
    row.map(
        |(item_id, payload, created_at, manifest_token, audio_file_count, total_bytes)| {
            let item: TrainingItem = serde_json::from_str(&payload)?;
            require(
                item.id == item_id,
                "quarantined training item identity mismatch",
            )?;
            Ok(QuarantinedTrainingItem {
                quarantine_id: quarantine_id.to_owned(),
                item,
                created_at,
                manifest_token,
                audio_file_count,
                total_bytes,
            })
        },
    )
    .transpose()
}

fn read_take(connection: &Connection, id: &str) -> Result<Option<TrainingTake>> {
    let json: Option<String> = connection
        .query_row(
            "SELECT payload FROM training_takes WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| Ok(serde_json::from_str(&json)?))
        .transpose()
}

fn require_take(connection: &Connection, id: &str) -> Result<TrainingTake> {
    training_uuid(id)?;
    read_take(connection, id)?.ok_or_else(|| CoreError::Validation("unknown training take".into()))
}

fn check_revision(item: &TrainingItem, expected: u64) -> Result<()> {
    if item.revision == expected {
        Ok(())
    } else {
        Err(CoreError::TrainingRevisionConflict {
            item_id: item.id.clone(),
            expected,
            current: item.revision,
        })
    }
}

fn increment_user_revision(item: &mut TrainingItem) -> Result<()> {
    require(
        item.revision < i64::MAX as u64,
        "training item revision exceeds bounds",
    )?;
    item.revision += 1;
    Ok(())
}

fn write_item(transaction: &Transaction<'_>, item: &mut TrainingItem) -> Result<()> {
    let state_revision: Option<u64> = transaction
        .query_row(
            "SELECT json_extract(payload,'$.stateRevision') FROM training_items WHERE id=?1",
            [&item.id],
            |row| row.get(0),
        )
        .optional()?;
    item.state_revision = state_revision
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| CoreError::Validation("training state revision overflow".into()))?;
    item.updated_at = Utc::now().to_rfc3339();
    let mut stored = item.clone();
    stored.takes.clear();
    transaction.execute("INSERT INTO training_items(id,payload,created_at,trashed) VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload,trashed=excluded.trashed", params![item.id,serde_json::to_string(&stored)?,item.created_at,item.trashed])?;
    Ok(())
}

fn write_take(transaction: &Transaction<'_>, take: &TrainingTake) -> Result<()> {
    let state = match take.state {
        TrainingTakeState::Recording => "recording",
        TrainingTakeState::Ready => "ready",
        TrainingTakeState::Failed => "failed",
        TrainingTakeState::Interrupted => "interrupted",
    };
    transaction.execute("INSERT INTO training_takes(id,item_id,payload,created_at,state) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload,state=excluded.state", params![take.id,take.item_id,serde_json::to_string(take)?,take.created_at,state])?;
    Ok(())
}

fn storage_bytes(connection: &Connection) -> Result<usize> {
    // A recording must retain room for final hash/quality or an escaped failure
    // diagnostic. Otherwise reaching the metadata quota could prevent recovery.
    Ok(connection.query_row("SELECT COALESCE((SELECT SUM(length(CAST(payload AS BLOB))) FROM training_items),0)+COALESCE((SELECT SUM(length(CAST(payload AS BLOB))) FROM training_takes),0)+(SELECT COUNT(*)*2048 FROM training_takes WHERE state='recording')", [], |row|row.get(0))?)
}

fn check_storage(transaction: &Transaction<'_>) -> Result<()> {
    let bytes = storage_bytes(transaction)?;
    require(
        bytes <= MAX_TRAINING_STORAGE_BYTES,
        "training metadata exceeds 8 MiB; reduce drafts or take text",
    )
}

fn editable(item: &TrainingItem) -> Result<()> {
    require(!item.trashed, "training item is in trash")?;
    require(
        !item
            .takes
            .iter()
            .any(|take| take.state == TrainingTakeState::Recording),
        "training item is currently recording",
    )
}

impl Store {
    /// Returns at most 500 independent dataset items, including trash only on explicit request.
    pub fn list_training_items(&self, include_deleted: bool) -> Result<Vec<TrainingItem>> {
        let mut statement = self.connection.prepare(
            "SELECT id FROM training_items WHERE ?1 OR trashed=0 ORDER BY created_at,id",
        )?;
        let rows = statement.query_map([include_deleted], |row| row.get::<_, String>(0))?;
        let mut items = Vec::new();
        for row in rows {
            if let Some(item) = read_item(&self.connection, &row?)? {
                items.push(item);
            }
        }
        Ok(items)
    }

    /// Retrieves a dataset prompt and its takes, including soft-deleted metadata.
    pub fn get_training_item(&self, id: &str) -> Result<Option<TrainingItem>> {
        training_uuid(id)?;
        read_item(&self.connection, id)
    }

    /// Retrieves one owned take; callers separately gate trash/export permissions.
    pub fn get_training_take(&self, id: &str) -> Result<Option<TrainingTake>> {
        training_uuid(id)?;
        read_take(&self.connection, id)
    }

    /// Links a verified, already finalized orphan WAV to a manual draft.
    /// The supplied text is a reconstruction, not a confirmed transcript or capture script.
    /// The caller must validate the owned WAV and its hash again immediately before this call.
    pub fn recover_orphan_training_take(
        &self,
        item_id: &str,
        take_id: &str,
        text: &str,
        sample_count: u64,
        sha256: &str,
        quality: &TrainingQuality,
    ) -> Result<TrainingItem> {
        training_uuid(item_id)?;
        training_uuid(take_id)?;
        training_text(text)?;
        require(
            sample_count > 0 && sample_count <= MAX_TRAINING_SAMPLES,
            "recovered training take must contain 1..320000 samples",
        )?;
        require(
            sha256.len() == 64
                && sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "recovered training WAV hash must be lowercase SHA256",
        )?;
        quality.validate(sample_count)?;

        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        if let Some(existing) = read_take(&transaction, take_id)? {
            require(
                existing.item_id == item_id
                    && existing.source_id == "recovered:unknown"
                    && existing.sha256.as_deref() == Some(sha256),
                "training take identity already belongs to different content",
            )?;
            let item = require_item(&transaction, item_id)?;
            require(
                item.original_text == text,
                "recovered training item already has different reconstructed text",
            )?;
            return Ok(item);
        }
        let mut item = if let Some(existing) = read_item(&transaction, item_id)? {
            require(
                !existing.trashed
                    && existing.source == TrainingItemSource::Manual
                    && existing.dictionary_refs.is_empty()
                    && existing.original_text == text
                    && existing.text == text
                    && existing
                        .takes
                        .iter()
                        .all(|take| take.source_id == "recovered:unknown"),
                "training item identity already belongs to another prompt",
            )?;
            editable(&existing)?;
            require(
                existing.takes.iter().filter(|take| !take.trashed).count() < MAX_TRAINING_TAKES
                    && existing.takes.len() < MAX_TRAINING_TAKES * 5,
                "recovered training item exceeds take limit",
            )?;
            existing
        } else {
            require(
                !archived_item_id_exists(&transaction, item_id)?,
                "training card ID is reserved by a quarantined card; restore it before reuse",
            )?;
            let count: usize =
                transaction
                    .query_row("SELECT COUNT(*) FROM training_items", [], |row| row.get(0))?;
            require(
                count < MAX_TRAINING_ITEMS,
                "training catalog is limited to 500 prompts",
            )?;
            let now = Utc::now().to_rfc3339();
            TrainingItem {
                id: item_id.to_owned(),
                text: text.to_owned(),
                original_text: text.to_owned(),
                revision: 1,
                state_revision: 0,
                dictionary_refs: Vec::new(),
                repetition: 1,
                source: TrainingItemSource::Manual,
                generator_version: None,
                kind: if text.chars().count() > 500 {
                    TrainingItemKind::Long
                } else {
                    TrainingItemKind::Short
                },
                trashed: false,
                takes: Vec::new(),
                accepted_take_id: None,
                created_at: now.clone(),
                updated_at: now,
            }
        };
        let now = Utc::now().to_rfc3339();
        let take = TrainingTake {
            id: take_id.to_owned(),
            item_id: item_id.to_owned(),
            source_id: "recovered:unknown".into(),
            captured_text: String::new(),
            text_revision: item.revision,
            transcript: String::new(),
            transcript_confirmed: false,
            accepted_at_revision: None,
            trashed: false,
            sample_rate: 16_000,
            channels: 1,
            bits_per_sample: 16,
            sample_count,
            duration_ms: sample_count / 16,
            state: TrainingTakeState::Ready,
            error: None,
            relative_path: format!("{item_id}/{take_id}.wav"),
            sha256: Some(sha256.to_owned()),
            quality: Some(quality.clone()),
            created_at: now.clone(),
            updated_at: now,
        };
        write_item(&transaction, &mut item)?;
        write_take(&transaction, &take)?;
        check_storage(&transaction)?;
        transaction.commit()?;
        self.get_training_item(item_id)?
            .ok_or_else(|| CoreError::Validation("unknown recovered training item".into()))
    }

    /// Creates up to 500 prompts atomically. Equal immutable identities retry without rewriting.
    /// Provenance is frozen, not linked to live dictionary rows; callers materialize it from
    /// the actual selected catalog before this boundary. No deleted draft is resurrected.
    pub fn create_training_items(
        &self,
        drafts: &[CreateTrainingItem],
    ) -> Result<Vec<TrainingItem>> {
        require(
            !drafts.is_empty() && drafts.len() <= MAX_TRAINING_ITEMS,
            "training creation batch must contain 1..500 prompts",
        )?;
        for draft in drafts {
            draft.validate()?;
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut new_items = BTreeMap::new();
        for draft in drafts {
            require(
                !archived_item_id_exists(&transaction, &draft.id)?,
                "training card is quarantined; restore it before generating the same card",
            )?;
            let existing =
                read_item(&transaction, &draft.id)?.or_else(|| new_items.get(&draft.id).cloned());
            if let Some(existing) = existing {
                require(
                    existing.original_text == draft.text
                        && existing.dictionary_refs == draft.dictionary_refs
                        && existing.source == draft.source
                        && existing.generator_version == draft.generator_version
                        && existing.kind == draft.kind
                        && existing.repetition == draft.repetition,
                    "training identity already belongs to different source content",
                )?;
                continue;
            }
            let now = Utc::now().to_rfc3339();
            let item = TrainingItem {
                id: draft.id.clone(),
                text: draft.text.clone(),
                original_text: draft.text.clone(),
                revision: 1,
                state_revision: 1,
                dictionary_refs: draft.dictionary_refs.clone(),
                repetition: draft.repetition,
                source: draft.source,
                generator_version: draft.generator_version,
                kind: draft.kind,
                trashed: false,
                takes: Vec::new(),
                accepted_take_id: None,
                created_at: now.clone(),
                updated_at: now,
            };
            new_items.insert(draft.id.clone(), item);
        }
        let count: usize =
            transaction.query_row("SELECT COUNT(*) FROM training_items", [], |row| row.get(0))?;
        require(count.saturating_add(new_items.len()) <= MAX_TRAINING_ITEMS,
            "training catalog is limited to 500 prompts including trash; select fewer source dictionaries")?;
        let mut projected = storage_bytes(&transaction)?;
        for item in new_items.values() {
            // Reserve for timestamp formatting differences before making any insert.
            projected = projected
                .saturating_add(serde_json::to_vec(item)?.len())
                .saturating_add(128);
        }
        require(
            projected <= MAX_TRAINING_STORAGE_BYTES,
            "training metadata exceeds 8 MiB; reduce drafts or take text",
        )?;
        for item in new_items.values_mut() {
            write_item(&transaction, item)?;
        }
        check_storage(&transaction)?;
        transaction.commit()?;
        drafts
            .iter()
            .map(|draft| require_item(&self.connection, &draft.id))
            .collect()
    }

    /// Changes exact reading text using user revision CAS; accepted selection is cleared.
    /// Original prompt, all captured scripts, takes and confirmation history are preserved.
    pub fn save_training_text(
        &self,
        id: &str,
        expected_revision: u64,
        text: &str,
    ) -> Result<TrainingItem> {
        training_text(text)?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut item = require_item(&transaction, id)?;
        check_revision(&item, expected_revision)?;
        editable(&item)?;
        if item.text == text {
            return Ok(item);
        }
        item.text = text.to_owned();
        item.accepted_take_id = None;
        increment_user_revision(&mut item)?;
        write_item(&transaction, &mut item)?;
        check_storage(&transaction)?;
        transaction.commit()?;
        Ok(item)
    }

    /// Creates one dataset take before capture; freezes the exact current reading script.
    /// Capture is desktop-owned. Only microphone or synthetic fixture sources are accepted.
    pub fn start_training_take(
        &self,
        item_id: &str,
        take_id: &str,
        expected_revision: u64,
        source_id: &str,
    ) -> Result<TrainingTake> {
        training_uuid(take_id)?;
        identifier(source_id, "training microphone source")?;
        require(
            source_id.starts_with("mic:") || source_id.starts_with("synthetic:"),
            "training capture requires microphone or synthetic fixture source",
        )?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut item = require_item(&transaction, item_id)?;
        check_revision(&item, expected_revision)?;
        if let Some(existing) = read_take(&transaction, take_id)? {
            require(
                !item.trashed && existing.state == TrainingTakeState::Recording,
                "training take identity is already closed; create a new take",
            )?;
            require(
                existing.item_id == item_id
                    && existing.source_id == source_id
                    && existing.text_revision == expected_revision,
                "training take identity already belongs to another capture",
            )?;
            return Ok(existing);
        }
        editable(&item)?;
        require(
            item.takes.iter().filter(|take| !take.trashed).count() < MAX_TRAINING_TAKES
                && item.takes.len() < MAX_TRAINING_TAKES * 5,
            "training prompt is limited to ten active and fifty archived takes",
        )?;
        let now = Utc::now().to_rfc3339();
        let take = TrainingTake {
            id: take_id.to_owned(),
            item_id: item_id.to_owned(),
            source_id: source_id.to_owned(),
            captured_text: item.text.clone(),
            text_revision: item.revision,
            transcript: item.text.clone(),
            transcript_confirmed: false,
            accepted_at_revision: None,
            trashed: false,
            sample_rate: 16_000,
            channels: 1,
            bits_per_sample: 16,
            sample_count: 0,
            duration_ms: 0,
            state: TrainingTakeState::Recording,
            error: None,
            relative_path: format!("{item_id}/{take_id}.wav"),
            sha256: None,
            quality: None,
            created_at: now.clone(),
            updated_at: now,
        };
        write_take(&transaction, &take)?;
        write_item(&transaction, &mut item)?;
        check_storage(&transaction)?;
        transaction.commit()?;
        Ok(take)
    }

    /// Finalizes a take after the desktop verifies a complete hashed WAV; identical retries are safe.
    /// An unconfirmed interrupted row may be reconciled with its verified owned finalized file.
    /// The script remains an unconfirmed candidate transcript until explicit acceptance.
    pub fn finish_training_take(
        &self,
        take_id: &str,
        sample_count: u64,
        sha256: &str,
        quality: &TrainingQuality,
    ) -> Result<TrainingTake> {
        require(
            sample_count > 0 && sample_count <= MAX_TRAINING_SAMPLES,
            "training take must contain 1..320000 samples within twenty seconds",
        )?;
        require(
            sha256.len() == 64
                && sha256
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "training WAV hash must be lowercase SHA256",
        )?;
        quality.validate(sample_count)?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut take = require_take(&transaction, take_id)?;
        let mut item = require_item(&transaction, &take.item_id)?;
        require(!item.trashed, "training item is in trash")?;
        if take.state == TrainingTakeState::Ready {
            require(
                take.sample_count == sample_count
                    && take.sha256.as_deref() == Some(sha256)
                    && take.quality.as_ref() == Some(quality),
                "training take is already finalized with different content",
            )?;
            return Ok(take);
        }
        let recoverable = take.state == TrainingTakeState::Interrupted
            && !take.transcript_confirmed
            && !take.trashed
            && item.accepted_take_id.as_deref() != Some(take_id)
            && take.sha256.is_none()
            && take.quality.is_none()
            && take.sample_count == 0;
        require(
            take.state == TrainingTakeState::Recording || recoverable,
            "training take is no longer recording or recoverable from a verified finalized WAV",
        )?;
        take.sample_count = sample_count;
        take.duration_ms = sample_count / 16;
        take.sha256 = Some(sha256.to_owned());
        take.quality = Some(quality.clone());
        take.state = TrainingTakeState::Ready;
        take.error = None;
        take.updated_at = Utc::now().to_rfc3339();
        write_take(&transaction, &take)?;
        write_item(&transaction, &mut item)?;
        check_storage(&transaction)?;
        transaction.commit()?;
        Ok(take)
    }

    /// Marks an unfinished take failed/interrupted without accepting or fabricating WAV completion.
    pub fn fail_training_take(
        &self,
        take_id: &str,
        safe_error: &str,
        interrupted: bool,
    ) -> Result<TrainingTake> {
        require(
            !safe_error.trim().is_empty()
                && safe_error.len() <= 512
                && !safe_error.chars().any(char::is_control),
            "invalid training capture diagnostic",
        )?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut take = require_take(&transaction, take_id)?;
        if take.state != TrainingTakeState::Recording {
            return Ok(take);
        }
        let mut item = require_item(&transaction, &take.item_id)?;
        take.state = if interrupted {
            TrainingTakeState::Interrupted
        } else {
            TrainingTakeState::Failed
        };
        take.error = Some(safe_error.to_owned());
        take.updated_at = Utc::now().to_rfc3339();
        write_take(&transaction, &take)?;
        write_item(&transaction, &mut item)?;
        check_storage(&transaction)?;
        transaction.commit()?;
        Ok(take)
    }

    /// Explicitly selects one ready take and confirms exact user-supplied transcript truth.
    /// Accepting another take preserves earlier accepted transcripts and changes the selection.
    pub fn accept_training_take(
        &self,
        item_id: &str,
        take_id: &str,
        expected_revision: u64,
        transcript: &str,
    ) -> Result<TrainingItem> {
        training_text(transcript)?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut item = require_item(&transaction, item_id)?;
        check_revision(&item, expected_revision)?;
        editable(&item)?;
        let mut take = require_take(&transaction, take_id)?;
        require(
            take.item_id == item_id,
            "training take belongs to another prompt",
        )?;
        require(
            !take.trashed
                && take.state == TrainingTakeState::Ready
                && take.sample_count > 0
                && take.sha256.is_some()
                && take.quality.is_some(),
            "only complete ready training takes can be accepted",
        )?;
        if item.accepted_take_id.as_deref() == Some(take_id)
            && take.transcript_confirmed
            && take.transcript == transcript
        {
            return Ok(item);
        }
        if let Some(previous_id) = item.accepted_take_id.as_deref() {
            if previous_id != take_id {
                let mut previous = require_take(&transaction, previous_id)?;
                if previous.transcript_confirmed && previous.accepted_at_revision.is_none() {
                    previous.accepted_at_revision = Some(0);
                    write_take(&transaction, &previous)?;
                }
            }
        }
        take.transcript = transcript.to_owned();
        take.transcript_confirmed = true;
        take.updated_at = Utc::now().to_rfc3339();
        item.accepted_take_id = Some(take_id.to_owned());
        increment_user_revision(&mut item)?;
        take.accepted_at_revision = Some(item.revision);
        write_take(&transaction, &take)?;
        write_item(&transaction, &mut item)?;
        check_storage(&transaction)?;
        transaction.commit()?;
        self.get_training_item(item_id)?
            .ok_or_else(|| CoreError::Validation("unknown training item".into()))
    }

    /// Moves one closed take to or from recoverable trash. Its WAV is never removed.
    pub fn set_training_take_trash(
        &self,
        item_id: &str,
        take_id: &str,
        expected_revision: u64,
        trashed: bool,
    ) -> Result<TrainingItem> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut item = require_item(&transaction, item_id)?;
        check_revision(&item, expected_revision)?;
        editable(&item)?;
        let mut take = require_take(&transaction, take_id)?;
        require(
            take.item_id == item_id,
            "training take belongs to another prompt",
        )?;
        require(
            take.state != TrainingTakeState::Recording,
            "training take is recording",
        )?;
        if take.trashed == trashed {
            return Ok(item);
        }
        if !trashed {
            require(
                item.takes
                    .iter()
                    .filter(|candidate| !candidate.trashed)
                    .count()
                    < MAX_TRAINING_TAKES,
                "restore requires a free active take slot",
            )?;
        }
        take.trashed = trashed;
        take.updated_at = Utc::now().to_rfc3339();
        if trashed && item.accepted_take_id.as_deref() == Some(take_id) {
            if take.transcript_confirmed && take.accepted_at_revision.is_none() {
                take.accepted_at_revision = Some(0);
            }
            item.accepted_take_id = item
                .takes
                .iter()
                .filter(|candidate| {
                    candidate.id != take_id
                        && !candidate.trashed
                        && candidate.state == TrainingTakeState::Ready
                        && candidate.transcript_confirmed
                        && candidate.accepted_at_revision.is_some()
                })
                .max_by_key(|candidate| candidate.accepted_at_revision)
                .map(|candidate| candidate.id.clone());
        } else if !trashed
            && item.accepted_take_id.is_none()
            && take.state == TrainingTakeState::Ready
            && take.transcript_confirmed
            && take.accepted_at_revision.is_some()
        {
            item.accepted_take_id = Some(take_id.to_owned());
        }
        increment_user_revision(&mut item)?;
        write_take(&transaction, &take)?;
        write_item(&transaction, &mut item)?;
        check_storage(&transaction)?;
        transaction.commit()?;
        self.get_training_item(item_id)?
            .ok_or_else(|| CoreError::Validation("unknown training item".into()))
    }

    /// Soft-deletes a prompt with CAS; files and confirmation history remain restorable.
    pub fn trash_training_item(&self, id: &str, expected_revision: u64) -> Result<TrainingItem> {
        self.set_training_trash(id, expected_revision, true)
    }

    /// Restores a soft-deleted prompt with CAS, including its prior accepted take.
    pub fn restore_training_item(&self, id: &str, expected_revision: u64) -> Result<TrainingItem> {
        self.set_training_trash(id, expected_revision, false)
    }

    /// Atomically removes a card and every take row into a durable metadata snapshot.
    /// The desktop first moves its complete WAV directory into the matching quarantine.
    pub fn quarantine_training_item(
        &self,
        expected: &TrainingItem,
        quarantine_id: &str,
        manifest_token: &str,
        audio_file_count: usize,
        total_bytes: u64,
    ) -> Result<QuarantinedTrainingItem> {
        training_uuid(quarantine_id)?;
        require(
            manifest_token.len() == 64
                && manifest_token
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                && audio_file_count <= MAX_TRAINING_TAKES * 5,
            "invalid training card audio manifest",
        )?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let item = require_item(&transaction, &expected.id)?;
        check_revision(&item, expected.revision)?;
        require(item == *expected, "training card changed during quarantine")?;
        require(
            !item
                .takes
                .iter()
                .any(|take| take.state == TrainingTakeState::Recording),
            "training item is currently recording",
        )?;
        let archived_count: usize =
            transaction.query_row("SELECT COUNT(*) FROM training_item_quarantine", [], |row| {
                row.get(0)
            })?;
        require(
            archived_count < MAX_TRAINING_ITEMS,
            "training card quarantine is full",
        )?;
        let created_at = Utc::now().to_rfc3339();
        transaction.execute("INSERT INTO training_item_quarantine(quarantine_id,item_id,payload,created_at,manifest_token,audio_file_count,total_bytes) VALUES(?1,?2,?3,?4,?5,?6,?7)", params![quarantine_id,item.id,serde_json::to_string(&item)?,created_at,manifest_token,audio_file_count,total_bytes])?;
        transaction.execute("DELETE FROM training_takes WHERE item_id=?1", [&item.id])?;
        require(
            transaction.execute("DELETE FROM training_items WHERE id=?1", [&item.id])? == 1,
            "training card changed during quarantine",
        )?;
        transaction.commit()?;
        Ok(QuarantinedTrainingItem {
            quarantine_id: quarantine_id.to_owned(),
            item,
            created_at,
            manifest_token: manifest_token.to_owned(),
            audio_file_count,
            total_bytes,
        })
    }

    /// Returns one archived card without modifying its metadata.
    pub fn get_quarantined_training_item(
        &self,
        quarantine_id: &str,
    ) -> Result<Option<QuarantinedTrainingItem>> {
        training_uuid(quarantine_id)?;
        read_quarantined_item(&self.connection, quarantine_id)
    }

    /// Lists archived cards in stable creation order.
    pub fn list_quarantined_training_items(&self) -> Result<Vec<QuarantinedTrainingItem>> {
        let mut statement = self.connection.prepare(
            "SELECT quarantine_id FROM training_item_quarantine ORDER BY created_at,quarantine_id",
        )?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        ids.into_iter()
            .map(|id| {
                read_quarantined_item(&self.connection, &id)?.ok_or_else(|| {
                    CoreError::Validation("quarantined training card disappeared".into())
                })
            })
            .collect()
    }

    /// Restores the exact card snapshot and every take in one SQLite transaction.
    /// Existing IDs are never overwritten, including IDs owned by another card.
    pub fn restore_quarantined_training_item(
        &self,
        expected: &QuarantinedTrainingItem,
    ) -> Result<TrainingItem> {
        training_uuid(&expected.quarantine_id)?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let archived = read_quarantined_item(&transaction, &expected.quarantine_id)?
            .ok_or_else(|| CoreError::Validation("quarantined training card not found".into()))?;
        require(archived == *expected, "quarantined training card changed")?;
        let item = archived.item;
        require(
            read_item(&transaction, &item.id)?.is_none(),
            "training card ID is occupied",
        )?;
        for take in &item.takes {
            require(
                take.item_id == item.id,
                "quarantined take belongs to another card",
            )?;
            require(
                read_take(&transaction, &take.id)?.is_none(),
                "training take ID is occupied",
            )?;
        }
        let mut stored = item.clone();
        stored.takes.clear();
        transaction.execute(
            "INSERT INTO training_items(id,payload,created_at,trashed) VALUES(?1,?2,?3,?4)",
            params![
                item.id,
                serde_json::to_string(&stored)?,
                item.created_at,
                item.trashed
            ],
        )?;
        for take in &item.takes {
            let state = match take.state {
                TrainingTakeState::Recording => "recording",
                TrainingTakeState::Ready => "ready",
                TrainingTakeState::Failed => "failed",
                TrainingTakeState::Interrupted => "interrupted",
            };
            transaction.execute("INSERT INTO training_takes(id,item_id,payload,created_at,state) VALUES(?1,?2,?3,?4,?5)", params![take.id,take.item_id,serde_json::to_string(take)?,take.created_at,state])?;
        }
        check_storage(&transaction)?;
        require(
            transaction.execute(
                "DELETE FROM training_item_quarantine WHERE quarantine_id=?1",
                [&expected.quarantine_id],
            )? == 1,
            "quarantined training card disappeared",
        )?;
        transaction.commit()?;
        Ok(item)
    }

    fn set_training_trash(
        &self,
        id: &str,
        expected_revision: u64,
        trashed: bool,
    ) -> Result<TrainingItem> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut item = require_item(&transaction, id)?;
        check_revision(&item, expected_revision)?;
        require(
            !item
                .takes
                .iter()
                .any(|take| take.state == TrainingTakeState::Recording),
            "training item is currently recording",
        )?;
        if item.trashed == trashed {
            return Ok(item);
        }
        item.trashed = trashed;
        increment_user_revision(&mut item)?;
        write_item(&transaction, &mut item)?;
        transaction.commit()?;
        Ok(item)
    }

    /// Retrieves all active, ready, explicitly confirmed takes for each active prompt.
    /// Audio verification and export remain desktop-owned.
    pub fn export_training_items(&self) -> Result<Vec<TrainingItem>> {
        let mut items = self.list_training_items(false)?;
        items.retain_mut(|item| {
            item.takes.retain(|take| {
                !take.trashed
                    && take.state == TrainingTakeState::Ready
                    && take.transcript_confirmed
                    && (take.accepted_at_revision.is_some()
                        || item.accepted_take_id.as_deref() == Some(take.id.as_str()))
                    && take.sha256.is_some()
            });
            !item.takes.is_empty()
        });
        Ok(items)
    }

    /// Marks stale dataset captures interrupted on normal startup without touching meetings or audio.
    /// Shared catalog mode does not call this recovery or accept any transcript.
    pub fn recover_interrupted_training_takes(&self) -> Result<usize> {
        let mut statement = self
            .connection
            .prepare("SELECT id FROM training_takes WHERE state='recording' ORDER BY id")?;
        let ids = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(statement);
        for id in &ids {
            self.fail_training_take(id, "Training capture interrupted before finalization", true)?;
        }
        Ok(ids.len())
    }
}
