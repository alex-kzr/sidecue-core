use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction};

use crate::actions::{explain_action, legacy_explain_action};
use crate::error::{identifier, require};
use crate::model::{stored_zoom, validate_zoom};
use crate::model::{MAX_SEGMENTS, MAX_SNAPSHOTS};
use crate::{
    default_actions, AgentAction, CoreError, Result, SelectionSnapshot, SessionAsrConfig,
    SessionInfo, Settings, Theme, TranscriptAppearance, TranscriptSegment, TranscriptState,
};

mod chats;
mod dictionaries;
mod meeting_titles;
mod meetings;
mod proposals;
mod training;

const MAX_SESSIONS: usize = 100;
const DAY_MS: i64 = 24 * 60 * 60 * 1_000;
const RETENTION_INTERVAL_MS: i64 = 60_000;
const RETENTION_BATCH_ROWS: usize = 1_000;

/// Local SQLite repository for transcripts, snapshots, settings, actions and chats.
/// It stores no raw audio or API keys.
///
/// The desktop owns serialization (for example, a mutex) around this connection.
/// History is bounded to 100 sessions, 10,000 final rows and 500 snapshots per session.
pub struct Store {
    connection: Connection,
    retention_days: Cell<u32>,
    last_retention_check_ms: Cell<i64>,
    migration_backup_path: Option<PathBuf>,
}

impl Store {
    /// Opens or initializes a file-backed SQLite store.
    ///
    /// # Errors
    /// Returns SQLite errors when the directory does not exist or schema initialization fails.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        Self::initialize(Connection::open(path)?, Some(path), false)
    }

    /// Opens an already existing profile database only as a shared dictionary catalog.
    ///
    /// Schema migration and versioned dictionary updates may run, but transcript
    /// retention, chat recovery, settings seeding and ordinary startup rewrites do not.
    pub fn open_catalog(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        require(
            path.is_file(),
            "dictionary catalog must be an existing profile database",
        )?;
        Self::initialize(
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?,
            Some(path),
            true,
        )
    }

    /// Consistent local snapshot before a legacy v9 migration or pending corpus update.
    /// A new database, in-memory fixture or already updated database has no new backup.
    pub fn migration_backup_path(&self) -> Option<&Path> {
        self.migration_backup_path.as_deref()
    }

    /// Creates an isolated transient SQLite store for fixtures/tests.
    pub fn in_memory() -> Result<Self> {
        Self::initialize(Connection::open_in_memory()?, None, false)
    }

    fn initialize(connection: Connection, path: Option<&Path>, catalog_only: bool) -> Result<Self> {
        connection.busy_timeout(Duration::from_secs(5))?;
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        require(
            version <= 9,
            "database schema is newer than this application",
        )?;
        let existing_tables: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%')",
            [],
            |row| row.get(0),
        )?;
        let backup_label = if version < 9 && existing_tables {
            Some("training-v9")
        } else if existing_tables && dictionaries::needs_bundle_upgrade(&connection)? {
            Some("bundle-v7")
        } else {
            None
        };
        let migration_backup_path = if let Some(label) = backup_label {
            path.map(|path| dictionaries::backup_before_migration(&connection, path, label))
                .transpose()?
        } else {
            None
        };
        connection.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA secure_delete = ON;",
        )?;
        let existing_actions: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='actions')",
            [],
            |row| row.get(0),
        )?;
        // Additive v9 migration preserves existing transcript, snapshot, chat and
        // settings payload bytes; dictionary updates participate in this transaction.
        let migration = rusqlite::Transaction::new_unchecked(
            &connection,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        migration.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK(id = 1), payload TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS actions (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS sessions (id TEXT PRIMARY KEY, created_at TEXT NOT NULL, created_ms INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS session_asr_configs (
                 session_id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL,
                 backend TEXT NOT NULL, model TEXT NOT NULL, language TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS segments (
                 id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 start_ms INTEGER NOT NULL, source_id TEXT NOT NULL, revision INTEGER NOT NULL,
                 created_ms INTEGER NOT NULL, payload TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS segments_session_time ON segments(session_id, start_ms, source_id);
             CREATE INDEX IF NOT EXISTS segments_retention ON segments(created_ms);
             CREATE TABLE IF NOT EXISTS snapshots (
                 id TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 created_ms INTEGER NOT NULL, payload TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS snapshots_session ON snapshots(session_id, created_ms);
             CREATE INDEX IF NOT EXISTS snapshots_retention ON snapshots(created_ms);
             CREATE TABLE IF NOT EXISTS chats (
                 id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL, updated_ms INTEGER NOT NULL,
                 snapshot_json TEXT NOT NULL, action_json TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS chats_updated ON chats(updated_ms);
             CREATE TABLE IF NOT EXISTS chat_messages (
                 id TEXT PRIMARY KEY, chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
                 role TEXT NOT NULL CHECK(role IN ('user','assistant')),
                 text TEXT NOT NULL, status TEXT NOT NULL CHECK(status IN ('pending','running','completed','cancelled','failed','interrupted')),
                 request_id TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL, error TEXT,
                 UNIQUE(chat_id,request_id,role)
             );
             CREATE TABLE IF NOT EXISTS chat_images (
                 message_id TEXT NOT NULL REFERENCES chat_messages(id) ON DELETE CASCADE,
                 position INTEGER NOT NULL, data BLOB NOT NULL,
                 PRIMARY KEY(message_id, position)
             );
             CREATE INDEX IF NOT EXISTS chat_messages_chat ON chat_messages(chat_id);
             CREATE UNIQUE INDEX IF NOT EXISTS chat_messages_active ON chat_messages(chat_id)
                 WHERE role='assistant' AND status IN ('pending','running');
             CREATE TABLE IF NOT EXISTS chat_preferences (
                 chat_id TEXT PRIMARY KEY REFERENCES chats(id) ON DELETE CASCADE,
                 payload TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS dictionary_local_profile (
                 singleton INTEGER PRIMARY KEY CHECK(singleton=1), id TEXT NOT NULL UNIQUE
             );
             CREATE TABLE IF NOT EXISTS dictionary_projects (
                 id TEXT PRIMARY KEY, name TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS terminology_dictionaries (
                 id TEXT PRIMARY KEY, scope TEXT NOT NULL CHECK(scope IN ('common','project')),
                 project_id TEXT REFERENCES dictionary_projects(id) ON DELETE RESTRICT,
                 revision INTEGER NOT NULL CHECK(revision>0), payload TEXT NOT NULL,
                 CHECK((scope='common' AND project_id IS NULL) OR (scope='project' AND project_id IS NOT NULL))
             );
             CREATE TABLE IF NOT EXISTS dictionary_bindings (
                 project_id TEXT NOT NULL REFERENCES dictionary_projects(id) ON DELETE RESTRICT,
                 dictionary_id TEXT NOT NULL REFERENCES terminology_dictionaries(id) ON DELETE RESTRICT,
                 PRIMARY KEY(project_id,dictionary_id)
             );
             CREATE TABLE IF NOT EXISTS dictionary_metadata (
                 id INTEGER PRIMARY KEY CHECK(id=1), seeds_initialized INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS dictionary_bundle_versions (
                 version INTEGER PRIMARY KEY CHECK(version>0)
             );
             CREATE TABLE IF NOT EXISTS dictionary_bundle_updates (
                 bundle_version INTEGER NOT NULL REFERENCES dictionary_bundle_versions(version),
                 dictionary_id TEXT NOT NULL, status TEXT NOT NULL, message TEXT NOT NULL,
                 PRIMARY KEY(bundle_version,dictionary_id)
             );
             CREATE TABLE IF NOT EXISTS session_dictionary_configs (
                 session_id TEXT PRIMARY KEY, created_ms INTEGER NOT NULL, payload TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS session_dictionary_configs_retention ON session_dictionary_configs(created_ms);
             PRAGMA user_version = 9;",
        )?;
        meetings::initialize_schema(&migration, version < 7)?;
        meeting_titles::initialize_schema(&migration)?;
        training::initialize_schema(&migration)?;
        proposals::initialize_schema(&migration)?;
        dictionaries::seed_dictionaries_once(&migration)?;
        migration.commit()?;
        let store = Self {
            connection,
            retention_days: Cell::new(7),
            last_retention_check_ms: Cell::new(0),
            migration_backup_path,
        };
        if catalog_only {
            return Ok(store);
        }
        store.connection.execute(
            "INSERT OR IGNORE INTO settings(id,payload) VALUES(1,?1)",
            [serde_json::to_string(&Settings::default())?],
        )?;
        // Seed once for a new database. An existing empty actions table is intentional.
        if !existing_actions {
            for action in default_actions() {
                store.connection.execute(
                    "INSERT INTO actions(id,payload) VALUES(?1,?2)",
                    params![action.id, serde_json::to_string(&action)?],
                )?;
            }
        }
        store.migrate_builtin_explain()?;
        store.migrate_chat_preferences()?;
        store.recover_chat_turns()?;
        store.recover_interrupted_meetings()?;
        store.recover_meeting_title_jobs()?;
        store.recover_interrupted_training_takes()?;
        let retention = store.get_settings()?.retention_days;
        store.retention_days.set(retention);
        store.purge_expired(retention)?;
        Ok(store)
    }

    fn migrate_builtin_explain(&self) -> Result<()> {
        let transaction = self.connection.unchecked_transaction()?;
        let existing: Option<String> = transaction
            .query_row(
                "SELECT payload FROM actions WHERE id='explain'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(payload) = existing {
            let legacy = serde_json::to_value(legacy_explain_action())?;
            // Match every persisted field, including rejecting unknown extra metadata.
            if serde_json::from_str::<serde_json::Value>(&payload).is_ok_and(|mut value| {
                if let Some(fields) = value.as_object_mut() {
                    fields.entry("model").or_insert(serde_json::Value::Null);
                }
                value == legacy
            }) {
                transaction.execute(
                    "UPDATE actions SET payload=?1 WHERE id='explain' AND payload=?2",
                    params![serde_json::to_string(&explain_action())?, payload],
                )?;
            }
        }
        transaction.commit()?;
        Ok(())
    }

    /// Returns validated settings with malformed display fields and language normalized.
    ///
    /// Invalid display fields receive their individual defaults in memory. A stored
    /// language outside `ru`, `en`, `multi` falls back to `ru`, allowing startup recovery.
    /// Loading never rewrites the stored payload or changes unrelated preferences/consent.
    pub fn get_settings(&self) -> Result<Settings> {
        let json: String =
            self.connection
                .query_row("SELECT payload FROM settings WHERE id=1", [], |row| {
                    row.get(0)
                })?;
        settings_from_stored_value(serde_json::from_str(&json)?)
    }

    /// Changes only the main window scale, preserving all other stored preferences.
    pub fn set_main_zoom(&self, percent: u32) -> Result<Settings> {
        validate_zoom(percent)?;
        self.update_setting("mainZoomPercent", serde_json::to_value(percent)?)
    }

    /// Changes only the application theme, preserving consent and unrelated settings.
    pub fn set_theme(&self, theme: Theme) -> Result<Settings> {
        self.update_setting("theme", serde_json::to_value(theme)?)
    }

    fn update_setting(&self, field: &str, setting: serde_json::Value) -> Result<Settings> {
        let transaction = self.connection.unchecked_transaction()?;
        let json: String =
            transaction.query_row("SELECT payload FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })?;
        let mut value: serde_json::Value = serde_json::from_str(&json)?;
        let fields = value
            .as_object_mut()
            .ok_or_else(|| CoreError::Validation("stored settings must be an object".to_owned()))?;
        fields.insert(field.to_owned(), setting);
        let settings = settings_from_stored_value(value.clone())?;
        transaction.execute(
            "UPDATE settings SET payload=?1 WHERE id=1",
            [serde_json::to_string(&value)?],
        )?;
        transaction.commit()?;
        Ok(settings)
    }

    /// Saves validated settings and immediately enforces their retention policy.
    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        settings.validate()?;
        let now = Utc::now().timestamp_millis();
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute("INSERT INTO settings(id,payload) VALUES(1,?1) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", [serde_json::to_string(settings)?])?;
        purge_rows(&transaction, settings.retention_days, now)?;
        transaction.commit()?;
        self.retention_days.set(settings.retention_days);
        self.last_retention_check_ms.set(now);
        Ok(())
    }

    /// Returns editable actions in creation order, including defaults on a fresh store.
    pub fn list_actions(&self) -> Result<Vec<AgentAction>> {
        let mut statement = self
            .connection
            .prepare("SELECT payload FROM actions ORDER BY rowid")?;
        let json_rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut actions = Vec::new();
        for json in json_rows {
            let action: AgentAction = serde_json::from_str(&json?)?;
            action.validate()?;
            actions.push(action);
        }
        Ok(actions)
    }

    /// Creates or replaces an action after template/timeout validation.
    pub fn save_action(&self, action: &AgentAction) -> Result<()> {
        action.validate()?;
        let count: usize = self.connection.query_row(
            "SELECT COUNT(*) FROM actions WHERE id<>?1",
            [&action.id],
            |row| row.get(0),
        )?;
        require(count < 100, "action history is limited to 100 actions")?;
        self.connection.execute("INSERT INTO actions(id,payload) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload", params![action.id, serde_json::to_string(action)?])?;
        Ok(())
    }

    /// Deletes an action by stable ID; embedded chat actions remain unaffected.
    /// Empty action collections persist across reopening without automatic reseeding.
    pub fn delete_action(&self, id: &str) -> Result<bool> {
        identifier(id, "action id")?;
        Ok(self
            .connection
            .execute("DELETE FROM actions WHERE id=?1", [id])?
            > 0)
    }

    /// Persists a final transcript row; newer final revisions replace older ones.
    ///
    /// Partial/stable rows are deliberately never persisted. Identity metadata is immutable.
    pub fn save_final(&self, segment: &TranscriptSegment) -> Result<()> {
        segment.validate()?;
        require(
            segment.state == TranscriptState::Final,
            "only final transcript segments may be persisted",
        )?;
        let previous_json: Option<String> = self
            .connection
            .query_row(
                "SELECT payload FROM segments WHERE id=?1",
                [&segment.id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(json) = previous_json {
            let old: TranscriptSegment = serde_json::from_str(&json)?;
            require(
                old.session_id == segment.session_id
                    && old.source_id == segment.source_id
                    && old.source_type == segment.source_type
                    && old.start_ms == segment.start_ms,
                "persisted segment identity metadata cannot change",
            )?;
            if old.edited {
                return Ok(());
            }
            if segment.revision <= old.revision {
                return Ok(());
            }
        }
        require(
            !segment.edited,
            "manual overrides must use the dedicated correction API",
        )?;
        let now = Utc::now();
        let retention_due = self.retention_due(now.timestamp_millis());
        let transaction = self.connection.unchecked_transaction()?;
        if retention_due {
            purge_rows_batch(
                &transaction,
                self.retention_days.get(),
                now.timestamp_millis(),
            )?;
        }
        ensure_session(&transaction, &segment.session_id, now)?;
        meetings::record_provider(&transaction, segment, now.timestamp_millis())?;
        transaction.execute(
            "INSERT INTO segments(id,session_id,start_ms,source_id,revision,created_ms,payload) VALUES(?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,payload=excluded.payload WHERE segments.revision<excluded.revision",
            params![segment.id, segment.session_id, segment.start_ms as i64, segment.source_id, segment.revision as i64, now.timestamp_millis(), serde_json::to_string(segment)?],
        )?;
        transaction.execute("DELETE FROM segments WHERE session_id=?1 AND id IN (SELECT id FROM segments WHERE session_id=?1 ORDER BY start_ms DESC,rowid DESC LIMIT -1 OFFSET ?2)", params![segment.session_id, MAX_SEGMENTS as i64])?;
        bound_sessions(&transaction)?;
        transaction.commit()?;
        if retention_due {
            self.last_retention_check_ms.set(now.timestamp_millis());
        }
        Ok(())
    }

    /// Persists up to 256 canonical final rows in one all-or-nothing transaction.
    ///
    /// Use with `PreparedTranscriptPatch::final_upserts` before committing live state.
    /// Unlike the single-row compatibility API, a different manual/newer persisted
    /// row is an error rather than a silent skip: hydrate its baseline and prepare again.
    /// Identical retries succeed. Partial carries and new manual overrides are rejected.
    pub fn save_finals(&self, segments: &[TranscriptSegment]) -> Result<()> {
        require(segments.len() <= 256, "final batch exceeds 256 rows")?;
        if segments.is_empty() {
            return Ok(());
        }
        let mut ids = BTreeSet::new();
        for segment in segments {
            segment.validate()?;
            require(
                segment.state == TranscriptState::Final,
                "only final transcript segments may be persisted",
            )?;
            require(
                ids.insert(segment.id.as_str()),
                "final batch contains duplicate IDs",
            )?;
        }
        let now = Utc::now();
        let retention_due = self.retention_due(now.timestamp_millis());
        let transaction = self.connection.unchecked_transaction()?;
        let mut accepted = Vec::new();
        for segment in segments {
            let json: Option<String> = transaction
                .query_row(
                    "SELECT payload FROM segments WHERE id=?1",
                    [&segment.id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(json) = json {
                let previous: TranscriptSegment = serde_json::from_str(&json)?;
                previous.validate()?;
                require(
                    previous.session_id == segment.session_id
                        && previous.source_id == segment.source_id
                        && previous.source_type == segment.source_type
                        && previous.start_ms == segment.start_ms,
                    "persisted segment identity metadata cannot change",
                )?;
                if previous == *segment {
                    continue;
                }
                require(
                    !previous.edited && segment.revision > previous.revision,
                    "persisted final baseline changed; hydrate it and prepare the patch again",
                )?;
            }
            require(
                !segment.edited,
                "manual overrides must use the dedicated correction API",
            )?;
            accepted.push(segment);
        }
        if accepted.is_empty() {
            transaction.commit()?;
            return Ok(());
        }
        if retention_due {
            purge_rows_batch(
                &transaction,
                self.retention_days.get(),
                now.timestamp_millis(),
            )?;
        }
        let mut sessions = BTreeSet::new();
        for segment in accepted {
            ensure_session(&transaction, &segment.session_id, now)?;
            meetings::record_provider(&transaction, segment, now.timestamp_millis())?;
            let changed = transaction.execute(
                "INSERT INTO segments(id,session_id,start_ms,source_id,revision,created_ms,payload) VALUES(?1,?2,?3,?4,?5,?6,?7)
                 ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,payload=excluded.payload WHERE segments.revision<excluded.revision",
                params![segment.id, segment.session_id, segment.start_ms as i64, segment.source_id, segment.revision as i64, now.timestamp_millis(), serde_json::to_string(segment)?],
            )?;
            require(
                changed == 1,
                "final batch write was not applied; leave the prepared patch uncommitted",
            )?;
            sessions.insert(segment.session_id.as_str());
        }
        for session in sessions {
            transaction.execute("DELETE FROM segments WHERE session_id=?1 AND id IN (SELECT id FROM segments WHERE session_id=?1 ORDER BY start_ms DESC,rowid DESC LIMIT -1 OFFSET ?2)", params![session, MAX_SEGMENTS as i64])?;
        }
        bound_sessions(&transaction)?;
        transaction.commit()?;
        if retention_due {
            self.last_retention_check_ms.set(now.timestamp_millis());
        }
        Ok(())
    }

    /// Loads a persisted final row only when both its session and stable ID match.
    /// Legacy JSON defaults missing manual fields to unedited provider text.
    pub fn get_final_segment(
        &self,
        session_id: &str,
        id: &str,
    ) -> Result<Option<TranscriptSegment>> {
        identifier(session_id, "session id")?;
        identifier(id, "segment id")?;
        let json: Option<String> = self
            .connection
            .query_row(
                "SELECT payload FROM segments WHERE session_id=?1 AND id=?2",
                params![session_id, id],
                |row| row.get(0),
            )
            .optional()?;
        let segment = json
            .map(|json| serde_json::from_str::<TranscriptSegment>(&json))
            .transpose()?;
        if let Some(segment) = &segment {
            segment.validate()?;
            require(
                segment.state == TranscriptState::Final,
                "persisted segment is not final",
            )?;
            require(
                segment.session_id == session_id && segment.id == id,
                "persisted segment does not match its routed identity",
            )?;
        }
        Ok(segment)
    }

    /// Corrects one exact final revision atomically, preserving its raw provider text.
    /// Empty/stale/cross-session requests fail without modifying the stored row.
    pub fn edit_final_segment(
        &self,
        session_id: &str,
        id: &str,
        expected_revision: u64,
        text: &str,
    ) -> Result<TranscriptSegment> {
        self.persist_manual_revision(session_id, id, expected_revision, Some(text))
    }

    /// Restores the raw provider text of one exact final revision, removing its override.
    /// Restoring an already unedited matching revision is an idempotent no-op.
    pub fn restore_final_segment(
        &self,
        session_id: &str,
        id: &str,
        expected_revision: u64,
    ) -> Result<TranscriptSegment> {
        self.persist_manual_revision(session_id, id, expected_revision, None)
    }

    fn persist_manual_revision(
        &self,
        session_id: &str,
        id: &str,
        expected_revision: u64,
        text: Option<&str>,
    ) -> Result<TranscriptSegment> {
        identifier(session_id, "session id")?;
        identifier(id, "segment id")?;
        require(
            expected_revision > 0 && expected_revision <= i64::MAX as u64,
            "expected revision must be positive and fit SQLite",
        )?;
        let transaction = self.connection.unchecked_transaction()?;
        let json: Option<String> = transaction
            .query_row(
                "SELECT payload FROM segments WHERE session_id=?1 AND id=?2",
                params![session_id, id],
                |row| row.get(0),
            )
            .optional()?;
        let old: TranscriptSegment =
            serde_json::from_str(&json.ok_or_else(|| CoreError::UnknownSegment(id.to_owned()))?)?;
        require(
            old.session_id == session_id && old.id == id,
            "persisted segment does not match its routed identity",
        )?;
        let row = old.manual_revision(expected_revision, text)?;
        if row != old {
            meetings::record_manual(
                &transaction,
                &old,
                &row,
                text.is_none(),
                Utc::now().timestamp_millis(),
            )?;
            let changed = transaction.execute("UPDATE segments SET revision=?1,payload=?2 WHERE session_id=?3 AND id=?4 AND revision=?5", params![row.revision as i64, serde_json::to_string(&row)?, session_id, id, expected_revision as i64])?;
            require(
                changed == 1,
                "segment changed while saving correction; reload before editing",
            )?;
        }
        transaction.commit()?;
        Ok(row)
    }

    /// Returns up to `limit` most recent final rows in chronological display order.
    pub fn list_segments(&self, session_id: &str, limit: usize) -> Result<Vec<TranscriptSegment>> {
        identifier(session_id, "session id")?;
        require(
            (1..=MAX_SEGMENTS).contains(&limit),
            "history limit must be between 1 and 10000",
        )?;
        let mut statement = self.connection.prepare("SELECT payload FROM (SELECT payload,start_ms,source_id,id FROM segments WHERE session_id=?1 ORDER BY start_ms DESC,source_id DESC,id DESC LIMIT ?2) ORDER BY start_ms,source_id,id")?;
        let json_rows = statement.query_map(params![session_id, limit as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut segments = Vec::new();
        for json in json_rows {
            let segment: TranscriptSegment = serde_json::from_str(&json?)?;
            segment.validate()?;
            segments.push(segment);
        }
        Ok(segments)
    }

    /// Returns retained sessions, most recently created first.
    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let mut statement = self.connection.prepare("SELECT sessions.id,sessions.created_at,COUNT(segments.id),session_asr_configs.backend,session_asr_configs.model,session_asr_configs.language FROM sessions LEFT JOIN segments ON segments.session_id=sessions.id LEFT JOIN session_asr_configs ON session_asr_configs.session_id=sessions.id GROUP BY sessions.id ORDER BY sessions.created_ms DESC,sessions.rowid DESC")?;
        let rows = statement.query_map([], |row| {
            let backend: Option<String> = row.get(3)?;
            let model: Option<String> = row.get(4)?;
            let language: Option<String> = row.get(5)?;
            Ok(SessionInfo {
                id: row.get(0)?,
                created_at: row.get(1)?,
                segment_count: row.get(2)?,
                asr: backend
                    .zip(model)
                    .zip(language)
                    .map(|((backend, model), language)| SessionAsrConfig {
                        backend,
                        model,
                        language,
                    }),
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Saves the effective ASR selection once for a capture; exact retries are safe.
    /// Runtime paths and credentials are deliberately excluded.
    pub fn save_session_asr_config(&self, session_id: &str, settings: &Settings) -> Result<()> {
        identifier(session_id, "session id")?;
        let config = SessionAsrConfig::from_settings(settings)?;
        let transaction = self.connection.unchecked_transaction()?;
        let previous: Option<(String, String, String)> = transaction
            .query_row(
                "SELECT backend,model,language FROM session_asr_configs WHERE session_id=?1",
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((backend, model, language)) = previous {
            require(
                backend == config.backend && model == config.model && language == config.language,
                "session ASR selection is immutable",
            )?;
        } else {
            transaction.execute(
                "INSERT INTO session_asr_configs(session_id,created_ms,backend,model,language) VALUES(?1,?2,?3,?4,?5)",
                params![session_id, Utc::now().timestamp_millis(), config.backend, config.model, config.language],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Returns the immutable engine/model recorded for a capture, if available.
    pub fn get_session_asr_config(&self, session_id: &str) -> Result<Option<SessionAsrConfig>> {
        identifier(session_id, "session id")?;
        Ok(self
            .connection
            .query_row(
                "SELECT backend,model,language FROM session_asr_configs WHERE session_id=?1",
                [session_id],
                |row| {
                    Ok(SessionAsrConfig {
                        backend: row.get(0)?,
                        model: row.get(1)?,
                        language: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Persists a frozen snapshot. Identical retries succeed; replacement is rejected.
    pub fn save_snapshot(&self, snapshot: &SelectionSnapshot) -> Result<()> {
        snapshot.validate()?;
        if let Some(existing) = self.get_snapshot(&snapshot.id)? {
            return if existing == *snapshot {
                Ok(())
            } else {
                Err(CoreError::SnapshotExists(snapshot.id.clone()))
            };
        }
        let created_at = DateTime::parse_from_rfc3339(&snapshot.created_at)
            .map_err(|_| CoreError::Validation("snapshot createdAt must be RFC3339".to_owned()))?
            .with_timezone(&Utc);
        let now = Utc::now().timestamp_millis();
        let retention_due = self.retention_due(now);
        let transaction = self.connection.unchecked_transaction()?;
        if retention_due {
            purge_rows_batch(&transaction, self.retention_days.get(), now)?;
        }
        ensure_session(&transaction, &snapshot.session_id, created_at)?;
        transaction.execute(
            "INSERT INTO snapshots(id,session_id,created_ms,payload) VALUES(?1,?2,?3,?4)",
            params![
                snapshot.id,
                snapshot.session_id,
                created_at.timestamp_millis(),
                serde_json::to_string(snapshot)?
            ],
        )?;
        transaction.execute("DELETE FROM snapshots WHERE session_id=?1 AND id IN (SELECT id FROM snapshots WHERE session_id=?1 ORDER BY created_ms DESC,rowid DESC LIMIT -1 OFFSET ?2)", params![snapshot.session_id, MAX_SNAPSHOTS as i64])?;
        bound_sessions(&transaction)?;
        transaction.commit()?;
        if retention_due {
            self.last_retention_check_ms.set(now);
        }
        Ok(())
    }

    /// Loads a frozen snapshot by ID, or returns `None` after deletion/expiry.
    pub fn get_snapshot(&self, id: &str) -> Result<Option<SelectionSnapshot>> {
        identifier(id, "snapshot id")?;
        let json: Option<String> = self
            .connection
            .query_row("SELECT payload FROM snapshots WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        let snapshot: Option<SelectionSnapshot> =
            json.map(|json| serde_json::from_str(&json)).transpose()?;
        if let Some(snapshot) = &snapshot {
            snapshot.validate()?;
        }
        Ok(snapshot)
    }

    /// Deletes a session and all its transcript/snapshot records atomically.
    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        identifier(session_id, "session id")?;
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute("DELETE FROM sessions WHERE id=?1", [session_id])?;
        transaction.execute(
            "DELETE FROM session_dictionary_configs WHERE session_id=?1",
            [session_id],
        )?;
        transaction.execute(
            "DELETE FROM session_asr_configs WHERE session_id=?1",
            [session_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Purges expired rows using the current UTC clock. Returns removed row count.
    pub fn purge_expired(&self, retention_days: u32) -> Result<usize> {
        self.purge_expired_at(retention_days, Utc::now().timestamp_millis())
    }

    /// Purges expired rows against an explicit UTC Unix-millisecond clock.
    ///
    /// The injected clock makes retention checks deterministic without sleeps.
    pub fn purge_expired_at(&self, retention_days: u32, now_unix_ms: i64) -> Result<usize> {
        require(
            (1..=365).contains(&retention_days),
            "retention must be between 1 and 365 days",
        )?;
        let transaction = self.connection.unchecked_transaction()?;
        let deleted = purge_rows(&transaction, retention_days, now_unix_ms)?;
        transaction.commit()?;
        self.last_retention_check_ms.set(now_unix_ms);
        Ok(deleted)
    }

    fn retention_due(&self, now_unix_ms: i64) -> bool {
        let previous = self.last_retention_check_ms.get();
        now_unix_ms < previous || now_unix_ms.saturating_sub(previous) >= RETENTION_INTERVAL_MS
    }
}

fn settings_from_stored_value(mut value: serde_json::Value) -> Result<Settings> {
    if let Some(fields) = value.as_object_mut() {
        let appearance =
            TranscriptAppearance::from_stored_value(fields.get("transcriptAppearance"));
        let theme = if fields.get("theme").and_then(serde_json::Value::as_str) == Some("dark") {
            Theme::Dark
        } else {
            Theme::Light
        };
        let zoom = stored_zoom(fields.get("mainZoomPercent"));
        let language = match fields.get("language").and_then(serde_json::Value::as_str) {
            Some("ru") => "ru",
            Some("en") => "en",
            Some("multi") => "multi",
            _ => "ru",
        };
        fields.insert("language".to_owned(), serde_json::to_value(language)?);
        fields.insert(
            "transcriptAppearance".to_owned(),
            serde_json::to_value(appearance)?,
        );
        fields.insert("theme".to_owned(), serde_json::to_value(theme)?);
        fields.insert("mainZoomPercent".to_owned(), serde_json::to_value(zoom)?);
    }
    let settings: Settings = serde_json::from_value(value)?;
    settings.validate()?;
    Ok(settings)
}

fn purge_rows_batch(
    transaction: &Transaction<'_>,
    retention_days: u32,
    now_unix_ms: i64,
) -> Result<()> {
    let cutoff = now_unix_ms.saturating_sub(i64::from(retention_days) * DAY_MS);
    transaction.execute("DELETE FROM segments WHERE id IN (SELECT id FROM segments WHERE created_ms<?1 ORDER BY created_ms LIMIT ?2)", params![cutoff, RETENTION_BATCH_ROWS as i64])?;
    transaction.execute("DELETE FROM snapshots WHERE id IN (SELECT id FROM snapshots WHERE created_ms<?1 ORDER BY created_ms LIMIT ?2)", params![cutoff, RETENTION_BATCH_ROWS as i64])?;
    transaction.execute("DELETE FROM session_dictionary_configs WHERE session_id IN (SELECT session_id FROM session_dictionary_configs WHERE created_ms<?1 ORDER BY created_ms LIMIT ?2)", params![cutoff, RETENTION_BATCH_ROWS as i64])?;
    transaction.execute("DELETE FROM session_asr_configs WHERE session_id IN (SELECT session_id FROM session_asr_configs WHERE created_ms<?1 AND session_id NOT IN (SELECT id FROM sessions) ORDER BY created_ms LIMIT ?2)", params![cutoff, RETENTION_BATCH_ROWS as i64])?;
    transaction.execute("DELETE FROM sessions WHERE NOT EXISTS(SELECT 1 FROM segments WHERE segments.session_id=sessions.id) AND NOT EXISTS(SELECT 1 FROM snapshots WHERE snapshots.session_id=sessions.id)", [])?;
    Ok(())
}

fn ensure_session(
    transaction: &Transaction<'_>,
    session_id: &str,
    time: DateTime<Utc>,
) -> Result<()> {
    transaction.execute(
        "INSERT OR IGNORE INTO sessions(id,created_at,created_ms) VALUES(?1,?2,?3)",
        params![session_id, time.to_rfc3339(), time.timestamp_millis()],
    )?;
    Ok(())
}

fn bound_sessions(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute("DELETE FROM sessions WHERE id IN (SELECT id FROM sessions ORDER BY created_ms DESC,rowid DESC LIMIT -1 OFFSET ?1)", [MAX_SESSIONS as i64])?;
    Ok(())
}

fn purge_rows(
    transaction: &Transaction<'_>,
    retention_days: u32,
    now_unix_ms: i64,
) -> Result<usize> {
    let cutoff = now_unix_ms.saturating_sub(i64::from(retention_days) * DAY_MS);
    let deleted_segments =
        transaction.execute("DELETE FROM segments WHERE created_ms<?1", [cutoff])?;
    let deleted_snapshots =
        transaction.execute("DELETE FROM snapshots WHERE created_ms<?1", [cutoff])?;
    transaction.execute(
        "DELETE FROM session_dictionary_configs WHERE created_ms<?1",
        [cutoff],
    )?;
    transaction.execute(
        "DELETE FROM session_asr_configs WHERE created_ms<?1 AND session_id NOT IN (SELECT id FROM sessions)",
        [cutoff],
    )?;
    transaction.execute("DELETE FROM sessions WHERE NOT EXISTS(SELECT 1 FROM segments WHERE segments.session_id=sessions.id) AND NOT EXISTS(SELECT 1 FROM snapshots WHERE snapshots.session_id=sessions.id)", [])?;
    Ok(deleted_segments + deleted_snapshots)
}
