#![expect(
    clippy::unwrap_used,
    reason = "Synthetic fixture setup and assertions fail immediately"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::{params, Connection};
use sidecue_core::{
    assemble_dictionary_config, default_actions, default_dictionaries, ChatMessageStatus,
    CoreError, Dictionary, DictionaryScope, DictionaryTerm, Settings, SourceType, Store,
    TranscriptAggregator, TranscriptHypothesis, TranscriptState,
};
use serde_json::json;

const A: &str = "profile:11111111-1111-4111-8111-111111111111";
const B: &str = "profile:22222222-2222-4222-8222-222222222222";

fn term(id: &str, canonical: &str, priority: i32) -> DictionaryTerm {
    DictionaryTerm {
        id: id.into(),
        canonical: canonical.into(),
        aliases: Vec::new(),
        description: None,
        enabled: true,
        priority,
    }
}

fn dictionary(id: &str, terms: Vec<DictionaryTerm>) -> Dictionary {
    Dictionary {
        schema_version: "1".into(),
        id: id.into(),
        name: id.into(),
        description: None,
        scope: DictionaryScope::Common,
        project_id: None,
        revision: 1,
        terms,
    }
}

fn setup() -> Store {
    let store = Store::in_memory().unwrap();
    store.register_dictionary_project(A, "Fixture A").unwrap();
    store.register_dictionary_project(B, "Fixture B").unwrap();
    store
}

fn archived_dictionaries(version: u32) -> Vec<Dictionary> {
    default_dictionaries()
        .unwrap()
        .into_iter()
        .filter_map(|current| {
            let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../dictionaries/baselines/v{version}"))
                .join(format!("{}.json", current.id));
            file.is_file().then(|| {
                serde_json::from_slice::<Dictionary>(&std::fs::read(file).unwrap()).unwrap()
            })
        })
        .collect()
}

struct DatabaseFixture {
    directory: PathBuf,
    path: PathBuf,
}

impl DatabaseFixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("sidecue-dictionaries-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("transcript.sqlite");
        Self { directory, path }
    }

    fn legacy(&self, version: u32, pending: bool) -> Vec<(String, String)> {
        {
            let store = Store::open(&self.path).unwrap();
            store
                .save_settings(&Settings {
                    language: "multi".into(),
                    retention_days: 365,
                    endpointing_ms: 800,
                    cloud_consent: true,
                    agent_consent: true,
                    ..Settings::default()
                })
                .unwrap();
            let mut aggregator = TranscriptAggregator::default();
            let row = aggregator
                .apply(TranscriptHypothesis {
                    kind: sidecue_core::HypothesisKind::Provider,
                    session_id: "fixture-session".into(),
                    source_id: "fixture-mic".into(),
                    source_type: SourceType::Microphone,
                    epoch: 0,
                    start_ms: 1_000,
                    end_ms: Some(2_000),
                    text: "Synthetic original Rust text".into(),
                    state: TranscriptState::Final,
                    confidence: None,
                    language: Some("ru".into()),
                })
                .unwrap()
                .unwrap();
            store.save_final(&row).unwrap();
            let edited = store
                .edit_final_segment(
                    &row.session_id,
                    &row.id,
                    row.revision,
                    "Synthetic manually edited Rust text",
                )
                .unwrap();
            let snapshot = aggregator
                .create_snapshot(&row.session_id, &row.text, std::slice::from_ref(&row.id), 0)
                .unwrap();
            store.save_snapshot(&snapshot).unwrap();
            let chat = store.create_chat(&snapshot, &default_actions()[0]).unwrap();
            store
                .begin_turn(&chat.id, "fixture-request", "Synthetic fixture question")
                .unwrap();
            if !pending {
                store
                    .append_chat_delta(&chat.id, "fixture-request", "Synthetic fixture answer")
                    .unwrap();
                store
                    .finish_chat_turn(
                        &chat.id,
                        "fixture-request",
                        ChatMessageStatus::Completed,
                        None,
                    )
                    .unwrap();
            }
            assert_eq!(edited.original_text.as_deref(), Some(row.text.as_str()));
        }
        let connection = Connection::open(&self.path).unwrap();
        let settings: String = connection
            .query_row("SELECT payload FROM settings", [], |row| row.get(0))
            .unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&settings).unwrap();
        value["futurePreference"] = json!({"preserveUnknown":true});
        connection
            .execute(
                "UPDATE settings SET payload=?1",
                [serde_json::to_string_pretty(&value).unwrap()],
            )
            .unwrap();
        connection
            .execute_batch(
                "PRAGMA foreign_keys=OFF;
            DROP TABLE dictionary_bindings; DROP TABLE terminology_dictionaries;
            DROP TABLE dictionary_projects; DROP TABLE dictionary_local_profile;
            DROP TABLE dictionary_metadata; DROP TABLE session_dictionary_configs;
            DROP TABLE dictionary_bundle_updates; DROP TABLE dictionary_bundle_versions;",
            )
            .unwrap();
        connection
            .pragma_update(None, "user_version", version)
            .unwrap();
        fixture_payloads(&connection)
    }

    fn bundled_v1(&self) -> Vec<Dictionary> {
        {
            let store = Store::open(&self.path).unwrap();
            store.register_dictionary_project(A, "Fixture A").unwrap();
            store.register_dictionary_project(B, "Fixture B").unwrap();
        }
        let dictionaries = [
            include_str!("../../dictionaries/baselines/v1/common.it-general.json"),
            include_str!("../../dictionaries/baselines/v1/common.ai-foundations.json"),
            include_str!("../../dictionaries/baselines/v1/common.ai-llm.json"),
            include_str!("../../dictionaries/baselines/v1/common.ai-engineering.json"),
        ]
        .into_iter()
        .map(|json| serde_json::from_str::<Dictionary>(json).unwrap())
        .collect::<Vec<_>>();
        let connection = Connection::open(&self.path).unwrap();
        connection
            .execute_batch(
                "DELETE FROM dictionary_bindings; DELETE FROM terminology_dictionaries;
             DROP TABLE dictionary_bundle_updates; DROP TABLE dictionary_bundle_versions;
             PRAGMA user_version=5;",
            )
            .unwrap();
        for dictionary in &dictionaries {
            connection.execute(
                "INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,?2,?3)",
                params![dictionary.id, dictionary.revision, serde_json::to_string(dictionary).unwrap()],
            ).unwrap();
        }
        dictionaries
    }

    fn bundled_v2(&self) -> Vec<Dictionary> {
        self.bundled_version(2)
    }

    fn bundled_v3(&self) -> Vec<Dictionary> {
        self.bundled_version(3)
    }

    fn bundled_v4(&self) -> Vec<Dictionary> {
        self.bundled_version(4)
    }

    fn bundled_version(&self, version: u32) -> Vec<Dictionary> {
        {
            let store = Store::open(&self.path).unwrap();
            store.register_dictionary_project(A, "Fixture A").unwrap();
            store.register_dictionary_project(B, "Fixture B").unwrap();
        }
        let dictionaries = archived_dictionaries(version);
        let connection = Connection::open(&self.path).unwrap();
        connection
            .execute_batch(
                "DELETE FROM dictionary_bindings; DELETE FROM terminology_dictionaries;
             DELETE FROM dictionary_bundle_updates; DELETE FROM dictionary_bundle_versions;",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO dictionary_bundle_versions(version) VALUES(?1)",
                [version],
            )
            .unwrap();
        for dictionary in &dictionaries {
            connection.execute(
                "INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,?2,?3)",
                params![dictionary.id, dictionary.revision, serde_json::to_string(dictionary).unwrap()],
            ).unwrap();
        }
        dictionaries
    }
}

impl Drop for DatabaseFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn fixture_payloads(connection: &Connection) -> Vec<(String, String)> {
    let mut values = Vec::new();
    for (table, query) in [
        ("settings", "SELECT payload FROM settings ORDER BY id"),
        ("segments", "SELECT payload FROM segments ORDER BY id"),
        ("snapshots", "SELECT payload FROM snapshots ORDER BY id"),
        ("actions", "SELECT payload FROM actions ORDER BY id"),
        ("chats", "SELECT json_array(id,title,created_at,updated_at,updated_ms,snapshot_json,action_json) FROM chats ORDER BY id"),
        ("chat_messages", "SELECT json_array(id,chat_id,role,text,status,request_id,created_at,updated_at,error) FROM chat_messages ORDER BY id"),
        ("chat_preferences", "SELECT payload FROM chat_preferences ORDER BY chat_id"),
    ] {
        let mut statement = connection.prepare(query).unwrap();
        for payload in statement.query_map([], |row| row.get::<_, String>(0)).unwrap() {
            values.push((table.into(), payload.unwrap()));
        }
    }
    values
}

#[test]
fn bundled_json_is_valid_portable_and_all_defaults_are_disconnected() {
    let defaults = default_dictionaries().unwrap();
    assert_eq!(defaults.len(), 25);
    assert_eq!(
        defaults
            .iter()
            .map(|dictionary| dictionary.terms.len())
            .sum::<usize>(),
        1054
    );
    let store = setup();
    for dictionary in defaults {
        dictionary.validate().unwrap();
        assert_eq!(dictionary.scope, DictionaryScope::Common);
        let exported = store.export_dictionary(A, &dictionary.id).unwrap();
        let preview = store.preview_dictionary_import(A, &exported).unwrap();
        assert!(preview.can_import);
        assert_eq!(preview.dictionary, Some(dictionary));
    }
    let effective = store.effective_dictionary_config(A).unwrap();
    assert!(effective.keyterms.is_empty());
    assert!(effective.dictionaries.is_empty());
    assert_eq!(
        store.list_dictionary_bindings(A).unwrap(),
        Vec::<String>::new()
    );
}

#[test]
fn enriched_corpus_preserves_all_v1_ids_and_canonicals_with_consistent_definitions() {
    let defaults = archived_dictionaries(4);
    let mut definitions = BTreeMap::new();
    for dictionary in &defaults {
        for term in &dictionary.terms {
            if let Some(previous) = definitions.insert(&term.id, term) {
                assert_eq!(previous, term, "diverging bundled definition {}", term.id);
            }
        }
    }
    assert_eq!(definitions.len(), 909);
    let old = [
        include_str!("../../dictionaries/baselines/v1/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v1/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v1/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v1/common.ai-engineering.json"),
    ]
    .map(|json| serde_json::from_str::<Dictionary>(json).unwrap());
    assert_eq!(
        old.iter()
            .map(|dictionary| dictionary.terms.len())
            .sum::<usize>(),
        125
    );
    for baseline in &old {
        let current = defaults
            .iter()
            .find(|dictionary| dictionary.id == baseline.id)
            .unwrap();
        assert_eq!(current.revision, 2);
        for original in &baseline.terms {
            let current_term = current
                .terms
                .iter()
                .find(|term| term.id == original.id)
                .unwrap();
            assert_eq!(current_term.canonical, original.canonical);
        }
    }
    let all = assemble_dictionary_config(A, &defaults).unwrap();
    assert!(all.errors.is_empty(), "{:?}", all.errors);
    assert_eq!(all.dictionaries.len(), 22);
    assert_eq!(all.terms.len(), 909);
    assert!(all.keyterms.len() <= 50);
    assert!(all.utf8_bytes <= 400);
    assert!(!all.omitted.is_empty());
    let store = setup();
    store
        .save_session_dictionary_config("capture-all-bundles", &all)
        .unwrap();
    assert_eq!(
        store
            .get_session_dictionary_config("capture-all-bundles")
            .unwrap(),
        Some(all)
    );
    let provenance: serde_json::Value = serde_json::from_str(include_str!(
        "../../dictionaries/baselines/v4/bundled-provenance.json"
    ))
    .unwrap();
    assert_eq!(provenance["bundleVersion"], 4);
    assert_eq!(provenance["sourceTerms"], 385);
    assert_eq!(
        provenance["resolvedSourceDefinitionConflicts"]
            .as_array()
            .unwrap()
            .len(),
        12
    );
}

#[test]
fn specialist_corpus_has_expected_topics_practical_metadata_official_provenance_and_exact_v2_reuse()
{
    let defaults = archived_dictionaries(4);
    let expected = [
        ("common.it-integrations", 49),
        ("common.lang-rust", 50),
        ("common.lang-python", 45),
        ("common.lang-javascript", 45),
        ("common.lang-java", 45),
        ("common.lang-kotlin", 46),
        ("common.frontend-react", 44),
        ("common.db-postgresql", 45),
        ("common.db-mongodb", 50),
        ("common.db-elasticsearch", 48),
        ("common.db-clickhouse", 48),
    ];
    let provenance: serde_json::Value = serde_json::from_str(include_str!(
        "../../dictionaries/baselines/v4/bundled-provenance.json"
    ))
    .unwrap();
    assert_eq!(provenance["specialistReviewDate"], "2026-10-12");
    assert_eq!(
        provenance["specialistDictionaries"]
            .as_array()
            .unwrap()
            .len(),
        expected.len()
    );
    assert_eq!(provenance["uniqueTerms"], 909);
    let v2: serde_json::Value = serde_json::from_str(include_str!(
        "../../dictionaries/baselines/v2/bundled-provenance.json"
    ))
    .unwrap();
    assert_eq!(v2["bundleVersion"], 2);
    assert_eq!(v2["uniqueTerms"], 432);
    for (id, count) in expected {
        let pack = defaults.iter().find(|row| row.id == id).unwrap();
        assert_eq!(pack.terms.len(), count, "unexpected topic breadth for {id}");
        assert_eq!(
            pack.revision,
            if id == "common.it-integrations" { 2 } else { 1 }
        );
        assert_eq!(pack.scope, DictionaryScope::Common);
        assert!(pack.project_id.is_none());
        let origin = provenance["specialistDictionaries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["dictionaryId"] == id)
            .unwrap();
        assert_eq!(origin["terms"].as_u64().unwrap() as usize, count);
        assert_eq!(
            origin["status"],
            if id == "common.it-integrations" {
                "enriched"
            } else {
                "new"
            }
        );
        assert_eq!(origin["sha256"].as_str().unwrap().len(), 64);
        assert!(!origin["primarySources"].as_array().unwrap().is_empty());
        let mut canonical = std::collections::BTreeSet::new();
        for term in &pack.terms {
            assert!(
                canonical.insert(term.canonical.to_lowercase()),
                "duplicate canonical in {id}"
            );
            assert!(term
                .description
                .as_ref()
                .is_some_and(|description| !description.trim().is_empty()));
            assert!(!term.aliases.is_empty());
            assert!(term.aliases.iter().any(|alias| alias
                .chars()
                .any(|character| ('А'..='я').contains(&character) || character == 'ё')));
            assert!(term.enabled);
            assert!(term.priority > 0);
            assert!(origin["origins"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["termId"] == term.id));
        }
    }
    let react = defaults
        .iter()
        .find(|row| row.id == "common.frontend-react")
        .unwrap();
    assert!(react.name.starts_with("Frontend"));
    let archive = [
        include_str!("../../dictionaries/baselines/v2/common.it-general.json"),
        include_str!("../../dictionaries/baselines/v2/common.ai-foundations.json"),
        include_str!("../../dictionaries/baselines/v2/common.ai-llm.json"),
        include_str!("../../dictionaries/baselines/v2/common.ai-engineering.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-architecture.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-databases.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-development.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-devops.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-git.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-security.json"),
        include_str!("../../dictionaries/baselines/v2/common.it-slang-ru.json"),
    ];
    for json in archive {
        let baseline = serde_json::from_str::<Dictionary>(json).unwrap();
        assert_eq!(
            defaults.iter().find(|row| row.id == baseline.id),
            Some(&baseline)
        );
    }
}

#[test]
fn shared_dictionary_is_one_record_with_independent_profile_connections_and_origins() {
    let store = setup();
    let shared = store
        .save_dictionary(
            A,
            &dictionary("shared", vec![term("rust", "Rust", 90)]),
            None,
        )
        .unwrap();
    store
        .set_dictionary_bindings(A, &[shared.id.clone(), shared.id.clone()])
        .unwrap();
    store
        .set_dictionary_bindings(B, std::slice::from_ref(&shared.id))
        .unwrap();
    assert_eq!(store.dictionary_dependencies(&shared.id).unwrap().len(), 2);
    assert_eq!(
        store.list_dictionary_bindings(A).unwrap(),
        vec![shared.id.clone()]
    );
    let effective = store.effective_dictionary_config(B).unwrap();
    assert_eq!(effective.keyterms, vec!["Rust"]);
    assert_eq!(effective.terms[0].origins[0].dictionary_id, shared.id);
    let mut edited = shared.clone();
    edited.terms[0].canonical = "Rust language".into();
    let edited = store
        .save_dictionary(A, &edited, Some(shared.revision))
        .unwrap();
    assert_eq!(edited.revision, 2);
    assert_eq!(store.get_dictionary(B, &edited.id).unwrap(), Some(edited));
    assert_eq!(
        store.effective_dictionary_config(B).unwrap().keyterms,
        vec!["Rust language"]
    );
    assert!(store.delete_dictionary(A, &shared.id, 2).is_err());
    store.set_dictionary_bindings(A, &[]).unwrap();
    assert!(store.delete_dictionary(A, &shared.id, 2).is_err());
    store.set_dictionary_bindings(B, &[]).unwrap();
    assert!(store.delete_dictionary(A, &shared.id, 2).unwrap());
}

#[test]
fn project_dictionary_cannot_be_read_edited_deleted_or_connected_from_another_profile() {
    let store = setup();
    let mut own = dictionary("own", vec![term("private.rust", "Rust", 1)]);
    own.scope = DictionaryScope::Project;
    own.project_id = Some(A.into());
    let own = store.save_dictionary(A, &own, None).unwrap();
    assert!(store
        .list_dictionaries(B)
        .unwrap()
        .iter()
        .all(|dictionary| dictionary.id != own.id));
    assert!(store.get_dictionary(B, &own.id).is_err());
    assert!(store.save_dictionary(B, &own, Some(1)).is_err());
    assert!(store.delete_dictionary(B, &own.id, 1).is_err());
    assert!(store
        .set_dictionary_bindings(B, std::slice::from_ref(&own.id))
        .is_err());
    assert!(
        !store
            .preview_dictionary_import(B, &serde_json::to_string(&own).unwrap())
            .unwrap()
            .can_import
    );
    store
        .set_dictionary_bindings(A, std::slice::from_ref(&own.id))
        .unwrap();
    assert_eq!(
        store.effective_dictionary_config(A).unwrap().keyterms,
        vec!["Rust"]
    );
}

#[test]
fn invalid_binding_replacement_is_atomic_and_unknown_profiles_are_rejected() {
    let store = setup();
    let shared = store
        .save_dictionary(A, &dictionary("shared", Vec::new()), None)
        .unwrap();
    store
        .set_dictionary_bindings(A, std::slice::from_ref(&shared.id))
        .unwrap();
    assert!(store
        .set_dictionary_bindings(A, &[shared.id.clone(), "deleted-dictionary".into()])
        .is_err());
    assert_eq!(store.list_dictionary_bindings(A).unwrap(), vec![shared.id]);
    assert!(store.list_dictionaries("profile:unknown").is_err());
}

#[test]
fn revision_cas_rejects_stale_edit_delete_and_mismatched_editor_revision() {
    let store = setup();
    let first = store
        .save_dictionary(A, &dictionary("shared", Vec::new()), None)
        .unwrap();
    let mut edit = first.clone();
    edit.name = "Changed".into();
    let second = store.save_dictionary(A, &edit, Some(1)).unwrap();
    assert!(matches!(
        store.save_dictionary(A, &edit, Some(1)),
        Err(CoreError::DictionaryRevisionConflict {
            expected: 1,
            current: 2,
            ..
        })
    ));
    assert!(matches!(
        store.delete_dictionary(A, &first.id, 1),
        Err(CoreError::DictionaryRevisionConflict { .. })
    ));
    assert!(store.save_dictionary(A, &edit, Some(2)).is_err());
    assert_eq!(store.get_dictionary(A, &first.id).unwrap(), Some(second));
}

#[test]
fn import_requires_explicit_cas_replacement_and_retains_portable_origin_on_create() {
    let store = setup();
    let mut imported = dictionary("portable", vec![term("portable.rust", "Rust", 1)]);
    imported.revision = 7;
    let json = serde_json::to_string(&imported).unwrap();
    let preview = store.preview_dictionary_import(A, &json).unwrap();
    assert_eq!(preview.existing_revision, None);
    let saved = store.import_dictionary(A, &json, None).unwrap();
    assert_eq!(saved.revision, 7);
    let preview = store.preview_dictionary_import(A, &json).unwrap();
    assert_eq!(preview.existing_revision, Some(7));
    assert!(store.import_dictionary(A, &json, None).is_err());
    imported.revision = 1;
    imported.name = "Explicit old-file replacement".into();
    let replacement = serde_json::to_string(&imported).unwrap();
    let saved = store.import_dictionary(A, &replacement, Some(7)).unwrap();
    assert_eq!(saved.revision, 8);
    assert!(matches!(
        store.import_dictionary(A, &replacement, Some(7)),
        Err(CoreError::DictionaryRevisionConflict {
            expected: 7,
            current: 8,
            ..
        })
    ));
    assert_eq!(store.get_dictionary(A, &saved.id).unwrap(), Some(saved));
}

#[test]
fn malformed_unknown_schema_and_conflicted_imports_never_partially_write() {
    let store = setup();
    let before = store.list_dictionaries(A).unwrap();
    for input in ["{bad-json", "{\"schemaVersion\":\"9\"}"] {
        let preview = store.preview_dictionary_import(A, input).unwrap();
        assert!(!preview.can_import);
        assert!(!preview.errors.is_empty());
        assert!(store.import_dictionary(A, input, None).is_err());
        assert_eq!(store.list_dictionaries(A).unwrap(), before);
    }
    let current = store
        .save_dictionary(
            A,
            &dictionary("active", vec![term("same.id", "Rust", 90)]),
            None,
        )
        .unwrap();
    store
        .set_dictionary_bindings(A, std::slice::from_ref(&current.id))
        .unwrap();
    let candidate = dictionary("conflicting", vec![term("same.id", "React", 90)]);
    let json = serde_json::to_string(&candidate).unwrap();
    let preview = store.preview_dictionary_import(A, &json).unwrap();
    assert!(!preview.can_import);
    assert!(!preview.conflicts.is_empty());
    assert!(store.import_dictionary(A, &json, None).is_err());
    assert!(store.get_dictionary(A, &candidate.id).unwrap().is_none());
    assert_eq!(
        store.effective_dictionary_config(A).unwrap().keyterms,
        vec!["Rust"]
    );
}

#[test]
fn replacement_import_checks_connected_other_profiles_before_commit() {
    let store = setup();
    let shared = store
        .save_dictionary(
            A,
            &dictionary("shared", vec![term("same.id", "Rust", 90)]),
            None,
        )
        .unwrap();
    let duplicate = store
        .save_dictionary(
            B,
            &dictionary("other", vec![term("same.id", "Rust", 90)]),
            None,
        )
        .unwrap();
    store
        .set_dictionary_bindings(B, &[shared.id.clone(), duplicate.id])
        .unwrap();
    let mut replacement = shared.clone();
    replacement.terms[0].canonical = "React".into();
    let json = serde_json::to_string(&replacement).unwrap();
    let preview = store.preview_dictionary_import(A, &json).unwrap();
    assert!(!preview.can_import);
    assert!(preview.conflicts.iter().any(|error| error.contains(B)));
    assert!(store.import_dictionary(A, &json, Some(1)).is_err());
    assert_eq!(store.get_dictionary(A, &shared.id).unwrap(), Some(shared));
}

#[test]
fn identical_term_ids_and_repeated_dictionary_connections_deduplicate_with_all_origins() {
    let left = dictionary(
        "left",
        vec![term("same.id", "Rust", 90), term("same.id", "Rust", 90)],
    );
    let right = dictionary("right", vec![term("same.id", "Rust", 90)]);
    let effective = assemble_dictionary_config(A, &[left.clone(), right, left]).unwrap();
    assert!(effective.errors.is_empty());
    assert_eq!(effective.keyterms, vec!["Rust"]);
    assert_eq!(effective.dictionaries.len(), 2);
    assert_eq!(effective.terms[0].origins.len(), 2);
}

#[test]
fn canonical_duplicates_choose_priority_then_stable_spelling_and_retain_origins() {
    let low = dictionary("low", vec![term("low.id", "rust", 5)]);
    let high = dictionary("high", vec![term("high.id", "Rust", 90)]);
    let first = assemble_dictionary_config(A, &[low.clone(), high.clone()]).unwrap();
    let reversed = assemble_dictionary_config(A, &[high, low]).unwrap();
    assert_eq!(first, reversed);
    assert_eq!(first.keyterms, vec!["Rust"]);
    assert_eq!(first.terms[0].id, "high.id");
    assert_eq!(first.terms[0].origins.len(), 2);
    assert!(first
        .warnings
        .iter()
        .any(|warning| warning.contains("canonical duplicate")));
}

#[test]
fn differing_definitions_include_enabled_priority_alias_and_description_conflicts() {
    let original = term("same.id", "Rust", 90);
    for field in ["canonical", "enabled", "priority", "aliases", "description"] {
        let mut changed = original.clone();
        match field {
            "canonical" => changed.canonical = "React".into(),
            "enabled" => changed.enabled = false,
            "priority" => changed.priority = 80,
            "aliases" => changed.aliases = vec!["раст".into()],
            "description" => changed.description = Some("Different metadata".into()),
            _ => unreachable!(),
        }
        let effective = assemble_dictionary_config(
            A,
            &[
                dictionary("a", vec![original.clone()]),
                dictionary("b", vec![changed]),
            ],
        )
        .unwrap();
        assert!(!effective.errors.is_empty(), "field={field}");
        assert!(effective.keyterms.is_empty(), "field={field}");
    }
}

#[test]
fn ambiguous_aliases_are_visible_metadata_without_invented_hints_or_text_replacement() {
    let mut rust = term("rust", "Rust", 90);
    rust.aliases = vec!["термин".into()];
    let mut react = term("react", "React", 80);
    react.aliases = vec!["термин".into()];
    let effective =
        assemble_dictionary_config(A, &[dictionary("aliases", vec![rust, react])]).unwrap();
    assert_eq!(effective.keyterms, vec!["Rust", "React"]);
    assert!(effective
        .warnings
        .iter()
        .any(|warning| warning.contains("ambiguous alias")));
    assert!(!effective.keyterms.contains(&"термин".into()));
}

#[test]
fn conservative_utf8_budget_accounts_for_separators_and_skips_oversized_hints_visibly() {
    let mut terms = vec![
        term("long1", &"а".repeat(125), 100),
        term("long2", &"б".repeat(75), 90),
        term("short", "API", 80),
    ];
    let effective = assemble_dictionary_config(A, &[dictionary("budget", terms.clone())]).unwrap();
    assert_eq!(effective.keyterms, vec!["а".repeat(125), "API".into()]);
    assert_eq!(effective.utf8_bytes, 254);
    assert_eq!(effective.utf8_byte_budget, 400);
    assert_eq!(effective.omitted.len(), 1);
    assert!(effective.omitted[0].reason.contains("not a token count"));
    terms[1].canonical = "б".repeat(74); // 250 + 1 + 148 = 399 fits; the final short hint is omitted.
    let effective = assemble_dictionary_config(A, &[dictionary("budget", terms)]).unwrap();
    assert_eq!(effective.utf8_bytes, 399);
    assert_eq!(effective.omitted[0].canonical, "API");
}

#[test]
fn count_budget_uses_stable_priority_order_and_reports_every_omitted_term() {
    let terms = (0..55)
        .rev()
        .map(|index| term(&format!("id{index:02}"), &format!("T{index:02}"), 1))
        .collect();
    let effective = assemble_dictionary_config(A, &[dictionary("count", terms)]).unwrap();
    assert_eq!(effective.keyterms.len(), 50);
    assert_eq!(effective.keyterms[0], "T00");
    assert_eq!(effective.keyterms[49], "T49");
    assert_eq!(effective.omitted.len(), 5);
    assert_eq!(
        effective.terms.iter().filter(|term| term.selected).count(),
        50
    );
}

#[test]
fn invalid_canonical_pseudo_lists_scopes_ids_and_resource_bounds_are_rejected() {
    let mut candidate = dictionary("valid", vec![term("id", "Rust", 1)]);
    for canonical in [
        "",
        " Rust",
        "Rust ",
        "Rust,React",
        "Rust;React",
        "Rust:2",
        "Rust\nReact",
    ] {
        candidate.terms[0].canonical = canonical.into();
        assert!(candidate.validate().is_err(), "canonical={canonical:?}");
    }
    candidate.terms[0].canonical = "Rust".into();
    candidate.project_id = Some(A.into());
    assert!(candidate.validate().is_err());
    candidate.project_id = None;
    candidate.scope = DictionaryScope::Project;
    assert!(candidate.validate().is_err());
    candidate.scope = DictionaryScope::Common;
    candidate.id = "bad id".into();
    assert!(candidate.validate().is_err());
    candidate.id = "valid".into();
    candidate.terms = (0..1001)
        .map(|index| term(&format!("t{index}"), "Rust", 0))
        .collect();
    assert!(candidate.validate().is_err());
    let store = setup();
    assert!(
        !store
            .preview_dictionary_import(A, &" ".repeat(1_048_577))
            .unwrap()
            .can_import
    );
}

#[test]
fn exact_json_roundtrip_preserves_aliases_scope_revision_and_no_unknown_fields() {
    let store = setup();
    let mut dictionary = dictionary("roundtrip", vec![term("mcp", "MCP", 80)]);
    dictionary.description = Some("Synthetic fixture description".into());
    dictionary.terms[0].aliases = vec!["эм си пи".into()];
    dictionary.scope = DictionaryScope::Project;
    dictionary.project_id = Some(A.into());
    dictionary.revision = 5;
    let encoded = serde_json::to_string_pretty(&dictionary).unwrap();
    let imported = store.import_dictionary(A, &encoded, None).unwrap();
    let exported = store.export_dictionary(A, &dictionary.id).unwrap();
    assert_eq!(
        serde_json::from_str::<Dictionary>(&exported).unwrap(),
        dictionary
    );
    assert_eq!(imported, dictionary);
    let mut value = serde_json::to_value(dictionary).unwrap();
    value["unknownField"] = json!(true);
    assert!(
        !store
            .preview_dictionary_import(A, &value.to_string())
            .unwrap()
            .can_import
    );
}

#[test]
fn session_configuration_is_frozen_after_dictionary_edits_disconnects_and_deletion() {
    let store = setup();
    let saved = store
        .save_dictionary(
            A,
            &dictionary("frozen", vec![term("rust", "Rust", 90)]),
            None,
        )
        .unwrap();
    store
        .set_dictionary_bindings(A, std::slice::from_ref(&saved.id))
        .unwrap();
    let first = store.effective_dictionary_config(A).unwrap();
    store
        .save_session_dictionary_config("capture-a", &first)
        .unwrap();
    store
        .save_session_dictionary_config("capture-a", &first)
        .unwrap();
    let mut edit = saved.clone();
    edit.terms[0].canonical = "React".into();
    store.save_dictionary(A, &edit, Some(1)).unwrap();
    let next = store.effective_dictionary_config(A).unwrap();
    assert_ne!(first.hash, next.hash);
    assert!(store
        .save_session_dictionary_config("capture-a", &next)
        .is_err());
    store.set_dictionary_bindings(A, &[]).unwrap();
    store.delete_dictionary(A, &saved.id, 2).unwrap();
    assert_eq!(
        store.get_session_dictionary_config("capture-a").unwrap(),
        Some(first)
    );
    store.delete_session("capture-a").unwrap();
    assert!(store
        .get_session_dictionary_config("capture-a")
        .unwrap()
        .is_none());
}

#[test]
fn forged_session_fingerprint_or_byte_accounting_is_rejected_before_write() {
    let store = setup();
    let mut config = store.effective_dictionary_config(A).unwrap();
    config.hash = "forged".into();
    assert!(store
        .save_session_dictionary_config("capture-invalid", &config)
        .is_err());
    assert!(store
        .get_session_dictionary_config("capture-invalid")
        .unwrap()
        .is_none());
}

#[test]
fn old_versions_migrate_with_consistent_backups_and_byte_exact_user_payloads() {
    for version in [1, 3, 4] {
        let fixture = DatabaseFixture::new();
        let before = fixture.legacy(version, false);
        let store = Store::open(&fixture.path).unwrap();
        let backup = store.migration_backup_path().unwrap().to_path_buf();
        assert!(backup.is_file());
        let snapshot = Connection::open(&backup).unwrap();
        assert_eq!(
            snapshot
                .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap(),
            "ok"
        );
        assert_eq!(
            snapshot
                .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
                .unwrap(),
            version
        );
        assert_eq!(fixture_payloads(&snapshot), before);
        let upgraded = Connection::open(&fixture.path).unwrap();
        assert_eq!(
            upgraded
                .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
                .unwrap(),
            9
        );
        assert_eq!(fixture_payloads(&upgraded), before);
        drop(snapshot);
        drop(upgraded);
        drop(store);
        let reopened = Store::open(&fixture.path).unwrap();
        assert!(reopened.migration_backup_path().is_none());
        assert_eq!(
            fixture_payloads(&Connection::open(&fixture.path).unwrap()),
            before
        );
    }
}

#[test]
fn catalog_open_never_recovers_pending_chats_purges_history_or_rewrites_settings() {
    let fixture = DatabaseFixture::new();
    fixture.legacy(4, true);
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute("UPDATE segments SET created_ms=0", [])
        .unwrap();
    connection
        .execute("UPDATE snapshots SET created_ms=0", [])
        .unwrap();
    let before = fixture_payloads(&connection);
    // Keep the WAL writer connection open: VACUUM backup must include committed WAL data.
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(fixture_payloads(&connection), before);
    let snapshot = Connection::open(catalog.migration_backup_path().unwrap()).unwrap();
    assert_eq!(fixture_payloads(&snapshot), before);
    assert_eq!(
        connection
            .query_row::<usize, _, _>(
                "SELECT COUNT(*) FROM chat_messages WHERE status='pending'",
                [],
                |row| row.get(0)
            )
            .unwrap(),
        1
    );
    assert_eq!(
        connection
            .query_row::<usize, _, _>("SELECT COUNT(*) FROM dictionary_local_profile", [], |row| {
                row.get(0)
            })
            .unwrap(),
        0
    );
}

#[test]
fn catalog_requires_existing_file_and_future_schema_is_rejected_without_backup() {
    let fixture = DatabaseFixture::new();
    assert!(Store::open_catalog(&fixture.path).is_err());
    assert!(!fixture.path.exists());
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute_batch("CREATE TABLE future_data(id INTEGER); PRAGMA user_version=10;")
        .unwrap();
    assert!(Store::open(&fixture.path).is_err());
    assert!(Store::open_catalog(&fixture.path).is_err());
    assert_eq!(
        connection
            .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
            .unwrap(),
        10
    );
    assert_eq!(
        std::fs::read_dir(&fixture.directory)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .filter(|entry| entry
                .file_name()
                .to_string_lossy()
                .contains("pre-training-v9"))
            .count(),
        0
    );
}

#[test]
fn failed_v6_migration_rolls_back_schema_and_preserves_consistent_legacy_backup() {
    let fixture = DatabaseFixture::new();
    let before = fixture.legacy(4, false);
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "CREATE TABLE terminology_dictionaries(id TEXT PRIMARY KEY)",
            [],
        )
        .unwrap();
    assert!(Store::open_catalog(&fixture.path).is_err());
    assert_eq!(
        connection
            .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
            .unwrap(),
        4
    );
    assert_eq!(fixture_payloads(&connection), before);
    assert_eq!(
        connection
            .query_row::<usize, _, _>(
                "SELECT COUNT(*) FROM sqlite_master WHERE name='dictionary_projects'",
                [],
                |row| row.get(0)
            )
            .unwrap(),
        0
    );
    let backup = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("pre-training-v9")
        })
        .unwrap()
        .path();
    let snapshot = Connection::open(backup).unwrap();
    assert_eq!(fixture_payloads(&snapshot), before);
}

#[test]
fn profile_identity_bindings_and_deleted_seed_choices_survive_reopen_and_database_move() {
    let fixture = DatabaseFixture::new();
    let id = {
        let store = Store::open(&fixture.path).unwrap();
        let profile = store.dictionary_profile("Fixture local").unwrap();
        let seed = store.list_dictionaries(&profile.id).unwrap().remove(0);
        store
            .delete_dictionary(&profile.id, &seed.id, seed.revision)
            .unwrap();
        store
            .set_dictionary_bindings(&profile.id, &["common.ai-llm".into()])
            .unwrap();
        assert_eq!(store.list_dictionaries(&profile.id).unwrap().len(), 24);
        profile.id
    };
    let moved = fixture.directory.join("moved.sqlite");
    std::fs::rename(&fixture.path, &moved).unwrap();
    let store = Store::open(&moved).unwrap();
    let profile = store.dictionary_profile("Fixture renamed").unwrap();
    assert_eq!(profile.id, id);
    assert_eq!(profile.name, "Fixture renamed");
    assert_eq!(store.list_dictionaries(&profile.id).unwrap().len(), 24);
    assert_eq!(
        store.list_dictionary_bindings(&profile.id).unwrap(),
        vec!["common.ai-llm"]
    );
}

#[test]
fn shared_catalog_connections_observe_committed_revisions_and_next_session_receipts() {
    let fixture = DatabaseFixture::new();
    let main = Store::open(&fixture.path).unwrap();
    main.register_dictionary_project(A, "Fixture A").unwrap();
    let saved = main
        .save_dictionary(
            A,
            &dictionary("shared", vec![term("rust", "Rust", 90)]),
            None,
        )
        .unwrap();
    main.set_dictionary_bindings(A, std::slice::from_ref(&saved.id))
        .unwrap();
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    let old = main.effective_dictionary_config(A).unwrap();
    let mut edit = saved;
    edit.terms[0].canonical = "React".into();
    catalog.save_dictionary(A, &edit, Some(1)).unwrap();
    let new = main.effective_dictionary_config(A).unwrap();
    assert_eq!(old.dictionaries[0].revision, 1);
    assert_eq!(old.keyterms, vec!["Rust"]);
    assert_eq!(new.dictionaries[0].revision, 2);
    assert_eq!(new.keyterms, vec!["React"]);
}

#[test]
fn v5_bundle_upgrade_preserves_bindings_frozen_receipts_and_consistent_backup() {
    let fixture = DatabaseFixture::new();
    let baselines = fixture.bundled_v1();
    let frozen = assemble_dictionary_config(A, &baselines[..1]).unwrap();
    let connection = Connection::open(&fixture.path).unwrap();
    for project in [A, B] {
        connection
            .execute(
                "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
                params![project, baselines[0].id],
            )
            .unwrap();
    }
    let frozen_json = serde_json::to_string_pretty(&frozen).unwrap();
    connection.execute(
        "INSERT INTO session_dictionary_configs(session_id,created_ms,payload) VALUES('capture-before-upgrade',?1,?2)",
        params![chrono::Utc::now().timestamp_millis(), frozen_json],
    ).unwrap();
    let payloads = fixture_payloads(&connection);
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 25);
    for incoming in default_dictionaries().unwrap() {
        assert_eq!(
            catalog.get_dictionary(A, &incoming.id).unwrap(),
            Some(incoming)
        );
    }
    for project in [A, B] {
        assert_eq!(
            catalog.list_dictionary_bindings(project).unwrap(),
            vec![baselines[0].id.clone()]
        );
    }
    assert_eq!(
        catalog
            .dictionary_dependencies(&baselines[0].id)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        catalog
            .get_session_dictionary_config("capture-before-upgrade")
            .unwrap(),
        Some(frozen)
    );
    assert_eq!(connection.query_row::<String, _, _>(
        "SELECT payload FROM session_dictionary_configs WHERE session_id='capture-before-upgrade'", [], |row| row.get(0),
    ).unwrap(), frozen_json);
    assert_eq!(fixture_payloads(&connection), payloads);
    let backup = Connection::open(catalog.migration_backup_path().unwrap()).unwrap();
    assert_eq!(
        backup
            .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
            .unwrap(),
        5
    );
    assert_eq!(
        backup
            .query_row::<usize, _, _>("SELECT COUNT(*) FROM terminology_dictionaries", [], |row| {
                row.get(0)
            })
            .unwrap(),
        4
    );
    assert_eq!(
        backup
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(fixture_payloads(&backup), payloads);
    assert_eq!(catalog.dictionary_bundle_updates().unwrap().len(), 57);
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(reopened.list_dictionaries(A).unwrap().len(), 25);
    assert_eq!(reopened.dictionary_bundle_updates().unwrap().len(), 57);
}

#[test]
fn modified_and_deleted_v1_bundles_survive_repeated_upgrade_and_manual_import() {
    let fixture = DatabaseFixture::new();
    let baselines = fixture.bundled_v1();
    let mut edited = baselines[0].clone();
    edited.name = "User curated IT".into();
    edited.description = Some("Keep my description".into());
    edited.revision = 2;
    edited.terms[0].aliases.push("user alias".into());
    edited.terms[0].enabled = false;
    edited.terms[0].priority = -10;
    edited.terms.push(term("user.extra", "UserTerm", 5));
    let deleted_id = &baselines[2].id;
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
            params![
                edited.id,
                edited.revision,
                serde_json::to_string(&edited).unwrap()
            ],
        )
        .unwrap();
    connection
        .execute(
            "DELETE FROM terminology_dictionaries WHERE id=?1",
            [deleted_id],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
            params![A, edited.id],
        )
        .unwrap();
    let candidate_id = format!("{}.bundle-v2", edited.id);
    let notices;
    {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(
            catalog.get_dictionary(A, &edited.id).unwrap(),
            Some(edited.clone())
        );
        assert!(catalog.get_dictionary(A, deleted_id).unwrap().is_none());
        let candidate = catalog.get_dictionary(A, &candidate_id).unwrap().unwrap();
        let incoming = archived_dictionaries(2).remove(0);
        assert_eq!(candidate.terms, incoming.terms);
        assert_eq!(candidate.revision, 2);
        assert_eq!(
            catalog.list_dictionary_bindings(A).unwrap(),
            vec![edited.id.clone()]
        );
        notices = catalog.dictionary_bundle_updates().unwrap();
        assert!(notices
            .iter()
            .any(|notice| notice.contains("пользовательские правки сохранены")));
        assert!(notices
            .iter()
            .any(|notice| notice.contains("не восстановлен")));
        let exported = catalog.export_dictionary(A, &candidate_id).unwrap();
        assert!(catalog.import_dictionary(A, &exported, None).is_err());
        assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 28);
        catalog
            .delete_dictionary(A, &candidate.id, candidate.revision)
            .unwrap();
        let current_candidate = catalog
            .get_dictionary(A, "common.it-general.bundle-v5")
            .unwrap()
            .unwrap();
        assert_eq!(
            current_candidate.terms,
            archived_dictionaries(5).remove(0).terms
        );
        catalog
            .delete_dictionary(A, &current_candidate.id, current_candidate.revision)
            .unwrap();
        let new_pack = catalog
            .get_dictionary(A, "common.it-devops")
            .unwrap()
            .unwrap();
        catalog
            .delete_dictionary(A, &new_pack.id, new_pack.revision)
            .unwrap();
    }
    for _ in 0..2 {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(
            catalog.get_dictionary(A, &edited.id).unwrap(),
            Some(edited.clone())
        );
        assert!(catalog.get_dictionary(A, deleted_id).unwrap().is_none());
        assert!(catalog.get_dictionary(A, &candidate_id).unwrap().is_none());
        assert!(catalog
            .get_dictionary(A, "common.it-devops")
            .unwrap()
            .is_none());
        assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 25);
        assert_eq!(catalog.dictionary_bundle_updates().unwrap(), notices);
        assert_eq!(
            catalog.list_dictionary_bindings(A).unwrap(),
            vec![edited.id.clone()]
        );
    }
}

#[test]
fn full_catalog_upgrade_reports_capacity_without_losing_user_data_or_retrying_later() {
    let fixture = DatabaseFixture::new();
    let baselines = fixture.bundled_v1();
    let mut edited = baselines[0].clone();
    edited.revision = 3;
    edited.terms[0].enabled = false;
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
            params![
                edited.id,
                edited.revision,
                serde_json::to_string(&edited).unwrap()
            ],
        )
        .unwrap();
    for index in 0..124 {
        let own = dictionary(
            &format!("user.{index}"),
            vec![term(&format!("user.term.{index}"), "Own", 1)],
        );
        connection.execute(
            "INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,1,?2)",
            params![own.id, serde_json::to_string(&own).unwrap()],
        ).unwrap();
    }
    let notices;
    {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 128);
        assert_eq!(
            catalog.get_dictionary(A, &edited.id).unwrap(),
            Some(edited.clone())
        );
        assert!(catalog
            .get_dictionary(A, "common.it-general.bundle-v2")
            .unwrap()
            .is_none());
        notices = catalog.dictionary_bundle_updates().unwrap();
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.contains("128 словарей"))
                .count(),
            25
        );
        catalog.delete_dictionary(A, "user.0", 1).unwrap();
    }
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 127);
    assert_eq!(catalog.dictionary_bundle_updates().unwrap(), notices);
    assert_eq!(catalog.get_dictionary(A, &edited.id).unwrap(), Some(edited));
    for index in 1..124 {
        assert_eq!(
            catalog
                .get_dictionary(A, &format!("user.{index}"))
                .unwrap()
                .unwrap()
                .terms[0]
                .canonical,
            "Own"
        );
    }
}

#[test]
fn user_ids_colliding_with_new_bundle_and_update_candidate_are_never_overwritten() {
    let fixture = DatabaseFixture::new();
    let baselines = fixture.bundled_v1();
    let mut edited = baselines[0].clone();
    edited.revision = 4;
    let candidate_id = format!("{}.bundle-v2", edited.id);
    let candidate = dictionary(
        &candidate_id,
        vec![term("user.candidate", "KeepCandidate", 1)],
    );
    let new_collision = dictionary("common.it-git", vec![term("user.git", "KeepGit", 1)]);
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
            params![
                edited.id,
                edited.revision,
                serde_json::to_string(&edited).unwrap()
            ],
        )
        .unwrap();
    for own in [&candidate, &new_collision] {
        connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,1,?2)", params![own.id, serde_json::to_string(own).unwrap()]).unwrap();
    }
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    for own in [edited, candidate, new_collision] {
        assert_eq!(catalog.get_dictionary(A, &own.id).unwrap(), Some(own));
    }
    assert_eq!(
        catalog
            .dictionary_bundle_updates()
            .unwrap()
            .iter()
            .filter(|notice| notice.contains("замена не выполнена")
                || notice.contains("не заменил его"))
            .count(),
        2
    );
}

#[test]
fn v5_failed_bundle_upgrade_rolls_back_dictionary_updates_and_ledger() {
    let fixture = DatabaseFixture::new();
    let baselines = fixture.bundled_v1();
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute_batch("CREATE TABLE dictionary_bundle_updates(id TEXT PRIMARY KEY);")
        .unwrap();
    assert!(Store::open_catalog(&fixture.path).is_err());
    assert_eq!(
        connection
            .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
            .unwrap(),
        5
    );
    assert!(!connection
        .query_row::<bool, _, _>(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='dictionary_bundle_versions')",
            [],
            |row| row.get(0)
        )
        .unwrap());
    for baseline in baselines {
        let payload = connection
            .query_row::<String, _, _>(
                "SELECT payload FROM terminology_dictionaries WHERE id=?1",
                [&baseline.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Dictionary>(&payload).unwrap(),
            baseline
        );
    }
    let backup = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("pre-training-v9")
        })
        .unwrap()
        .path();
    let snapshot = Connection::open(backup).unwrap();
    assert_eq!(
        snapshot
            .query_row::<usize, _, _>("SELECT COUNT(*) FROM terminology_dictionaries", [], |row| {
                row.get(0)
            })
            .unwrap(),
        4
    );
    assert_eq!(
        snapshot
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
}

#[test]
fn expired_dictionary_session_receipts_follow_existing_retention_without_changing_row_counts() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    store.register_dictionary_project(A, "Fixture A").unwrap();
    let config = store.effective_dictionary_config(A).unwrap();
    store
        .save_session_dictionary_config("old-capture", &config)
        .unwrap();
    Connection::open(&fixture.path)
        .unwrap()
        .execute(
            "UPDATE session_dictionary_configs SET created_ms=0",
            params![],
        )
        .unwrap();
    assert_eq!(
        store.purge_expired_at(7, 8 * 24 * 60 * 60 * 1000).unwrap(),
        0
    );
    assert!(store
        .get_session_dictionary_config("old-capture")
        .unwrap()
        .is_none());
}

#[test]
fn v2_specialist_upgrade_adds_only_new_ids_preserving_overrides_deletions_and_frozen_receipt() {
    let fixture = DatabaseFixture::new();
    let baselines = fixture.bundled_v2();
    let frozen = assemble_dictionary_config(A, &baselines[..1]).unwrap();
    let mut edited = baselines[0].clone();
    edited.revision += 1;
    edited.name = "User-maintained integration words".into();
    edited.terms[0].enabled = false;
    edited.terms[0].aliases.push("own pronunciation".into());
    edited.terms[0].description = Some("Own definition".into());
    edited.terms[0].priority = -999;
    let collision = dictionary("common.lang-rust", vec![term("own.rust", "OwnRust", 1)]);
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
            params![
                edited.id,
                edited.revision,
                serde_json::to_string(&edited).unwrap()
            ],
        )
        .unwrap();
    connection
        .execute(
            "DELETE FROM terminology_dictionaries WHERE id='common.it-devops'",
            [],
        )
        .unwrap();
    connection.execute(
        "INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,1,?2)",
        params![collision.id, serde_json::to_string(&collision).unwrap()],
    ).unwrap();
    for project in [A, B] {
        connection
            .execute(
                "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
                params![project, edited.id],
            )
            .unwrap();
    }
    let frozen_json = serde_json::to_string_pretty(&frozen).unwrap();
    connection.execute(
        "INSERT INTO session_dictionary_configs(session_id,created_ms,payload) VALUES('active-v2',?1,?2)",
        params![chrono::Utc::now().timestamp_millis(), frozen_json],
    ).unwrap();
    let ordinary_before = fixture_payloads(&connection);
    let notices;
    {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 28);
        assert_eq!(
            catalog.get_dictionary(A, &edited.id).unwrap(),
            Some(edited.clone())
        );
        assert_eq!(
            catalog.get_dictionary(A, &collision.id).unwrap(),
            Some(collision.clone())
        );
        assert!(catalog
            .get_dictionary(A, "common.it-devops")
            .unwrap()
            .is_none());
        assert!(!catalog
            .list_dictionaries(A)
            .unwrap()
            .iter()
            .any(|row| row.id.contains("bundle-v3")));
        for baseline in baselines
            .iter()
            .filter(|row| row.id != edited.id && row.id != "common.it-devops")
        {
            assert_eq!(
                catalog.get_dictionary(A, &baseline.id).unwrap(),
                Some(
                    default_dictionaries()
                        .unwrap()
                        .into_iter()
                        .find(|incoming| incoming.id == baseline.id)
                        .unwrap()
                )
            );
        }
        for project in [A, B] {
            assert_eq!(
                catalog.list_dictionary_bindings(project).unwrap(),
                vec![edited.id.clone()]
            );
        }
        assert_eq!(
            catalog.get_session_dictionary_config("active-v2").unwrap(),
            Some(frozen)
        );
        assert_eq!(fixture_payloads(&connection), ordinary_before);
        let backup_path = catalog.migration_backup_path().unwrap();
        assert!(backup_path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .contains("pre-bundle-v7"));
        let backup = Connection::open(backup_path).unwrap();
        assert_eq!(
            backup
                .query_row::<usize, _, _>(
                    "SELECT COUNT(*) FROM terminology_dictionaries",
                    [],
                    |row| row.get(0)
                )
                .unwrap(),
            11
        );
        assert_eq!(
            backup
                .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
                .unwrap(),
            "ok"
        );
        assert!(!backup
            .query_row::<bool, _, _>(
                "SELECT EXISTS(SELECT 1 FROM dictionary_bundle_versions WHERE version=3)",
                [],
                |row| row.get(0)
            )
            .unwrap());
        assert_eq!(fixture_payloads(&backup), ordinary_before);
        notices = catalog.dictionary_bundle_updates().unwrap();
        assert_eq!(notices.len(), 46);
        assert!(notices.iter().any(|notice| notice.contains("не заменил")));
        let react = catalog
            .get_dictionary(A, "common.frontend-react")
            .unwrap()
            .unwrap();
        catalog
            .delete_dictionary(A, &react.id, react.revision)
            .unwrap();
    }
    for _ in 0..2 {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert!(catalog.migration_backup_path().is_none());
        assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 27);
        assert_eq!(
            catalog.get_dictionary(A, &edited.id).unwrap(),
            Some(edited.clone())
        );
        assert_eq!(
            catalog.get_dictionary(A, &collision.id).unwrap(),
            Some(collision.clone())
        );
        assert!(catalog
            .get_dictionary(A, "common.frontend-react")
            .unwrap()
            .is_none());
        assert_eq!(catalog.dictionary_bundle_updates().unwrap(), notices);
        assert_eq!(
            catalog.list_dictionary_bindings(A).unwrap(),
            vec![edited.id.clone()]
        );
    }
}

#[test]
fn v3_rest_api_upgrade_changes_only_untouched_integrations_and_keeps_receipts() {
    let fixture = DatabaseFixture::new();
    let old = fixture.bundled_v3();
    let integrations = old
        .iter()
        .find(|row| row.id == "common.it-integrations")
        .unwrap();
    assert_eq!(integrations.revision, 1);
    assert_eq!(integrations.terms.len(), 48);
    let frozen = assemble_dictionary_config(A, std::slice::from_ref(integrations)).unwrap();
    let frozen_json = serde_json::to_string_pretty(&frozen).unwrap();
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
            params![A, integrations.id],
        )
        .unwrap();
    connection.execute("INSERT INTO session_dictionary_configs(session_id,created_ms,payload) VALUES('v3-capture',?1,?2)", params![chrono::Utc::now().timestamp_millis(), frozen_json]).unwrap();
    let ordinary_before = fixture_payloads(&connection);
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 25);
    let upgraded = catalog
        .get_dictionary(A, &integrations.id)
        .unwrap()
        .unwrap();
    assert_eq!(upgraded.revision, 4);
    assert_eq!(upgraded.terms.len(), 49);
    assert!(upgraded.terms.iter().any(|term| term.id == "tech.rest-api"
        && term.canonical == "REST API"
        && term.priority == 100));
    for baseline in old.iter().filter(|row| row.id != integrations.id) {
        assert_eq!(
            catalog.get_dictionary(A, &baseline.id).unwrap(),
            Some(
                default_dictionaries()
                    .unwrap()
                    .into_iter()
                    .find(|incoming| incoming.id == baseline.id)
                    .unwrap()
            )
        );
    }
    assert_eq!(
        catalog.list_dictionary_bindings(A).unwrap(),
        vec![integrations.id.clone()]
    );
    assert_eq!(
        catalog.get_session_dictionary_config("v3-capture").unwrap(),
        Some(frozen)
    );
    assert_eq!(
        connection
            .query_row::<String, _, _>(
                "SELECT payload FROM session_dictionary_configs WHERE session_id='v3-capture'",
                [],
                |row| row.get(0)
            )
            .unwrap(),
        frozen_json
    );
    assert_eq!(fixture_payloads(&connection), ordinary_before);
    let backup_path = catalog.migration_backup_path().unwrap();
    assert!(backup_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains("pre-bundle-v7"));
    let backup = Connection::open(backup_path).unwrap();
    assert_eq!(
        backup
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(
        backup
            .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
            .unwrap(),
        9
    );
    assert_eq!(
        backup
            .query_row::<usize, _, _>("SELECT COUNT(*) FROM terminology_dictionaries", [], |row| {
                row.get(0)
            })
            .unwrap(),
        22
    );
    assert_eq!(
        backup
            .query_row::<String, _, _>(
                "SELECT payload FROM session_dictionary_configs WHERE session_id='v3-capture'",
                [],
                |row| row.get(0)
            )
            .unwrap(),
        frozen_json
    );
    assert_eq!(catalog.dictionary_bundle_updates().unwrap().len(), 35);
    assert!(!connection
        .query_row::<bool, _, _>(
            "SELECT EXISTS(SELECT 1 FROM dictionary_bundle_versions WHERE version=2)",
            [],
            |row| row.get(0)
        )
        .unwrap());
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(
        reopened.get_dictionary(A, &integrations.id).unwrap(),
        Some(upgraded)
    );
    assert_eq!(reopened.dictionary_bundle_updates().unwrap().len(), 35);
}

#[test]
fn v3_rest_api_upgrade_preserves_edited_and_deleted_packs_with_finite_candidate() {
    let fixture = DatabaseFixture::new();
    let old = fixture.bundled_v3();
    let mut edited = old
        .iter()
        .find(|row| row.id == "common.it-integrations")
        .unwrap()
        .clone();
    edited.revision += 1;
    edited.name = "My integrations".into();
    edited.terms[0].enabled = false;
    edited.terms[0].aliases.push("private alias".into());
    edited.terms[0].priority = -10;
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
            params![
                edited.id,
                edited.revision,
                serde_json::to_string(&edited).unwrap()
            ],
        )
        .unwrap();
    connection
        .execute(
            "DELETE FROM terminology_dictionaries WHERE id='common.lang-rust'",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
            params![A, edited.id],
        )
        .unwrap();
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(
        catalog.get_dictionary(A, &edited.id).unwrap(),
        Some(edited.clone())
    );
    assert!(catalog
        .get_dictionary(A, "common.lang-rust")
        .unwrap()
        .is_none());
    let candidate_id = "common.it-integrations.bundle-v4";
    let candidate = catalog.get_dictionary(A, candidate_id).unwrap().unwrap();
    assert_eq!(candidate.revision, 2);
    assert_eq!(
        candidate.terms,
        archived_dictionaries(4)
            .into_iter()
            .find(|row| row.id == edited.id)
            .unwrap()
            .terms
    );
    let latest_candidate = catalog
        .get_dictionary(A, "common.it-integrations.bundle-v5")
        .unwrap()
        .unwrap();
    assert_eq!(latest_candidate.revision, 3);
    assert_eq!(
        latest_candidate.terms,
        archived_dictionaries(5)
            .into_iter()
            .find(|row| row.id == edited.id)
            .unwrap()
            .terms
    );
    assert!(candidate
        .terms
        .iter()
        .any(|term| term.id == "tech.rest-api"));
    assert_eq!(
        catalog.list_dictionary_bindings(A).unwrap(),
        vec![edited.id.clone()]
    );
    assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 27);
    let notices = catalog.dictionary_bundle_updates().unwrap();
    assert_eq!(notices.len(), 35);
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(
        reopened.get_dictionary(A, &edited.id).unwrap(),
        Some(edited)
    );
    assert_eq!(
        reopened.get_dictionary(A, candidate_id).unwrap(),
        Some(candidate)
    );
    assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
}

#[test]
fn v3_rest_api_upgrade_respects_candidate_collision_and_catalog_capacity() {
    for full in [false, true] {
        let fixture = DatabaseFixture::new();
        let old = fixture.bundled_v3();
        let mut edited = old
            .iter()
            .find(|row| row.id == "common.it-integrations")
            .unwrap()
            .clone();
        edited.name = "Private integrations".into();
        edited.revision += 1;
        let connection = Connection::open(&fixture.path).unwrap();
        connection
            .execute(
                "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
                params![
                    edited.id,
                    edited.revision,
                    serde_json::to_string(&edited).unwrap()
                ],
            )
            .unwrap();
        if full {
            for index in 0..106 {
                let own = dictionary(
                    &format!("own.{index}"),
                    vec![term(&format!("own.term.{index}"), "Own", 1)],
                );
                connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,1,?2)", params![own.id, serde_json::to_string(&own).unwrap()]).unwrap();
            }
        } else {
            let collision = dictionary(
                "common.it-integrations.bundle-v4",
                vec![term("own.collision", "Own", 1)],
            );
            connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,1,?2)", params![collision.id, serde_json::to_string(&collision).unwrap()]).unwrap();
        }
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(catalog.get_dictionary(A, &edited.id).unwrap(), Some(edited));
        assert_eq!(
            catalog.list_dictionaries(A).unwrap().len(),
            if full { 128 } else { 28 }
        );
        assert_eq!(catalog.dictionary_bundle_updates().unwrap().len(), 35);
        if full {
            assert!(catalog
                .get_dictionary(A, "common.it-integrations.bundle-v4")
                .unwrap()
                .is_none());
            assert!(catalog
                .dictionary_bundle_updates()
                .unwrap()
                .iter()
                .any(|notice| notice.contains("128")));
        } else {
            assert_eq!(
                catalog
                    .get_dictionary(A, "common.it-integrations.bundle-v4")
                    .unwrap()
                    .unwrap()
                    .terms[0]
                    .id,
                "own.collision"
            );
        }
        let notices = catalog.dictionary_bundle_updates().unwrap();
        drop(catalog);
        let reopened = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
    }
}

#[test]
fn selected_general_and_integrations_preserve_multiword_hints_with_visible_budget_tradeoff() {
    let defaults = archived_dictionaries(4);
    let general = defaults
        .iter()
        .find(|row| row.id == "common.it-general")
        .unwrap()
        .clone();
    let integrations = defaults
        .iter()
        .find(|row| row.id == "common.it-integrations")
        .unwrap()
        .clone();
    let prior_integrations: Dictionary = serde_json::from_str(include_str!(
        "../../dictionaries/baselines/v3/common.it-integrations.json"
    ))
    .unwrap();
    let before = assemble_dictionary_config(A, &[general.clone(), prior_integrations]).unwrap();
    let after = assemble_dictionary_config(A, &[general.clone(), integrations.clone()]).unwrap();
    assert!(before.errors.is_empty() && after.errors.is_empty());
    assert_eq!(
        (
            before.keyterms.len(),
            before.utf8_bytes,
            before.omitted.len()
        ),
        (48, 400, 63)
    );
    assert_eq!(
        (after.keyterms.len(), after.utf8_bytes, after.omitted.len()),
        (48, 400, 64)
    );
    assert!(before.keyterms.iter().any(|term| term == "Rust"));
    assert!(before.keyterms.iter().any(|term| term == "API"));
    assert!(before
        .omitted
        .iter()
        .any(|term| term.canonical == "REST" && term.reason.contains("400")));
    assert!(!before.keyterms.iter().any(|term| term == "REST API"));
    for canonical in [
        "REST API",
        "Rust",
        "API",
        "Idempotency Key",
        "Transactional Outbox",
        "Protocol Buffers",
    ] {
        assert!(
            after.keyterms.iter().any(|term| term == canonical),
            "missing {canonical}"
        );
    }
    for canonical in ["REST", "HTTPS", "Hotfix"] {
        assert!(
            after.omitted.iter().any(|term| term.canonical == canonical),
            "missing exclusion {canonical}"
        );
    }
    assert!(before.keyterms.iter().any(|term| term == "HTTPS"));
    assert!(before.keyterms.iter().any(|term| term == "Hotfix"));
    let api = after
        .terms
        .iter()
        .find(|term| term.canonical == "API")
        .unwrap();
    assert!(api.selected);
    assert_eq!(
        api.origins
            .iter()
            .map(|origin| origin.dictionary_id.as_str())
            .collect::<Vec<_>>(),
        vec!["common.it-general", "common.it-integrations"]
    );
    assert_eq!(
        after
            .terms
            .iter()
            .find(|term| term.canonical == "REST API")
            .unwrap()
            .origins[0]
            .dictionary_id,
        integrations.id
    );
    assert_eq!(
        after,
        assemble_dictionary_config(A, &[integrations, general]).unwrap()
    );
}

#[test]
fn selected_general_integrations_and_rust_keep_each_domain_with_stable_exclusions() {
    let defaults = archived_dictionaries(5);
    let general = defaults
        .iter()
        .find(|row| row.id == "common.it-general")
        .unwrap()
        .clone();
    let integrations = defaults
        .iter()
        .find(|row| row.id == "common.it-integrations")
        .unwrap()
        .clone();
    let rust = defaults
        .iter()
        .find(|row| row.id == "common.lang-rust")
        .unwrap()
        .clone();
    let triple =
        assemble_dictionary_config(A, &[general.clone(), integrations.clone(), rust.clone()])
            .unwrap();
    assert!(triple.errors.is_empty());
    assert_eq!(
        (
            triple.keyterms.len(),
            triple.utf8_bytes,
            triple.omitted.len()
        ),
        (50, 399, 111)
    );
    for (dictionary_id, minimum) in [(&general.id, 24), (&integrations.id, 16), (&rust.id, 14)] {
        let selected = triple
            .terms
            .iter()
            .filter(|term| {
                term.selected
                    && term
                        .origins
                        .iter()
                        .any(|origin| &origin.dictionary_id == dictionary_id)
            })
            .count();
        assert!(
            selected >= minimum,
            "{dictionary_id} contributed only {selected} selected hints"
        );
    }
    for canonical in [
        "REST API",
        "Rust",
        "API",
        "borrow checker",
        "Idempotency Key",
        "Transactional Outbox",
    ] {
        assert!(
            triple.keyterms.iter().any(|term| term == canonical),
            "missing {canonical}"
        );
    }
    assert_eq!(
        triple
            .terms
            .iter()
            .find(|term| term.canonical == "Rust")
            .unwrap()
            .origins
            .len(),
        2
    );
    assert!(triple
        .omitted
        .iter()
        .any(|term| term.canonical == "REST" && term.reason.contains("50")));
    assert_eq!(
        triple,
        assemble_dictionary_config(A, &[rust.clone(), general, integrations.clone()]).unwrap()
    );

    let specialist_pair =
        assemble_dictionary_config(A, &[integrations.clone(), rust.clone()]).unwrap();
    assert_eq!(
        (
            specialist_pair.keyterms.len(),
            specialist_pair.utf8_bytes,
            specialist_pair.omitted.len()
        ),
        (43, 400, 56)
    );
    for canonical in [
        "REST API",
        "Rust",
        "API",
        "Rust async/await",
        "Idempotency Key",
    ] {
        assert!(
            specialist_pair
                .keyterms
                .iter()
                .any(|term| term == canonical),
            "missing {canonical}"
        );
    }
    assert!(
        specialist_pair
            .terms
            .iter()
            .filter(|term| term.selected
                && term
                    .origins
                    .iter()
                    .any(|origin| origin.dictionary_id == integrations.id))
            .count()
            >= 24
    );
    assert!(
        specialist_pair
            .terms
            .iter()
            .filter(|term| term.selected
                && term
                    .origins
                    .iter()
                    .any(|origin| origin.dictionary_id == rust.id))
            .count()
            >= 19
    );
    assert_eq!(
        specialist_pair,
        assemble_dictionary_config(A, &[rust, integrations]).unwrap()
    );
}

#[test]
fn v2_full_catalog_keeps_user_rows_and_records_finite_specialist_capacity_notices() {
    let fixture = DatabaseFixture::new();
    fixture.bundled_v2();
    let connection = Connection::open(&fixture.path).unwrap();
    for index in 0..117 {
        let own = dictionary(
            &format!("own.{index}"),
            vec![term(&format!("own.term.{index}"), "Own", 1)],
        );
        connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,1,?2)", params![own.id, serde_json::to_string(&own).unwrap()]).unwrap();
    }
    let notices;
    {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 128);
        notices = catalog.dictionary_bundle_updates().unwrap();
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.contains("128 словарей"))
                .count(),
            14
        );
        catalog.delete_dictionary(A, "own.0", 1).unwrap();
    }
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 127);
    assert_eq!(catalog.dictionary_bundle_updates().unwrap(), notices);
    assert!(catalog
        .get_dictionary(A, "common.it-integrations")
        .unwrap()
        .is_none());
    for index in 1..117 {
        assert_eq!(
            catalog
                .get_dictionary(A, &format!("own.{index}"))
                .unwrap()
                .unwrap()
                .terms[0]
                .canonical,
            "Own"
        );
    }
}

#[test]
fn v2_failed_specialist_upgrade_rolls_back_additions_and_ledger_with_consistent_backup() {
    let fixture = DatabaseFixture::new();
    let baselines = fixture.bundled_v2();
    let connection = Connection::open(&fixture.path).unwrap();
    connection.execute_batch("CREATE TRIGGER refuse_specialist BEFORE INSERT ON terminology_dictionaries WHEN NEW.id='common.lang-python' BEGIN SELECT RAISE(ABORT,'fixture refusal'); END;").unwrap();
    assert!(Store::open_catalog(&fixture.path).is_err());
    assert_eq!(
        connection
            .query_row::<usize, _, _>("SELECT COUNT(*) FROM terminology_dictionaries", [], |row| {
                row.get(0)
            })
            .unwrap(),
        11
    );
    assert!(!connection
        .query_row::<bool, _, _>(
            "SELECT EXISTS(SELECT 1 FROM dictionary_bundle_versions WHERE version=3)",
            [],
            |row| row.get(0)
        )
        .unwrap());
    for baseline in baselines {
        let payload = connection
            .query_row::<String, _, _>(
                "SELECT payload FROM terminology_dictionaries WHERE id=?1",
                [&baseline.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Dictionary>(&payload).unwrap(),
            baseline
        );
    }
    let backup = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("pre-bundle-v7")
        })
        .unwrap()
        .path();
    let snapshot = Connection::open(backup).unwrap();
    assert_eq!(
        snapshot
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(
        snapshot
            .query_row::<usize, _, _>("SELECT COUNT(*) FROM terminology_dictionaries", [], |row| {
                row.get(0)
            })
            .unwrap(),
        11
    );
}

fn bundle_versions(connection: &Connection) -> Vec<u32> {
    connection
        .prepare("SELECT version FROM dictionary_bundle_versions ORDER BY version")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn bundle_notices(connection: &Connection, version: u32) -> Vec<(String, String)> {
    connection.prepare("SELECT dictionary_id,status FROM dictionary_bundle_updates WHERE bundle_version=?1 ORDER BY dictionary_id").unwrap()
        .query_map([version], |row| Ok((row.get(0)?, row.get(1)?))).unwrap().collect::<rusqlite::Result<_>>().unwrap()
}

fn dictionary_payloads(connection: &Connection) -> Vec<(String, u32, String)> {
    connection
        .prepare("SELECT id,revision,payload FROM terminology_dictionaries ORDER BY id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn write_fixture_dictionary(connection: &Connection, dictionary: &Dictionary) -> String {
    let raw = serde_json::to_string_pretty(dictionary).unwrap();
    connection
        .execute(
            "UPDATE terminology_dictionaries SET revision=?2,payload=?3 WHERE id=?1",
            params![dictionary.id, dictionary.revision, raw],
        )
        .unwrap();
    raw
}

#[test]
fn v5_alias_reconnect_changes_only_three_revisions_without_changing_terms_or_provider_hints() {
    let old = archived_dictionaries(4);
    let current = archived_dictionaries(5);
    assert_eq!(old.len(), 22);
    assert_eq!(current.len(), 22);
    let revisions = BTreeMap::from([
        ("common.it-general", 3),
        ("common.it-integrations", 3),
        ("common.it-architecture", 2),
    ]);
    for (before, after) in old.iter().zip(&current) {
        assert_eq!(before.id, after.id);
        let mut without_new_aliases = after.clone();
        without_new_aliases.revision = before.revision;
        assert_eq!(before.terms.len(), after.terms.len());
        for (before_term, after_term) in before.terms.iter().zip(&mut without_new_aliases.terms) {
            if before_term.id == "tech.rest" {
                assert_eq!(after_term.aliases, vec!["рест", "рэст"]);
            } else if before_term.id == "tech.rest-api" {
                assert_eq!(
                    after_term.aliases,
                    vec!["рест апи", "рест эй пи ай", "рэст апи", "рэст  эй пи ай"]
                );
            } else {
                assert_eq!(before_term.aliases, after_term.aliases);
            }
            after_term.aliases = before_term.aliases.clone();
        }
        assert_eq!(
            &without_new_aliases, before,
            "unrelated shipped field changed in {}",
            before.id
        );
        assert_eq!(
            after.revision,
            revisions
                .get(after.id.as_str())
                .copied()
                .unwrap_or(before.revision)
        );
        let old_config = assemble_dictionary_config(A, std::slice::from_ref(before)).unwrap();
        let new_config = assemble_dictionary_config(A, std::slice::from_ref(after)).unwrap();
        assert_eq!(old_config.keyterms, new_config.keyterms);
        assert_eq!(old_config.utf8_bytes, new_config.utf8_bytes);
    }
    let all = assemble_dictionary_config(A, &current).unwrap();
    assert!(all.errors.is_empty(), "{:?}", all.errors);
    assert_eq!(all.terms.len(), 909);
    let provenance: serde_json::Value = serde_json::from_str(include_str!(
        "../../dictionaries/baselines/v5/bundled-provenance.json"
    ))
    .unwrap();
    assert_eq!(provenance["bundleVersion"], 5);
    let integrations = current
        .iter()
        .find(|row| row.id == "common.it-integrations")
        .unwrap();
    let store = setup();
    let portable = store.export_dictionary(A, &integrations.id).unwrap();
    assert_eq!(
        serde_json::from_str::<Dictionary>(&portable).unwrap(),
        default_dictionaries()
            .unwrap()
            .into_iter()
            .find(|row| row.id == integrations.id)
            .unwrap()
    );
    assert!(portable.contains("рэст  эй пи ай"));
}

#[test]
fn fresh_v7_catalog_seeds_only_current_bundle_once_and_keeps_all_packs_disconnected() {
    let fixture = DatabaseFixture::new();
    {
        let store = Store::open(&fixture.path).unwrap();
        store.register_dictionary_project(A, "Fixture A").unwrap();
        assert!(store.migration_backup_path().is_none());
        assert!(store.list_dictionary_bindings(A).unwrap().is_empty());
        assert_eq!(store.list_dictionaries(A).unwrap().len(), 25);
    }
    let connection = Connection::open(&fixture.path).unwrap();
    assert_eq!(bundle_versions(&connection), vec![7]);
    assert_eq!(bundle_notices(&connection, 7).len(), 25);
    assert!(bundle_notices(&connection, 7)
        .iter()
        .all(|(_, status)| status == "added"));
    let before = dictionary_payloads(&connection);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(dictionary_payloads(&connection), before);
    assert_eq!(bundle_versions(&connection), vec![7]);
}

#[test]
fn v4_to_v5_updates_only_three_untouched_packs_preserving_raw_history_bindings_and_frozen_receipt()
{
    let fixture = DatabaseFixture::new();
    fixture.legacy(6, true);
    let old = fixture.bundled_v4();
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "UPDATE chat_messages SET status='running' WHERE role='assistant'",
            [],
        )
        .unwrap();
    let selected = old
        .iter()
        .filter(|row| {
            [
                "common.it-general",
                "common.it-integrations",
                "common.it-architecture",
            ]
            .contains(&row.id.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    let frozen = assemble_dictionary_config(A, &selected).unwrap();
    let frozen_raw = serde_json::to_string_pretty(&frozen).unwrap();
    for project in [A, B] {
        for row in &selected {
            connection
                .execute(
                    "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
                    params![project, row.id],
                )
                .unwrap();
        }
    }
    connection.execute("INSERT INTO session_dictionary_configs(session_id,created_ms,payload) VALUES('frozen-v4-aliases',?1,?2)", params![chrono::Utc::now().timestamp_millis(), frozen_raw]).unwrap();
    let before = fixture_payloads(&connection);
    let before_dictionaries = dictionary_payloads(&connection);
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(
        bundle_versions(&connection),
        vec![4, 5, 6, 7],
        "ledger4 must not rerun historical2/3"
    );
    assert_eq!(
        bundle_notices(&connection, 5),
        vec![
            ("common.it-architecture".into(), "updated".into()),
            ("common.it-general".into(), "updated".into()),
            ("common.it-integrations".into(), "updated".into()),
        ]
    );
    for incoming in default_dictionaries().unwrap() {
        assert_eq!(
            catalog.get_dictionary(A, &incoming.id).unwrap(),
            Some(incoming)
        );
    }
    // Every shipped pack now has a newer revision, including those unchanged in v5.
    for previous in &old {
        let updated = catalog.get_dictionary(A, &previous.id).unwrap().unwrap();
        assert!(updated.revision > previous.revision);
    }
    for project in [A, B] {
        assert_eq!(
            catalog.list_dictionary_bindings(project).unwrap(),
            selected
                .iter()
                .map(|row| row.id.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        );
    }
    assert_eq!(
        catalog
            .get_session_dictionary_config("frozen-v4-aliases")
            .unwrap(),
        Some(frozen)
    );
    assert_eq!(connection.query_row::<String,_,_>("SELECT payload FROM session_dictionary_configs WHERE session_id='frozen-v4-aliases'", [], |row| row.get(0)).unwrap(), frozen_raw);
    assert_eq!(fixture_payloads(&connection), before);
    let backup_path = catalog.migration_backup_path().unwrap();
    assert!(backup_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains("pre-bundle-v7"));
    let backup = Connection::open(backup_path).unwrap();
    assert_eq!(
        backup
            .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
            .unwrap(),
        9
    );
    assert_eq!(
        backup
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(bundle_versions(&backup), vec![4]);
    assert_eq!(dictionary_payloads(&backup), before_dictionaries);
    assert_eq!(fixture_payloads(&backup), before);
    assert_eq!(backup.query_row::<String,_,_>("SELECT payload FROM session_dictionary_configs WHERE session_id='frozen-v4-aliases'", [], |row| row.get(0)).unwrap(), frozen_raw);
    let notices = catalog.dictionary_bundle_updates().unwrap();
    let upgraded = dictionary_payloads(&connection);
    drop(catalog);
    for _ in 0..2 {
        let reopened = Store::open_catalog(&fixture.path).unwrap();
        assert!(reopened.migration_backup_path().is_none());
        assert_eq!(dictionary_payloads(&connection), upgraded);
        assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
        assert_eq!(fixture_payloads(&connection), before);
    }
}

#[test]
fn v4_edited_general_and_integrations_keep_raw_overrides_and_get_disconnected_v5_candidates() {
    let fixture = DatabaseFixture::new();
    let old = fixture.bundled_v4();
    let connection = Connection::open(&fixture.path).unwrap();
    let mut edited = Vec::new();
    for before in old
        .iter()
        .filter(|row| ["common.it-general", "common.it-integrations"].contains(&row.id.as_str()))
    {
        let mut own = before.clone();
        own.revision += 10;
        own.name = format!("Private {}", own.id);
        own.description = Some("Keep my local metadata".into());
        own.terms[0].enabled = false;
        own.terms[0].priority = -100;
        own.terms[0].aliases.push("private spelling".into());
        own.terms.reverse();
        let raw = write_fixture_dictionary(&connection, &own);
        for project in [A, B] {
            connection
                .execute(
                    "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
                    params![project, own.id],
                )
                .unwrap();
        }
        edited.push((own, raw));
    }
    let mut prior_candidate = old
        .iter()
        .find(|row| row.id == "common.it-integrations")
        .unwrap()
        .clone();
    prior_candidate.id.push_str(".bundle-v4");
    let prior_raw = serde_json::to_string_pretty(&prior_candidate).unwrap();
    connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,?2,?3)", params![prior_candidate.id, prior_candidate.revision, prior_raw]).unwrap();
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 31);
    for (own, raw) in &edited {
        assert_eq!(
            catalog.get_dictionary(A, &own.id).unwrap(),
            Some(own.clone())
        );
        assert_eq!(
            connection
                .query_row::<String, _, _>(
                    "SELECT payload FROM terminology_dictionaries WHERE id=?1",
                    [&own.id],
                    |row| row.get(0)
                )
                .unwrap(),
            *raw
        );
        let candidate = catalog
            .get_dictionary(A, &format!("{}.bundle-v5", own.id))
            .unwrap()
            .unwrap();
        let incoming = archived_dictionaries(5)
            .into_iter()
            .find(|row| row.id == own.id)
            .unwrap();
        assert_eq!(candidate.terms, incoming.terms);
        assert_eq!(candidate.revision, 3);
        assert!(catalog
            .dictionary_dependencies(&candidate.id)
            .unwrap()
            .is_empty());
    }
    assert_eq!(
        catalog.get_dictionary(A, &prior_candidate.id).unwrap(),
        Some(prior_candidate.clone())
    );
    assert_eq!(
        connection
            .query_row::<String, _, _>(
                "SELECT payload FROM terminology_dictionaries WHERE id=?1",
                [&prior_candidate.id],
                |row| row.get(0)
            )
            .unwrap(),
        prior_raw
    );
    let expected_bindings: Vec<String> =
        vec!["common.it-general".into(), "common.it-integrations".into()];
    for project in [A, B] {
        assert_eq!(
            catalog.list_dictionary_bindings(project).unwrap(),
            expected_bindings
        );
    }
    let before = dictionary_payloads(&connection);
    let notices = catalog.dictionary_bundle_updates().unwrap();
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(dictionary_payloads(&connection), before);
    assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
}

#[test]
fn v4_deleted_changed_and_unchanged_packs_stay_absent_without_candidates_or_reseeding() {
    let fixture = DatabaseFixture::new();
    fixture.bundled_v4();
    let connection = Connection::open(&fixture.path).unwrap();
    for id in [
        "common.it-general",
        "common.it-integrations",
        "common.lang-rust",
    ] {
        connection
            .execute("DELETE FROM terminology_dictionaries WHERE id=?1", [id])
            .unwrap();
    }
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(catalog.list_dictionaries(A).unwrap().len(), 22);
    for id in [
        "common.it-general",
        "common.it-integrations",
        "common.lang-rust",
    ] {
        assert!(catalog.get_dictionary(A, id).unwrap().is_none());
        assert!(catalog
            .get_dictionary(A, &format!("{id}.bundle-v5"))
            .unwrap()
            .is_none());
    }
    assert_eq!(
        bundle_notices(&connection, 5),
        vec![
            ("common.it-architecture".into(), "updated".into()),
            ("common.it-general".into(), "deleted".into()),
            ("common.it-integrations".into(), "deleted".into()),
        ]
    );
    let before = dictionary_payloads(&connection);
    let notices = catalog.dictionary_bundle_updates().unwrap();
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(dictionary_payloads(&connection), before);
    assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
}

#[test]
fn v5_candidate_collisions_and_full_catalog_preserve_user_rows_and_do_not_retry_on_reopen() {
    for full in [false, true] {
        let fixture = DatabaseFixture::new();
        let old = fixture.bundled_v4();
        let connection = Connection::open(&fixture.path).unwrap();
        for before in old.iter().filter(|row| {
            ["common.it-general", "common.it-integrations"].contains(&row.id.as_str())
        }) {
            let mut own = before.clone();
            own.name = format!("Private {}", own.id);
            own.revision += 1;
            write_fixture_dictionary(&connection, &own);
        }
        let user_rows = if full {
            (0..106)
                .map(|i| {
                    dictionary(
                        &format!("own.v5.{i}"),
                        vec![term(&format!("own.v5.term.{i}"), "Own", 1)],
                    )
                })
                .collect::<Vec<_>>()
        } else {
            [
                "common.it-general.bundle-v5",
                "common.it-integrations.bundle-v5",
            ]
            .into_iter()
            .map(|id| dictionary(id, vec![term("own.v5.collision", "Own", 1)]))
            .collect()
        };
        for own in &user_rows {
            connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,?2,?3)", params![own.id, own.revision, serde_json::to_string(own).unwrap()]).unwrap();
        }
        let before = dictionary_payloads(&connection);
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(
            catalog.list_dictionaries(A).unwrap().len(),
            if full { 128 } else { 30 }
        );
        let expected_status = if full { "capacity" } else { "collision" };
        assert_eq!(
            bundle_notices(&connection, 5),
            vec![
                ("common.it-architecture".into(), "updated".into()),
                ("common.it-general".into(), expected_status.into()),
                ("common.it-integrations".into(), expected_status.into()),
            ]
        );
        for (id, revision, raw) in before.iter().filter(|(id, _, _)| {
            !old.iter().any(|row| row.id == *id)
                || matches!(id.as_str(), "common.it-general" | "common.it-integrations")
        }) {
            let after: (u32, String) = connection
                .query_row(
                    "SELECT revision,payload FROM terminology_dictionaries WHERE id=?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(after, (*revision, raw.clone()));
        }
        let notices = catalog.dictionary_bundle_updates().unwrap();
        catalog
            .delete_dictionary(A, &user_rows[0].id, user_rows[0].revision)
            .unwrap();
        let after_delete = dictionary_payloads(&connection);
        drop(catalog);
        let reopened = Store::open_catalog(&fixture.path).unwrap();
        assert!(reopened.migration_backup_path().is_none());
        assert_eq!(dictionary_payloads(&connection), after_delete);
        assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
    }
}

#[test]
fn failed_v5_update_rolls_back_all_dictionary_mutations_and_ledger_with_consistent_schema6_backup()
{
    let fixture = DatabaseFixture::new();
    fixture.legacy(6, false);
    fixture.bundled_v4();
    let connection = Connection::open(&fixture.path).unwrap();
    let before = dictionary_payloads(&connection);
    let ordinary = fixture_payloads(&connection);
    let previous_backups = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .collect::<std::collections::BTreeSet<_>>();
    connection.execute_batch("CREATE TRIGGER refuse_v5 BEFORE UPDATE ON terminology_dictionaries WHEN NEW.id='common.it-integrations' BEGIN SELECT RAISE(ABORT,'fixture v5 refusal'); END;").unwrap();
    assert!(Store::open_catalog(&fixture.path).is_err());
    assert_eq!(dictionary_payloads(&connection), before);
    assert_eq!(bundle_versions(&connection), vec![4]);
    assert!(bundle_notices(&connection, 5).is_empty());
    assert_eq!(fixture_payloads(&connection), ordinary);
    assert_eq!(
        connection
            .query_row::<u32, _, _>("PRAGMA user_version", [], |row| row.get(0))
            .unwrap(),
        9
    );
    let backup = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .find(|entry| {
            !previous_backups.contains(&entry.path())
                && entry
                    .file_name()
                    .to_string_lossy()
                    .contains("pre-bundle-v7")
        })
        .unwrap()
        .path();
    let snapshot = Connection::open(backup).unwrap();
    assert_eq!(
        snapshot
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
    assert_eq!(dictionary_payloads(&snapshot), before);
    assert_eq!(bundle_versions(&snapshot), vec![4]);
    assert_eq!(fixture_payloads(&snapshot), ordinary);
    connection.execute_batch("DROP TRIGGER refuse_v5").unwrap();
    let upgraded = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(bundle_versions(&connection), vec![4, 5, 6, 7]);
    assert_eq!(bundle_notices(&connection, 5).len(), 3);
    assert_eq!(upgraded.list_dictionaries(A).unwrap().len(), 25);
    assert_eq!(fixture_payloads(&connection), ordinary);
}

#[test]
fn v6_source_inventory_preserves_distinct_ids_exact_v5_definitions_and_rest_aliases() {
    let old = archived_dictionaries(5);
    let current = archived_dictionaries(6);
    assert_eq!(old.len(), 22);
    assert_eq!(current.len(), 25);
    let old_terms: BTreeMap<_, _> = old
        .iter()
        .flat_map(|row| &row.terms)
        .map(|term| (&term.id, term))
        .collect();
    let mut current_terms = BTreeMap::new();
    for row in &current {
        for term in &row.terms {
            if let Some(previous) = current_terms.insert(&term.id, term) {
                assert_eq!(previous, term, "shared definition differs: {}", term.id);
            }
        }
    }
    assert_eq!(current_terms, old_terms);
    let provenance: serde_json::Value = serde_json::from_str(include_str!(
        "../../dictionaries/baselines/v6/bundled-provenance.json"
    ))
    .unwrap();
    assert_eq!(provenance["bundleVersion"], 6);
    let sources = provenance["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 10);
    for source in sources {
        let id = source["dictionaryId"].as_str().unwrap();
        let pack = current.iter().find(|row| row.id == id).unwrap();
        assert_eq!(source["destinations"], json!([id]));
        assert_eq!(source["title"], pack.name);
    }
    let languages = current
        .iter()
        .find(|row| row.id == "common.programming-languages")
        .unwrap();
    assert_eq!(languages.terms.len(), 12);
    for id in ["common.it-general", "common.it-development"] {
        let pack = current.iter().find(|row| row.id == id).unwrap();
        assert!(pack.terms.iter().all(|term| !languages
            .terms
            .iter()
            .any(|language| language.id == term.id)));
    }
    let general = current
        .iter()
        .find(|row| row.id == "common.it-general")
        .unwrap();
    assert_eq!(general.name, "IT: общие понятия");
    assert!(general.terms.iter().any(|term| term.canonical == "SQL"));
    let config = assemble_dictionary_config(A, &current).unwrap();
    assert!(config.errors.is_empty());
    assert_eq!(config.dictionaries.len(), 25);
    assert_eq!(config.terms.len(), 909);
}

#[test]
fn v5_to_v6_pristine_upgrade_preserves_raw_history_bindings_pins_and_frozen_receipt() {
    let fixture = DatabaseFixture::new();
    fixture.legacy(6, true);
    let old = fixture.bundled_version(5);
    let connection = Connection::open(&fixture.path).unwrap();
    let general = old
        .iter()
        .find(|row| row.id == "common.it-general")
        .unwrap();
    let frozen = assemble_dictionary_config(A, std::slice::from_ref(general)).unwrap();
    let frozen_raw = serde_json::to_string_pretty(&frozen).unwrap();
    let preferences = "{\n  \"pinned\": true, \"ownPreference\": \"keep\"\n}";
    connection
        .execute(
            "INSERT OR REPLACE INTO chat_preferences(chat_id,payload) SELECT id,?1 FROM chats",
            [preferences],
        )
        .unwrap();
    for project in [A, B] {
        connection
            .execute(
                "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
                params![project, general.id],
            )
            .unwrap();
    }
    connection.execute("INSERT INTO session_dictionary_configs(session_id,created_ms,payload) VALUES('frozen-v5-v6',?1,?2)", params![chrono::Utc::now().timestamp_millis(), frozen_raw]).unwrap();
    let before = fixture_payloads(&connection);
    let old_payloads = dictionary_payloads(&connection);
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(bundle_versions(&connection), vec![5, 6, 7]);
    assert_eq!(
        bundle_notices(&connection, 6),
        vec![
            ("common.ai-agents".into(), "added".into()),
            ("common.ai-general".into(), "added".into()),
            ("common.it-development".into(), "updated".into()),
            ("common.it-general".into(), "updated".into()),
            ("common.programming-languages".into(), "added".into()),
            (
                "common.programming-languages.selection".into(),
                "selection".into()
            ),
        ]
    );
    for project in [A, B] {
        assert_eq!(
            catalog.list_dictionary_bindings(project).unwrap(),
            vec![general.id.clone()]
        );
    }
    for incoming in default_dictionaries().unwrap() {
        assert_eq!(
            catalog.get_dictionary(A, &incoming.id).unwrap(),
            Some(incoming)
        );
    }
    assert_eq!(fixture_payloads(&connection), before);
    assert_eq!(
        connection
            .query_row::<String, _, _>(
                "SELECT payload FROM session_dictionary_configs WHERE session_id='frozen-v5-v6'",
                [],
                |row| row.get(0)
            )
            .unwrap(),
        frozen_raw
    );
    assert_eq!(
        catalog
            .get_session_dictionary_config("frozen-v5-v6")
            .unwrap(),
        Some(frozen)
    );
    let backup = Connection::open(catalog.migration_backup_path().unwrap()).unwrap();
    assert_eq!(dictionary_payloads(&backup), old_payloads);
    assert_eq!(fixture_payloads(&backup), before);
    assert_eq!(bundle_versions(&backup), vec![5]);
    assert_eq!(
        backup
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
    let upgraded = dictionary_payloads(&connection);
    let notices = catalog.dictionary_bundle_updates().unwrap();
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(dictionary_payloads(&connection), upgraded);
    assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
}

#[test]
fn v6_edited_source_keeps_exact_raw_payload_and_candidate_disconnected() {
    let fixture = DatabaseFixture::new();
    let old = fixture.bundled_version(5);
    let connection = Connection::open(&fixture.path).unwrap();
    let mut own = old
        .iter()
        .find(|row| row.id == "common.it-general")
        .unwrap()
        .clone();
    own.revision += 7;
    own.name = "Renamed source by user".into();
    own.description = Some("User source metadata".into());
    own.terms.remove(0);
    own.terms[0].enabled = false;
    own.terms.reverse();
    let raw = write_fixture_dictionary(&connection, &own);
    connection
        .execute(
            "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
            params![A, own.id],
        )
        .unwrap();
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(
        catalog.get_dictionary(A, &own.id).unwrap(),
        Some(own.clone())
    );
    assert_eq!(
        connection
            .query_row::<String, _, _>(
                "SELECT payload FROM terminology_dictionaries WHERE id=?1",
                [&own.id],
                |row| row.get(0)
            )
            .unwrap(),
        raw
    );
    let candidate = catalog
        .get_dictionary(A, "common.it-general.bundle-v6")
        .unwrap()
        .unwrap();
    assert_eq!(candidate.revision, 4);
    assert_eq!(candidate.terms, archived_dictionaries(6).remove(0).terms);
    assert!(catalog
        .dictionary_dependencies(&candidate.id)
        .unwrap()
        .is_empty());
    assert_eq!(catalog.list_dictionary_bindings(A).unwrap(), vec![own.id]);
    assert!(catalog
        .dictionary_dependencies("common.programming-languages")
        .unwrap()
        .is_empty());
}

#[test]
fn v6_deleted_source_is_inventory_only_until_explicit_preview_and_import() {
    let fixture = DatabaseFixture::new();
    fixture.bundled_version(5);
    let connection = Connection::open(&fixture.path).unwrap();
    connection
        .execute(
            "DELETE FROM terminology_dictionaries WHERE id='common.it-general'",
            [],
        )
        .unwrap();
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert!(catalog
        .get_dictionary(A, "common.it-general")
        .unwrap()
        .is_none());
    assert!(catalog
        .get_dictionary(A, "common.it-general.bundle-v6")
        .unwrap()
        .is_none());
    assert!(
        bundle_notices(&connection, 6).contains(&("common.it-general".into(), "deleted".into()))
    );
    let inventory = default_dictionaries().unwrap();
    let source = inventory
        .iter()
        .find(|row| row.id == "common.it-general")
        .unwrap();
    let json = serde_json::to_string(source).unwrap();
    let preview = catalog.preview_dictionary_import(A, &json).unwrap();
    assert!(preview.can_import);
    assert_eq!(preview.existing_revision, None);
    assert!(catalog.get_dictionary(A, &source.id).unwrap().is_none());
    let restored = catalog.import_dictionary(A, &json, None).unwrap();
    assert_eq!(restored, *source);
    assert!(catalog.list_dictionary_bindings(A).unwrap().is_empty());
}

#[test]
fn sole_origin_deletion_changes_next_capture_hints_but_retains_frozen_capture() {
    let store = setup();
    let saved = store
        .save_dictionary(
            A,
            &dictionary(
                "own.sole",
                vec![term("own.sole.term", "SyntheticUniqueHint", 100)],
            ),
            None,
        )
        .unwrap();
    store
        .set_dictionary_bindings(A, std::slice::from_ref(&saved.id))
        .unwrap();
    let applied = store.effective_dictionary_config(A).unwrap();
    store
        .save_session_dictionary_config("own.applied.capture", &applied)
        .unwrap();
    let mut edited = saved.clone();
    edited.terms.clear();
    store
        .save_dictionary(A, &edited, Some(saved.revision))
        .unwrap();
    let next = store.effective_dictionary_config(A).unwrap();
    assert!(next.keyterms.is_empty());
    assert!(next.terms.is_empty());
    assert_eq!(applied.keyterms, vec!["SyntheticUniqueHint"]);
    assert_eq!(
        store
            .get_session_dictionary_config("own.applied.capture")
            .unwrap(),
        Some(applied)
    );
}

#[test]
fn removed_term_keeps_other_pack_origin_when_same_canonical_is_still_connected() {
    let store = setup();
    let first = store
        .save_dictionary(
            A,
            &dictionary(
                "own.first",
                vec![term("own.first.term", "SyntheticSharedHint", 100)],
            ),
            None,
        )
        .unwrap();
    let second = store
        .save_dictionary(
            A,
            &dictionary(
                "own.second",
                vec![term("own.second.term", "SyntheticSharedHint", 90)],
            ),
            None,
        )
        .unwrap();
    store
        .set_dictionary_bindings(A, &[first.id.clone(), second.id.clone()])
        .unwrap();
    let applied = store.effective_dictionary_config(A).unwrap();
    assert_eq!(applied.terms[0].origins.len(), 2);
    let mut edited = first.clone();
    edited.terms.clear();
    store
        .save_dictionary(A, &edited, Some(first.revision))
        .unwrap();
    let next = store.effective_dictionary_config(A).unwrap();
    assert_eq!(next.keyterms, vec!["SyntheticSharedHint"]);
    assert_eq!(next.terms[0].origins.len(), 1);
    assert_eq!(next.terms[0].origins[0].dictionary_id, second.id);
    assert_eq!(applied.terms[0].origins.len(), 2);
}

#[test]
fn v6_candidate_collision_and_capacity_never_overwrite_or_retry_user_rows() {
    for full in [false, true] {
        let fixture = DatabaseFixture::new();
        let old = fixture.bundled_version(5);
        let connection = Connection::open(&fixture.path).unwrap();
        let mut own = old
            .iter()
            .find(|row| row.id == "common.it-general")
            .unwrap()
            .clone();
        own.name = "User general pack".into();
        own.revision += 1;
        let raw = write_fixture_dictionary(&connection, &own);
        let user_rows = if full {
            (0..106)
                .map(|index| {
                    dictionary(
                        &format!("own.capacity.{index}"),
                        vec![term(&format!("own.capacity.term.{index}"), "Own", 1)],
                    )
                })
                .collect::<Vec<_>>()
        } else {
            [
                "common.it-general.bundle-v6",
                "common.ai-agents",
                "common.programming-languages",
            ]
            .into_iter()
            .map(|id| dictionary(id, vec![term("own.collision", "Own", 1)]))
            .collect()
        };
        for row in &user_rows {
            connection.execute("INSERT INTO terminology_dictionaries(id,scope,project_id,revision,payload) VALUES(?1,'common',NULL,?2,?3)", params![row.id, row.revision, serde_json::to_string(row).unwrap()]).unwrap();
        }
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(
            catalog.get_dictionary(A, &own.id).unwrap(),
            Some(own.clone())
        );
        assert_eq!(
            connection
                .query_row::<String, _, _>(
                    "SELECT payload FROM terminology_dictionaries WHERE id=?1",
                    [&own.id],
                    |row| row.get(0)
                )
                .unwrap(),
            raw
        );
        for row in &user_rows {
            assert_eq!(
                catalog.get_dictionary(A, &row.id).unwrap(),
                Some(row.clone())
            );
        }
        let status = if full { "capacity" } else { "collision" };
        assert!(bundle_notices(&connection, 6).contains(&(own.id.clone(), status.into())));
        let notices = catalog.dictionary_bundle_updates().unwrap();
        catalog
            .delete_dictionary(A, &user_rows[0].id, user_rows[0].revision)
            .unwrap();
        let before = dictionary_payloads(&connection);
        drop(catalog);
        let reopened = Store::open_catalog(&fixture.path).unwrap();
        assert!(reopened.migration_backup_path().is_none());
        assert_eq!(dictionary_payloads(&connection), before);
        assert_eq!(reopened.dictionary_bundle_updates().unwrap(), notices);
    }
}

#[test]
fn failed_v6_bundle_migration_rolls_back_source_recovery_and_keeps_consistent_backup() {
    let fixture = DatabaseFixture::new();
    fixture.bundled_version(5);
    let connection = Connection::open(&fixture.path).unwrap();
    let before = dictionary_payloads(&connection);
    connection.execute_batch("CREATE TRIGGER refuse_v6 BEFORE INSERT ON terminology_dictionaries WHEN NEW.id='common.programming-languages' BEGIN SELECT RAISE(ABORT,'fixture v6 refusal'); END;").unwrap();
    assert!(Store::open_catalog(&fixture.path).is_err());
    assert_eq!(dictionary_payloads(&connection), before);
    assert_eq!(bundle_versions(&connection), vec![5]);
    assert!(bundle_notices(&connection, 6).is_empty());
    let backup = std::fs::read_dir(&fixture.directory)
        .unwrap()
        .filter_map(std::result::Result::ok)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("pre-bundle-v7")
        })
        .unwrap()
        .path();
    let snapshot = Connection::open(backup).unwrap();
    assert_eq!(dictionary_payloads(&snapshot), before);
    assert_eq!(bundle_versions(&snapshot), vec![5]);
    assert_eq!(
        snapshot
            .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap(),
        "ok"
    );
    connection.execute_batch("DROP TRIGGER refuse_v6").unwrap();
    let upgraded = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(upgraded.list_dictionaries(A).unwrap().len(), 25);
    assert_eq!(bundle_versions(&connection), vec![5, 6, 7]);
}

#[test]
fn live_binding_rejects_a_stale_handshake_without_changing_saved_selection() {
    let store = setup();
    let mut item = dictionary("live", vec![term("rust", "Rust", 10)]);
    store.save_dictionary(A, &item, None).unwrap();
    let prepared = assemble_dictionary_config(A, &[item.clone()]).unwrap();
    item.terms.clear();
    let revised = store.save_dictionary(A, &item, Some(1)).unwrap();
    let ids = vec![item.id];
    assert!(store
        .set_live_dictionary_bindings(A, &ids, &prepared)
        .is_err());
    assert!(store.list_dictionary_bindings(A).unwrap().is_empty());
    let current = assemble_dictionary_config(A, &[revised]).unwrap();
    store
        .set_live_dictionary_bindings(A, &ids, &current)
        .unwrap();
    assert_eq!(store.list_dictionary_bindings(A).unwrap(), ids);
}

#[test]
fn v7_expands_russian_aliases_without_new_ambiguities_or_provider_changes() {
    let old = archived_dictionaries(6);
    let current = default_dictionaries().unwrap();
    let before = assemble_dictionary_config(A, &old).unwrap();
    let after = assemble_dictionary_config(A, &current).unwrap();
    assert!(after.errors.is_empty());
    assert_eq!(after.keyterms, before.keyterms);
    assert_eq!(after.warnings, before.warnings);
    assert_eq!(old.len(), current.len());
    for (mut previous, pack) in old.into_iter().zip(&current) {
        previous.revision += 1;
        for (term, updated) in previous.terms.iter_mut().zip(&pack.terms) {
            assert!(updated.aliases.starts_with(&term.aliases));
            term.aliases.clone_from(&updated.aliases);
        }
        assert_eq!(&previous, pack);
    }
    for (canonical, alias) in [
        ("Merge", "смержить"),
        ("MongoDB", "монга"),
        ("Props", "пропсы"),
        ("neural network", "нейронка"),
        ("closure", "замыкание"),
        ("2FA", "двухфакторка"),
        ("C++", "плюсы"),
        ("API", "апишка"),
    ] {
        assert!(
            after
                .terms
                .iter()
                .any(|term| term.canonical == canonical
                    && term.aliases.iter().any(|name| name == alias)),
            "{canonical}: {alias}"
        );
    }
}

#[test]
fn v7_upgrades_v6_once_preserving_edits_deletions_and_bindings() {
    let fixture = DatabaseFixture::new();
    let mut old = fixture.bundled_version(6);
    let connection = Connection::open(&fixture.path).unwrap();
    let mut edited = old.remove(0);
    edited.terms[0].aliases.push("свой вариант".into());
    write_fixture_dictionary(&connection, &edited);
    connection
        .execute(
            "DELETE FROM terminology_dictionaries WHERE id=?1",
            [&old[0].id],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO dictionary_bindings(project_id,dictionary_id) VALUES(?1,?2)",
            params![A, edited.id],
        )
        .unwrap();
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(
        catalog.get_dictionary(A, &edited.id).unwrap(),
        Some(edited.clone())
    );
    assert!(catalog.get_dictionary(A, &old[0].id).unwrap().is_none());
    let mut candidate = default_dictionaries().unwrap().remove(0);
    candidate.id.push_str(".bundle-v7");
    assert_eq!(
        catalog
            .get_dictionary(A, &candidate.id)
            .unwrap()
            .unwrap()
            .terms,
        candidate.terms
    );
    assert_eq!(
        catalog.list_dictionary_bindings(A).unwrap(),
        vec![edited.id]
    );
    for pack in default_dictionaries().unwrap().into_iter().skip(2) {
        assert_eq!(catalog.get_dictionary(A, &pack.id).unwrap(), Some(pack));
    }
    let first = dictionary_payloads(&connection);
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(dictionary_payloads(&connection), first);
    assert_eq!(bundle_versions(&connection), vec![6, 7]);
}
