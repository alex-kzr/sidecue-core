use std::path::{Path, PathBuf};

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use uuid::Uuid;

use super::{Store, MAX_SESSIONS};
use crate::dictionaries::{
    bundled_v2_dictionaries, bundled_v3_dictionaries, bundled_v4_dictionaries,
    bundled_v5_dictionaries, bundled_v6_dictionaries, parse_dictionary_json, plain_text,
    previous_bundled_dictionaries, stable_identifier, MAX_DICTIONARIES,
};
use crate::error::require;
use crate::{
    assemble_dictionary_config, default_dictionaries, CoreError, Dictionary,
    DictionaryImportPreview, DictionaryProject, DictionaryScope, EffectiveDictionaryConfig, Result,
};

pub(super) fn backup_before_migration(
    connection: &Connection,
    path: &Path,
    label: &str,
) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .ok_or_else(|| CoreError::Validation("database path has no filename".into()))?;
    let mut backup_name = file_name.to_os_string();
    backup_name.push(format!(".pre-{label}-{}.sqlite", Uuid::new_v4()));
    let backup = path.with_file_name(backup_name);
    // Reserve exclusively, so VACUUM INTO can only populate this task-owned empty
    // file and can never overwrite an existing user's backup, even under a race.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&backup)
        .map_err(|error| {
            CoreError::Validation(format!("cannot reserve local migration backup: {error}"))
        })?;
    let target = backup
        .to_str()
        .ok_or_else(|| CoreError::Validation("migration backup path must be valid UTF-8".into()))?;
    connection.execute("VACUUM INTO ?1", [target])?;
    Ok(backup)
}

const BUNDLE_VERSION: u32 = 7;

pub(super) fn needs_bundle_upgrade(connection: &Connection) -> Result<bool> {
    let ledger_exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='dictionary_bundle_versions')",
        [],
        |row| row.get(0),
    )?;
    if !ledger_exists {
        return Ok(true);
    }
    Ok(!bundle_applied(connection, BUNDLE_VERSION)?)
}

fn bundle_applied(connection: &Connection, version: u32) -> Result<bool> {
    Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM dictionary_bundle_versions WHERE version=?1)",
        [version],
        |row| row.get(0),
    )?)
}

pub(super) fn seed_dictionaries_once(transaction: &Transaction<'_>) -> Result<()> {
    if bundle_applied(transaction, BUNDLE_VERSION)? {
        return Ok(());
    }
    let initialized: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM dictionary_metadata WHERE id=1 AND seeds_initialized=1)",
        [],
        |row| row.get(0),
    )?;
    let v6 = bundled_v6_dictionaries()?;
    if initialized && !bundle_applied(transaction, 6)? {
        let v2 = bundled_v2_dictionaries()?;
        let v3 = bundled_v3_dictionaries()?;
        let v4 = bundled_v4_dictionaries()?;
        let v5 = bundled_v5_dictionaries()?;
        // Apply the historical v1 -> v2 step only on old seeded catalogs. Keeping its
        // candidate IDs stable avoids duplicate copies for users skipping a release.
        if !bundle_applied(transaction, 2)?
            && !bundle_applied(transaction, 3)?
            && !bundle_applied(transaction, 4)?
            && !bundle_applied(transaction, 5)?
        {
            apply_bundle(transaction, 2, &v2, &previous_bundled_dictionaries()?, true)?;
        }
        if !bundle_applied(transaction, 3)?
            && !bundle_applied(transaction, 4)?
            && !bundle_applied(transaction, 5)?
        {
            apply_bundle(transaction, 3, &v3, &v2, initialized)?;
        }
        if !bundle_applied(transaction, 4)? && !bundle_applied(transaction, 5)? {
            apply_bundle(transaction, 4, &v4, &v3, initialized)?;
        }
        if !bundle_applied(transaction, 5)? {
            apply_bundle(transaction, 5, &v5, &v4, initialized)?;
        }
        apply_bundle(transaction, 6, &v6, &v5, true)?;
        bundle_notice(transaction, 6, "common.programming-languages.selection", "selection",
            "Названия языков перенесены из общих словарей IT в «Языки программирования: названия». Существующий выбор словарей сохранён. Подключите новый словарь отдельно, если нужны подсказки с названиями языков.")?;
    }
    apply_bundle(
        transaction,
        BUNDLE_VERSION,
        &default_dictionaries()?,
        &v6,
        initialized,
    )?;
    transaction.execute(
        "INSERT INTO dictionary_metadata(id,seeds_initialized) VALUES(1,1) ON CONFLICT(id) DO UPDATE SET seeds_initialized=1",
        [],
    )?;
    Ok(())
}

fn apply_bundle(
    transaction: &Transaction<'_>,
    version: u32,
    incoming: &[Dictionary],
    baselines: &[Dictionary],
    initialized: bool,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO dictionary_bundle_versions(version) VALUES(?1)",
        [version],
    )?;
    for incoming in incoming {
        require(
            incoming.scope == DictionaryScope::Common,
            "bundled dictionaries must be common",
        )?;
        let baseline = baselines.iter().find(|baseline| baseline.id == incoming.id);
        // An unchanged shipped pack needs no update candidate or resurrection,
        // even if a user edited/deleted it. Fresh catalogs still receive it once.
        if initialized && baseline == Some(incoming) {
            continue;
        }
        update_bundled_dictionary(transaction, incoming, baseline, initialized, version)?;
    }
    Ok(())
}

fn update_bundled_dictionary(
    transaction: &Transaction<'_>,
    incoming: &Dictionary,
    baseline: Option<&Dictionary>,
    initialized: bool,
    version: u32,
) -> Result<()> {
    let previous: Option<String> = transaction
        .query_row(
            "SELECT payload FROM terminology_dictionaries WHERE id=?1",
            [&incoming.id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(previous) = previous else {
        if initialized && baseline.is_some() {
            return bundle_notice(
                transaction,
                version,
                &incoming.id,
                "deleted",
                &format!(
                    "{}: удалённый пользователем словарь не восстановлен.",
                    incoming.name
                ),
            );
        }
        return insert_bundled_dictionary(transaction, version, incoming, &incoming.id, "added");
    };
    // Compare the full validated document, so changes to disabled terms, metadata,
    // order or revision are all preserved. Invalid user content is also left intact.
    let previous = parse_dictionary_json(&previous).ok();
    if previous.as_ref() == Some(incoming) {
        return Ok(());
    }
    if baseline.is_some_and(|baseline| previous.as_ref() == Some(baseline)) {
        transaction.execute(
            "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
            params![
                incoming.id,
                incoming.revision,
                serde_json::to_string(incoming)?
            ],
        )?;
        return bundle_notice(
            transaction,
            version,
            &incoming.id,
            "updated",
            &format!(
                "{}: встроенный словарь обновлён до редакции {}. Выбор сохранён.",
                incoming.name, incoming.revision
            ),
        );
    }
    if baseline.is_some() {
        let mut candidate = incoming.clone();
        candidate.id = format!("{}.bundle-v{version}", incoming.id);
        candidate.name = format!("{} (обновление набора)", incoming.name);
        // The candidate remains disconnected and never replaces a colliding user ID.
        return insert_bundled_dictionary(
            transaction,
            version,
            &candidate,
            &incoming.id,
            "preserved",
        );
    }
    bundle_notice(
        transaction,
        version,
        &incoming.id,
        "collision",
        &format!(
            "{}: существующий словарь с этим ID сохранён; встроенный набор не заменил его.",
            incoming.name
        ),
    )
}

fn insert_bundled_dictionary(
    transaction: &Transaction<'_>,
    version: u32,
    incoming: &Dictionary,
    notice_id: &str,
    status: &str,
) -> Result<()> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM terminology_dictionaries WHERE id=?1)",
        [&incoming.id],
        |row| row.get(0),
    )?;
    if exists {
        return bundle_notice(
            transaction,
            version,
            notice_id,
            "collision",
            &format!("{}: пользовательские данные сохранены; ID обновления уже занят, замена не выполнена.", incoming.name),
        );
    }
    let count: usize =
        transaction.query_row("SELECT COUNT(*) FROM terminology_dictionaries", [], |row| {
            row.get(0)
        })?;
    if count >= MAX_DICTIONARIES {
        return bundle_notice(
            transaction,
            version,
            notice_id,
            "capacity",
            &format!("{}: обновление не добавлено — каталог содержит 128 словарей. Пользовательские данные сохранены; набор можно импортировать вручную после освобождения места.", incoming.name),
        );
    }
    transaction.execute(
        "INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,?2,?3)",
        params![incoming.id, incoming.revision, serde_json::to_string(incoming)?],
    )?;
    let message = if status == "preserved" {
        format!("{notice_id}: пользовательские правки сохранены. Доступен отдельный словарь «{}», отключённый по умолчанию.", incoming.name)
    } else {
        format!(
            "{}: добавлен встроенный словарь, отключённый по умолчанию.",
            incoming.name
        )
    };
    bundle_notice(transaction, version, notice_id, status, &message)
}

fn bundle_notice(
    transaction: &Transaction<'_>,
    version: u32,
    id: &str,
    status: &str,
    message: &str,
) -> Result<()> {
    transaction.execute(
        "INSERT INTO dictionary_bundle_updates(bundle_version,dictionary_id,status,message) VALUES(?1,?2,?3,?4)",
        params![version, id, status, message],
    )?;
    Ok(())
}

impl Store {
    /// Returns persistent notices from the finite bundled dictionary upgrade.
    /// User edits and deletions remain preserved on every subsequent catalog open.
    pub fn dictionary_bundle_updates(&self) -> Result<Vec<String>> {
        let mut statement = self.connection.prepare(
            "SELECT message FROM dictionary_bundle_updates ORDER BY bundle_version,dictionary_id",
        )?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Returns a stable local profile identity persisted once in this existing database.
    /// Renaming or moving the profile database preserves dictionary ownership/bindings.
    /// Catalog-only connections never call this method implicitly.
    pub fn dictionary_profile(&self, name: &str) -> Result<DictionaryProject> {
        plain_text(name, "profile name", 160)?;
        let transaction = immediate(&self.connection)?;
        let existing: Option<String> = transaction
            .query_row(
                "SELECT id FROM dictionary_local_profile WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let id = existing.unwrap_or_else(|| format!("profile:{}", Uuid::new_v4()));
        transaction.execute(
            "INSERT OR IGNORE INTO dictionary_local_profile(singleton,id) VALUES(1,?1)",
            [&id],
        )?;
        register_project(&transaction, &id, name)?;
        transaction.commit()?;
        Ok(DictionaryProject {
            id,
            name: name.into(),
        })
    }

    /// Registers metadata for an existing launched profile in the selected catalog.
    /// This does not create or modify a profile database or recognition settings.
    pub fn register_dictionary_project(&self, id: &str, name: &str) -> Result<DictionaryProject> {
        stable_identifier(id, "dictionary project id")?;
        plain_text(name, "profile name", 160)?;
        let transaction = immediate(&self.connection)?;
        register_project(&transaction, id, name)?;
        transaction.commit()?;
        Ok(DictionaryProject {
            id: id.into(),
            name: name.into(),
        })
    }

    /// Returns common dictionaries and dictionaries belonging to this existing profile.
    pub fn list_dictionaries(&self, project_id: &str) -> Result<Vec<Dictionary>> {
        known_project(&self.connection, project_id)?;
        read_dictionaries(&self.connection, project_id)
    }

    /// Returns one accessible dictionary without exposing another profile's own terms.
    pub fn get_dictionary(&self, project_id: &str, id: &str) -> Result<Option<Dictionary>> {
        known_project(&self.connection, project_id)?;
        stable_identifier(id, "dictionary id")?;
        let dictionary = read_dictionary(&self.connection, id)?;
        if let Some(dictionary) = &dictionary {
            accessible_dictionary(project_id, dictionary)?;
        }
        Ok(dictionary)
    }

    /// Returns all existing profiles connected to a dictionary, including other profiles.
    pub fn dictionary_dependencies(&self, id: &str) -> Result<Vec<DictionaryProject>> {
        stable_identifier(id, "dictionary id")?;
        dependencies(&self.connection, id)
    }

    /// Lists connected dictionary IDs in stable order; repeated connections are absent.
    pub fn list_dictionary_bindings(&self, project_id: &str) -> Result<Vec<String>> {
        known_project(&self.connection, project_id)?;
        read_bindings(&self.connection, project_id)
    }

    /// Atomically replaces this existing profile's connected dictionary IDs.
    /// Unknown references or another profile's dictionaries leave prior bindings intact.
    /// Connection is explicit: new and bundled dictionaries start disconnected.
    pub fn set_dictionary_bindings(&self, project_id: &str, ids: &[String]) -> Result<()> {
        self.write_bindings(project_id, ids, None)
    }

    /// A shared catalog may change while the replacement streams are connecting.
    pub fn set_live_dictionary_bindings(
        &self,
        project_id: &str,
        ids: &[String],
        expected: &EffectiveDictionaryConfig,
    ) -> Result<()> {
        self.write_bindings(project_id, ids, Some(expected))
    }

    fn write_bindings(
        &self,
        project_id: &str,
        ids: &[String],
        expected: Option<&EffectiveDictionaryConfig>,
    ) -> Result<()> {
        require(
            ids.len() <= MAX_DICTIONARIES,
            "profile supports at most 128 connected dictionaries",
        )?;
        let transaction = immediate(&self.connection)?;
        known_project(&transaction, project_id)?;
        let mut unique = std::collections::BTreeSet::new();
        for id in ids {
            stable_identifier(id, "dictionary id")?;
            let dictionary = read_dictionary(&transaction, id)?
                .ok_or_else(|| CoreError::Validation(format!("dictionary does not exist: {id}")))?;
            accessible_dictionary(project_id, &dictionary)?;
            unique.insert(id);
        }
        transaction.execute(
            "DELETE FROM dictionary_bindings WHERE project_id=?1",
            [project_id],
        )?;
        for id in unique {
            transaction.execute(
                "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
                params![project_id, id],
            )?;
        }
        if let Some(expected) = expected {
            let rows = connected_dictionaries(&transaction, project_id)?;
            let actual = assemble_dictionary_config(project_id, &rows)?;
            require(
                actual.errors.is_empty() && &actual == expected,
                "Словари изменились. Обновите список и повторите выбор.",
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Creates revision one, or updates exactly the expected current revision.
    /// The editor's `dictionary.revision` must match `expected_revision` for an update.
    /// Scope and ownership are immutable; changes apply to subsequent capture sessions.
    pub fn save_dictionary(
        &self,
        project_id: &str,
        dictionary: &Dictionary,
        expected_revision: Option<u32>,
    ) -> Result<Dictionary> {
        dictionary.validate()?;
        let transaction = immediate(&self.connection)?;
        known_project(&transaction, project_id)?;
        accessible_dictionary(project_id, dictionary)?;
        if let Some(expected) = expected_revision {
            require(
                dictionary.revision == expected,
                "dictionary editor revision must equal expectedRevision",
            )?;
        }
        let saved = write_dictionary(&transaction, dictionary, expected_revision, false)?;
        transaction.commit()?;
        Ok(saved)
    }

    /// Deletes an accessible revision only after every dependent profile disconnects it.
    /// Stale revisions and connected profiles leave the dictionary unchanged.
    pub fn delete_dictionary(
        &self,
        project_id: &str,
        id: &str,
        expected_revision: u32,
    ) -> Result<bool> {
        let transaction = immediate(&self.connection)?;
        known_project(&transaction, project_id)?;
        stable_identifier(id, "dictionary id")?;
        let Some(dictionary) = read_dictionary(&transaction, id)? else {
            return Ok(false);
        };
        accessible_dictionary(project_id, &dictionary)?;
        compare_revision(&dictionary, expected_revision)?;
        let attached = dependencies(&transaction, id)?;
        require(
            attached.is_empty(),
            &format!(
                "dictionary is connected to {} profile(s); disconnect it before deletion",
                attached.len()
            ),
        )?;
        let deleted = transaction.execute(
            "DELETE FROM terminology_dictionaries WHERE id=?1 AND revision=?2",
            params![id, expected_revision],
        )? > 0;
        transaction.commit()?;
        Ok(deleted)
    }

    /// Exports one accessible dictionary as stable, pretty-printed UTF-8 JSON.
    pub fn export_dictionary(&self, project_id: &str, id: &str) -> Result<String> {
        let dictionary = self
            .get_dictionary(project_id, id)?
            .ok_or_else(|| CoreError::Validation(format!("dictionary does not exist: {id}")))?;
        Ok(format!("{}\n", serde_json::to_string_pretty(&dictionary)?))
    }

    /// Parses and validates an import without mutating dictionaries or bindings.
    /// Existing identity collisions require a separate explicit CAS replacement.
    pub fn preview_dictionary_import(
        &self,
        project_id: &str,
        json: &str,
    ) -> Result<DictionaryImportPreview> {
        let transaction = self.connection.unchecked_transaction()?;
        known_project(&transaction, project_id)?;
        let preview = preview_import(&transaction, project_id, json)?;
        transaction.commit()?;
        Ok(preview)
    }

    /// Atomically imports a validated candidate, rechecking conflicts and replacement CAS.
    /// `None` refuses any existing ID. An explicit expected revision replaces current
    /// content at its next local revision, independent of the file's origin revision.
    pub fn import_dictionary(
        &self,
        project_id: &str,
        json: &str,
        expected_revision: Option<u32>,
    ) -> Result<Dictionary> {
        let transaction = immediate(&self.connection)?;
        known_project(&transaction, project_id)?;
        let preview = preview_import(&transaction, project_id, json)?;
        require(
            preview.can_import,
            &preview
                .errors
                .iter()
                .chain(&preview.conflicts)
                .cloned()
                .collect::<Vec<_>>()
                .join("; "),
        )?;
        let dictionary = preview
            .dictionary
            .ok_or_else(|| CoreError::Validation("import has no validated dictionary".into()))?;
        let saved = write_dictionary(&transaction, &dictionary, expected_revision, true)?;
        transaction.commit()?;
        Ok(saved)
    }

    /// Freezes bindings and current dictionary rows from one consistent read transaction.
    /// Other processes may edit the shared catalog without mixing revisions in a receipt.
    pub fn effective_dictionary_config(
        &self,
        project_id: &str,
    ) -> Result<EffectiveDictionaryConfig> {
        let transaction = self.connection.unchecked_transaction()?;
        known_project(&transaction, project_id)?;
        let dictionaries = connected_dictionaries(&transaction, project_id)?;
        let effective = assemble_dictionary_config(project_id, &dictionaries)?;
        transaction.commit()?;
        Ok(effective)
    }

    /// Persists an immutable effective configuration in this session's main profile store.
    /// Exact retries are idempotent; a different configuration for the same ID is refused.
    /// Capture may start before a final transcript row creates an ordinary session record.
    pub fn save_session_dictionary_config(
        &self,
        session_id: &str,
        config: &EffectiveDictionaryConfig,
    ) -> Result<()> {
        stable_identifier(session_id, "session id")?;
        config.validate_manifest()?;
        let payload = serde_json::to_string(config)?;
        let transaction = immediate(&self.connection)?;
        let previous: Option<String> = transaction
            .query_row(
                "SELECT payload FROM session_dictionary_configs WHERE session_id=?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(previous) = previous {
            require(
                previous == payload,
                "session dictionary configuration is immutable",
            )?;
        } else {
            transaction.execute("INSERT INTO session_dictionary_configs(session_id,created_ms,payload) VALUES(?1,?2,?3)", params![session_id, Utc::now().timestamp_millis(), payload])?;
            transaction.execute("DELETE FROM session_dictionary_configs WHERE session_id IN (SELECT session_id FROM session_dictionary_configs ORDER BY created_ms DESC,rowid DESC LIMIT -1 OFFSET ?1)", [MAX_SESSIONS as i64])?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Loads the exact effective configuration recorded for a capture session.
    pub fn get_session_dictionary_config(
        &self,
        session_id: &str,
    ) -> Result<Option<EffectiveDictionaryConfig>> {
        stable_identifier(session_id, "session id")?;
        let payload: Option<String> = self
            .connection
            .query_row(
                "SELECT payload FROM session_dictionary_configs WHERE session_id=?1",
                [session_id],
                |row| row.get(0),
            )
            .optional()?;
        let config: Option<EffectiveDictionaryConfig> = payload
            .map(|payload| serde_json::from_str(&payload))
            .transpose()?;
        if let Some(config) = &config {
            config.validate_manifest()?;
        }
        Ok(config)
    }
}

fn immediate(connection: &Connection) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        connection,
        TransactionBehavior::Immediate,
    )?)
}

fn register_project(connection: &Connection, id: &str, name: &str) -> Result<()> {
    let count: usize = connection.query_row(
        "SELECT COUNT(*) FROM dictionary_projects WHERE id<>?1",
        [id],
        |row| row.get(0),
    )?;
    require(
        count < MAX_DICTIONARIES,
        "dictionary catalog supports at most 128 existing profiles",
    )?;
    connection.execute("INSERT INTO dictionary_projects(id,name) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET name=excluded.name", params![id, name])?;
    Ok(())
}

pub(super) fn known_project(connection: &Connection, project_id: &str) -> Result<()> {
    stable_identifier(project_id, "dictionary project id")?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM dictionary_projects WHERE id=?1)",
        [project_id],
        |row| row.get(0),
    )?;
    require(
        exists,
        "dictionary profile is not registered; open the existing profile first",
    )
}

pub(super) fn accessible_dictionary(project_id: &str, dictionary: &Dictionary) -> Result<()> {
    require(
        dictionary.scope == DictionaryScope::Common
            || dictionary.project_id.as_deref() == Some(project_id),
        "project dictionary belongs to another profile",
    )
}

pub(super) fn read_dictionary(connection: &Connection, id: &str) -> Result<Option<Dictionary>> {
    let json: Option<String> = connection
        .query_row(
            "SELECT payload FROM terminology_dictionaries WHERE id=?1",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    json.map(|json| parse_dictionary_json(&json)).transpose()
}

fn read_dictionaries(connection: &Connection, project_id: &str) -> Result<Vec<Dictionary>> {
    let mut statement = connection.prepare("SELECT payload FROM terminology_dictionaries WHERE scope='common' OR project_id=?1 ORDER BY id")?;
    let rows = statement.query_map([project_id], |row| row.get::<_, String>(0))?;
    rows.map(|row| parse_dictionary_json(&row?)).collect()
}

fn read_bindings(connection: &Connection, project_id: &str) -> Result<Vec<String>> {
    let mut statement = connection.prepare(
        "SELECT dictionary_id FROM dictionary_bindings WHERE project_id=?1 ORDER BY dictionary_id",
    )?;
    let rows = statement.query_map([project_id], |row| row.get(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

fn connected_dictionaries(connection: &Connection, project_id: &str) -> Result<Vec<Dictionary>> {
    let mut dictionaries = Vec::new();
    for id in read_bindings(connection, project_id)? {
        let dictionary = read_dictionary(connection, &id)?.ok_or_else(|| {
            CoreError::Validation(format!("connected dictionary was deleted: {id}"))
        })?;
        accessible_dictionary(project_id, &dictionary)?;
        dictionaries.push(dictionary);
    }
    Ok(dictionaries)
}

fn dependencies(connection: &Connection, id: &str) -> Result<Vec<DictionaryProject>> {
    let mut statement = connection.prepare("SELECT dictionary_projects.id,dictionary_projects.name FROM dictionary_projects JOIN dictionary_bindings ON dictionary_bindings.project_id=dictionary_projects.id WHERE dictionary_bindings.dictionary_id=?1 ORDER BY dictionary_projects.id")?;
    let rows = statement.query_map([id], |row| {
        Ok(DictionaryProject {
            id: row.get(0)?,
            name: row.get(1)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

fn compare_revision(dictionary: &Dictionary, expected: u32) -> Result<()> {
    if dictionary.revision != expected {
        return Err(CoreError::DictionaryRevisionConflict {
            dictionary_id: dictionary.id.clone(),
            expected,
            current: dictionary.revision,
        });
    }
    Ok(())
}

pub(super) fn write_dictionary(
    connection: &Connection,
    candidate: &Dictionary,
    expected: Option<u32>,
    preserve_import_revision: bool,
) -> Result<Dictionary> {
    let previous = read_dictionary(connection, &candidate.id)?;
    let mut saved = candidate.clone();
    match (previous, expected) {
        (Some(previous), Some(expected)) => {
            compare_revision(&previous, expected)?;
            require(
                previous.scope == candidate.scope && previous.project_id == candidate.project_id,
                "dictionary scope and ownership cannot change",
            )?;
            saved.revision = previous
                .revision
                .checked_add(1)
                .ok_or_else(|| CoreError::Validation("dictionary revision exhausted".into()))?;
        }
        (Some(_), None) => return Err(CoreError::Validation(
            "dictionary id already exists; choose explicit replacement using its current revision"
                .into(),
        )),
        (None, Some(_)) => {
            return Err(CoreError::Validation(
                "dictionary no longer exists; reload before editing or replacing".into(),
            ))
        }
        (None, None) => {
            let count: usize = connection.query_row(
                "SELECT COUNT(*) FROM terminology_dictionaries",
                [],
                |row| row.get(0),
            )?;
            require(
                count < MAX_DICTIONARIES,
                "catalog supports at most 128 dictionaries",
            )?;
            if !preserve_import_revision {
                saved.revision = 1;
            }
        }
    }
    let scope = match saved.scope {
        DictionaryScope::Common => "common",
        DictionaryScope::Project => "project",
    };
    connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,?2,?3,?4,?5) ON CONFLICT(id) DO UPDATE SET revision=excluded.revision,payload=excluded.payload", params![saved.id, scope, saved.project_id, saved.revision, serde_json::to_string(&saved)?])?;
    Ok(saved)
}

pub(super) fn preview_import(
    connection: &Connection,
    project_id: &str,
    json: &str,
) -> Result<DictionaryImportPreview> {
    let mut preview = DictionaryImportPreview {
        dictionary: None,
        existing_revision: None,
        can_import: false,
        errors: Vec::new(),
        conflicts: Vec::new(),
    };
    let candidate = match parse_dictionary_json(json) {
        Ok(candidate) => candidate,
        Err(error) => {
            preview.errors.push(error.to_string());
            return Ok(preview);
        }
    };
    if let Err(error) = accessible_dictionary(project_id, &candidate) {
        preview.errors.push(error.to_string());
    }
    let previous = read_dictionary(connection, &candidate.id)?;
    preview.existing_revision = previous.as_ref().map(|dictionary| dictionary.revision);
    if let Some(previous) = &previous {
        if previous.scope != candidate.scope || previous.project_id != candidate.project_id {
            preview
                .errors
                .push("dictionary scope and ownership cannot change during replacement".into());
        }
    }
    let mut projects = dependencies(connection, &candidate.id)?;
    if !projects.iter().any(|project| project.id == project_id) {
        projects.push(DictionaryProject {
            id: project_id.into(),
            name: String::new(),
        });
    }
    if preview.errors.is_empty() {
        for project in projects {
            let mut dictionaries = connected_dictionaries(connection, &project.id)?;
            dictionaries.retain(|dictionary| dictionary.id != candidate.id);
            dictionaries.push(candidate.clone());
            let config = assemble_dictionary_config(&project.id, &dictionaries)?;
            for conflict in config.errors {
                preview
                    .conflicts
                    .push(format!("profile {}: {conflict}", project.id));
            }
        }
    }
    preview.can_import = preview.errors.is_empty() && preview.conflicts.is_empty();
    preview.dictionary = Some(candidate);
    Ok(preview)
}
