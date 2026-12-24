#![expect(
    clippy::unwrap_used,
    reason = "Synthetic dataset fixtures fail immediately"
)]

use rusqlite::Connection;
use sidecue_core::{
    CoreError, CreateTrainingItem, SourceType, Store, TrainingDictionaryRef, TrainingItemKind,
    TrainingItemSource, TrainingQuality, TrainingTake, TrainingTakeState, TranscriptSegment,
    TranscriptState,
};

struct Fixture {
    directory: std::path::PathBuf,
    path: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "sidecue-training-fixture-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("fixture.sqlite");
        Self { directory, path }
    }
    fn connection(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn draft() -> CreateTrainingItem {
    CreateTrainingItem {
        id: uuid::Uuid::new_v4().to_string(),
        text: "  Rust работает с React.\nAPI сохраняет данные.  ".into(),
        dictionary_refs: vec![TrainingDictionaryRef {
            dictionary_id: "common.lang-rust".into(),
            name: "Rust".into(),
            revision: 1,
            term_id: "rust".into(),
            canonical: "Rust".into(),
            aliases: vec!["раст".into()],
            alias: Some("раст".into()),
        }],
        repetition: 1,
        source: TrainingItemSource::DictionaryCurated,
        generator_version: Some(1),
        kind: TrainingItemKind::Short,
    }
}
fn quality() -> TrainingQuality {
    TrainingQuality {
        peak: 0.5,
        rms: 0.25,
        clipped_samples: 0,
        silence_samples: 40,
        dropped_samples: 0,
    }
}

#[test]
fn orphan_recovery_keeps_user_text_unconfirmed_and_unaccepted() {
    let store = Store::in_memory().unwrap();
    let item_id = uuid::Uuid::new_v4().to_string();
    let take_id = uuid::Uuid::new_v4().to_string();
    let item = store
        .recover_orphan_training_take(
            &item_id,
            &take_id,
            "Восстановленный вручную текст",
            16_000,
            &"a".repeat(64),
            &quality(),
        )
        .unwrap();
    assert_eq!(item.takes[0].source_id, "recovered:unknown");
    assert_eq!(item.takes[0].captured_text, "");
    assert_eq!(item.takes[0].transcript, "");
    assert!(!item.takes[0].transcript_confirmed);
    assert_eq!(item.accepted_take_id, None);
    assert!(store.export_training_items().unwrap().is_empty());
}

#[test]
fn orphan_recovery_retries_without_duplicate_rows_and_rejects_changed_file() {
    let store = Store::in_memory().unwrap();
    let item_id = uuid::Uuid::new_v4().to_string();
    let take_id = uuid::Uuid::new_v4().to_string();
    let first = store
        .recover_orphan_training_take(
            &item_id,
            &take_id,
            "Ручной текст",
            16_000,
            &"a".repeat(64),
            &quality(),
        )
        .unwrap();
    let retried = store
        .recover_orphan_training_take(
            &item_id,
            &take_id,
            "Ручной текст",
            16_000,
            &"a".repeat(64),
            &quality(),
        )
        .unwrap();
    assert_eq!(retried.takes.len(), 1);
    assert_eq!(retried.state_revision, first.state_revision);
    assert!(store
        .recover_orphan_training_take(
            &item_id,
            &take_id,
            "Ручной текст",
            16_000,
            &"b".repeat(64),
            &quality(),
        )
        .is_err());
}

#[test]
fn orphan_recovery_keeps_multiple_takes_in_one_group() {
    let store = Store::in_memory().unwrap();
    let item_id = uuid::Uuid::new_v4().to_string();
    for _ in 0..2 {
        store
            .recover_orphan_training_take(
                &item_id,
                &uuid::Uuid::new_v4().to_string(),
                "Ручной текст",
                16_000,
                &"a".repeat(64),
                &quality(),
            )
            .unwrap();
    }
    assert_eq!(
        store
            .get_training_item(&item_id)
            .unwrap()
            .unwrap()
            .takes
            .len(),
        2
    );
}

#[test]
fn orphan_recovery_rejects_invalid_text_without_creating_metadata() {
    let store = Store::in_memory().unwrap();
    let item_id = uuid::Uuid::new_v4().to_string();
    assert!(store
        .recover_orphan_training_take(
            &item_id,
            &uuid::Uuid::new_v4().to_string(),
            " ",
            16_000,
            &"a".repeat(64),
            &quality(),
        )
        .is_err());
    assert!(store.get_training_item(&item_id).unwrap().is_none());
}
fn ready(store: &Store, item_id: &str, revision: u64) -> String {
    let id = uuid::Uuid::new_v4().to_string();
    let take = store
        .start_training_take(item_id, &id, revision, "synthetic:fixture")
        .unwrap();
    assert!(!take.transcript_confirmed);
    store
        .finish_training_take(&id, 16_000, &"a".repeat(64), &quality())
        .unwrap();
    id
}
fn item(store: &Store, id: &str) -> sidecue_core::TrainingItem {
    store.get_training_item(id).unwrap().unwrap()
}

#[test]
fn drafts_are_exact_unconfirmed_independent_and_idempotent() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    let initial = store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap()
        .remove(0);
    assert_eq!(initial.text, draft.text);
    assert_eq!(initial.original_text, draft.text);
    assert_eq!(initial.dictionary_refs, draft.dictionary_refs);
    assert_eq!(initial.revision, 1);
    assert_eq!(initial.state_revision, 1);
    assert!(initial.takes.is_empty());
    assert!(initial.accepted_take_id.is_none());
    assert!(store.export_training_items().unwrap().is_empty());
    assert!(store.list_meetings(100, 0).unwrap().is_empty());
    assert!(store.list_sessions().unwrap().is_empty());
    let edited = store
        .save_training_text(&draft.id, 1, "\tManual reading\n  exact  ")
        .unwrap();
    assert_eq!(edited.revision, 2);
    assert_eq!(edited.original_text, draft.text);
    assert_eq!(
        store
            .create_training_items(std::slice::from_ref(&draft))
            .unwrap()[0],
        edited
    );
    let mut conflicting = draft.clone();
    conflicting.dictionary_refs[0].revision = 2;
    assert!(store.create_training_items(&[conflicting]).is_err());
    assert_eq!(item(&store, &draft.id), edited);
}

#[test]
fn ready_audio_needs_explicit_actual_transcript_before_export() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let take_id = ready(&store, &draft.id, 1);
    let take = store.get_training_take(&take_id).unwrap().unwrap();
    assert_eq!(take.state, TrainingTakeState::Ready);
    assert_eq!(take.sample_count, 16_000);
    assert_eq!(take.duration_ms, 1_000);
    assert_eq!(take.relative_path, format!("{}/{take_id}.wav", draft.id));
    assert_eq!(take.captured_text, draft.text);
    assert_eq!(take.transcript, draft.text);
    assert!(!take.transcript_confirmed);
    assert!(store.export_training_items().unwrap().is_empty());
    let accepted = store
        .accept_training_take(&draft.id, &take_id, 1, "  Фактически прочитанный текст.\n")
        .unwrap();
    assert_eq!(accepted.accepted_take_id.as_deref(), Some(take_id.as_str()));
    assert_eq!(accepted.revision, 2);
    assert!(accepted.takes[0].transcript_confirmed);
    assert_eq!(
        accepted.takes[0].transcript,
        "  Фактически прочитанный текст.\n"
    );
    assert_eq!(accepted.text, draft.text);
    let export = store.export_training_items().unwrap();
    assert_eq!(export.len(), 1);
    assert_eq!(export[0].takes.len(), 1);
    assert_eq!(export[0].takes[0], accepted.takes[0]);
    assert_eq!(
        store
            .accept_training_take(&draft.id, &take_id, 2, "  Фактически прочитанный текст.\n")
            .unwrap(),
        accepted
    );
}

#[test]
fn multiple_confirmed_takes_survive_later_acceptance_and_prompt_edit() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let first = ready(&store, &draft.id, 1);
    store
        .accept_training_take(&draft.id, &first, 1, "First spoken transcript")
        .unwrap();
    let second = ready(&store, &draft.id, 2);
    let accepted = store
        .accept_training_take(&draft.id, &second, 2, "Second spoken transcript")
        .unwrap();
    assert_eq!(accepted.revision, 3);
    assert_eq!(accepted.accepted_take_id.as_deref(), Some(second.as_str()));
    assert!(accepted.takes.iter().all(|take| take.transcript_confirmed));
    assert_eq!(store.export_training_items().unwrap()[0].takes.len(), 2);
    assert_eq!(store.export_training_items().unwrap()[0].takes[0].id, first);
    assert_eq!(
        store.export_training_items().unwrap()[0].takes[1].id,
        second
    );
    let changed = store
        .save_training_text(&draft.id, 3, "Changed prompt")
        .unwrap();
    assert!(changed.accepted_take_id.is_none());
    assert_eq!(changed.original_text, draft.text);
    assert!(changed
        .takes
        .iter()
        .all(|take| take.captured_text == draft.text && take.transcript_confirmed));
    assert_eq!(store.export_training_items().unwrap()[0].takes.len(), 2);
}

#[test]
fn one_take_moves_to_recoverable_trash_without_losing_other_accepted_takes() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let first = ready(&store, &draft.id, 1);
    let accepted = store
        .accept_training_take(&draft.id, &first, 1, "Первый текст")
        .unwrap();
    let second = ready(&store, &draft.id, 2);
    let accepted = store
        .accept_training_take(&draft.id, &second, accepted.revision, "Второй текст")
        .unwrap();
    assert_eq!(store.export_training_items().unwrap()[0].takes.len(), 2);
    let trashed = store
        .set_training_take_trash(&draft.id, &first, accepted.revision, true)
        .unwrap();
    assert!(trashed.takes[0].trashed);
    assert_eq!(store.export_training_items().unwrap()[0].takes.len(), 1);
    assert_eq!(
        store.export_training_items().unwrap()[0].takes[0].id,
        second
    );
    assert!(store
        .accept_training_take(&draft.id, &first, trashed.revision, "Первый текст")
        .is_err());
    assert!(store
        .set_training_take_trash(&draft.id, &first, accepted.revision, false)
        .is_err());
    let restored = store
        .set_training_take_trash(&draft.id, &first, trashed.revision, false)
        .unwrap();
    assert!(!restored.takes[0].trashed);
    assert_eq!(store.export_training_items().unwrap()[0].takes.len(), 2);
}

#[test]
fn old_take_payload_without_trash_field_remains_active() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let id = ready(&store, &draft.id, 1);
    let take = store.get_training_take(&id).unwrap().unwrap();
    let mut old_json = serde_json::to_value(&take).unwrap();
    old_json.as_object_mut().unwrap().remove("trashed");
    old_json
        .as_object_mut()
        .unwrap()
        .remove("acceptedAtRevision");
    let restored: TrainingTake = serde_json::from_value(old_json).unwrap();
    assert_eq!(restored, take);
    assert!(!restored.trashed);
}

#[test]
fn legacy_confirmed_but_unselected_take_requires_explicit_acceptance() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let first = ready(&store, &draft.id, 1);
    store
        .accept_training_take(&draft.id, &first, 1, "first")
        .unwrap();
    let second = ready(&store, &draft.id, 2);
    store
        .accept_training_take(&draft.id, &second, 2, "second")
        .unwrap();
    let connection = fixture.connection();
    for id in [&first, &second] {
        let payload: String = connection
            .query_row(
                "SELECT payload FROM training_takes WHERE id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        let mut json: serde_json::Value = serde_json::from_str(&payload).unwrap();
        json.as_object_mut().unwrap().remove("acceptedAtRevision");
        json.as_object_mut().unwrap().remove("trashed");
        connection
            .execute(
                "UPDATE training_takes SET payload=?1 WHERE id=?2",
                rusqlite::params![json.to_string(), id],
            )
            .unwrap();
    }
    assert_eq!(
        store.export_training_items().unwrap()[0]
            .takes
            .iter()
            .map(|take| &take.id)
            .collect::<Vec<_>>(),
        vec![&second]
    );
    let reaccepted = store
        .accept_training_take(&draft.id, &first, 3, "first")
        .unwrap();
    assert_eq!(reaccepted.accepted_take_id.as_deref(), Some(first.as_str()));
    assert_eq!(store.export_training_items().unwrap()[0].takes.len(), 2);
}

#[test]
fn legacy_selected_take_remains_accepted_after_trash_and_restore() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let take_id = ready(&store, &draft.id, 1);
    let selected = store
        .accept_training_take(&draft.id, &take_id, 1, "selected")
        .unwrap();
    let connection = fixture.connection();
    let payload: String = connection
        .query_row(
            "SELECT payload FROM training_takes WHERE id=?1",
            [&take_id],
            |row| row.get(0),
        )
        .unwrap();
    let mut json: serde_json::Value = serde_json::from_str(&payload).unwrap();
    json.as_object_mut().unwrap().remove("acceptedAtRevision");
    connection
        .execute(
            "UPDATE training_takes SET payload=?1 WHERE id=?2",
            rusqlite::params![json.to_string(), &take_id],
        )
        .unwrap();
    let trashed = store
        .set_training_take_trash(&draft.id, &take_id, selected.revision, true)
        .unwrap();
    assert!(store.export_training_items().unwrap().is_empty());
    let restored = store
        .set_training_take_trash(&draft.id, &take_id, trashed.revision, false)
        .unwrap();
    assert_eq!(restored.accepted_take_id.as_deref(), Some(take_id.as_str()));
    assert_eq!(store.export_training_items().unwrap()[0].takes.len(), 1);
}

#[test]
fn trash_fallback_follows_acceptance_order_not_capture_order() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let first = ready(&store, &draft.id, 1);
    let second = ready(&store, &draft.id, 1);
    let third = ready(&store, &draft.id, 1);
    let item = store
        .accept_training_take(&draft.id, &third, 1, "third")
        .unwrap();
    let item = store
        .accept_training_take(&draft.id, &second, item.revision, "second")
        .unwrap();
    let item = store
        .accept_training_take(&draft.id, &first, item.revision, "first")
        .unwrap();
    let item = store
        .set_training_take_trash(&draft.id, &first, item.revision, true)
        .unwrap();
    assert_eq!(item.accepted_take_id.as_deref(), Some(second.as_str()));
}

#[test]
fn soft_delete_restore_preserves_all_data_and_generator_retry_does_not_resurrect() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let id = ready(&store, &draft.id, 1);
    let accepted = store
        .accept_training_take(&draft.id, &id, 1, "Confirmed")
        .unwrap();
    let trashed = store
        .trash_training_item(&draft.id, accepted.revision)
        .unwrap();
    assert!(trashed.trashed);
    assert!(store.list_training_items(false).unwrap().is_empty());
    assert_eq!(
        store.list_training_items(true).unwrap(),
        vec![trashed.clone()]
    );
    assert!(store.export_training_items().unwrap().is_empty());
    assert_eq!(
        store
            .create_training_items(std::slice::from_ref(&draft))
            .unwrap()[0],
        trashed
    );
    assert!(store
        .start_training_take(
            &draft.id,
            &uuid::Uuid::new_v4().to_string(),
            trashed.revision,
            "synthetic:fixture"
        )
        .is_err());
    let restored = store
        .restore_training_item(&draft.id, trashed.revision)
        .unwrap();
    assert!(!restored.trashed);
    assert_eq!(restored.takes, accepted.takes);
    assert_eq!(restored.accepted_take_id, accepted.accepted_take_id);
    assert_eq!(store.export_training_items().unwrap().len(), 1);
}

#[test]
fn quarantined_card_removes_active_rows_and_restores_exact_text_refs_takes_and_acceptance() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let first = ready(&store, &draft.id, 1);
    let second = ready(&store, &draft.id, 1);
    let accepted = store
        .accept_training_take(&draft.id, &first, 1, "Confirmed")
        .unwrap();
    let expected = store
        .set_training_take_trash(&draft.id, &second, accepted.revision, true)
        .unwrap();
    let receipt = uuid::Uuid::new_v4().to_string();
    let mut stale = expected.clone();
    stale.revision -= 1;
    assert!(store
        .quarantine_training_item(&stale, &receipt, &"a".repeat(64), 2, 256)
        .is_err());
    let archived = store
        .quarantine_training_item(&expected, &receipt, &"a".repeat(64), 2, 256)
        .unwrap();
    assert_eq!(archived.item, expected);
    assert_eq!(archived.manifest_token, "a".repeat(64));
    assert_eq!((archived.audio_file_count, archived.total_bytes), (2, 256));
    assert!(store.get_training_item(&draft.id).unwrap().is_none());
    assert!(store.get_training_take(&first).unwrap().is_none());
    assert!(store.get_training_take(&second).unwrap().is_none());
    assert!(store.export_training_items().unwrap().is_empty());
    assert!(store
        .quarantine_training_item(&expected, &receipt, &"a".repeat(64), 2, 256)
        .is_err());
    assert!(store
        .create_training_items(std::slice::from_ref(&draft))
        .is_err());
    assert_eq!(store.list_quarantined_training_items().unwrap().len(), 1);
    let restored = store.restore_quarantined_training_item(&archived).unwrap();
    assert_eq!(restored, expected);
    assert!(store.list_quarantined_training_items().unwrap().is_empty());
    assert_eq!(
        store.get_training_item(&draft.id).unwrap().unwrap(),
        expected
    );
    assert!(store.restore_quarantined_training_item(&archived).is_err());
}

#[test]
fn quarantine_restore_collision_keeps_archive_and_new_card_untouched() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let take = ready(&store, &draft.id, 1);
    let receipt = uuid::Uuid::new_v4().to_string();
    let archived = store
        .quarantine_training_item(&item(&store, &draft.id), &receipt, &"a".repeat(64), 1, 128)
        .unwrap();
    let competing_id = uuid::Uuid::new_v4().to_string();
    store
        .recover_orphan_training_take(
            &competing_id,
            &take,
            "Different card",
            16_000,
            &"a".repeat(64),
            &quality(),
        )
        .unwrap();
    assert!(store.restore_quarantined_training_item(&archived).is_err());
    assert!(store.get_training_item(&draft.id).unwrap().is_none());
    assert!(store.get_training_take(&take).unwrap().is_some());
    assert_eq!(
        store
            .get_quarantined_training_item(&receipt)
            .unwrap()
            .unwrap()
            .item,
        archived.item
    );
}

#[test]
fn quarantined_card_snapshot_survives_sqlite_reopen() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let take = ready(&store, &draft.id, 1);
    let original = store.get_training_item(&draft.id).unwrap().unwrap();
    let receipt = uuid::Uuid::new_v4().to_string();
    store
        .quarantine_training_item(&original, &receipt, &"a".repeat(64), 1, 128)
        .unwrap();
    drop(store);
    let reopened = Store::open(&fixture.path).unwrap();
    let archived = reopened
        .get_quarantined_training_item(&receipt)
        .unwrap()
        .unwrap();
    assert_eq!(archived.item, original);
    assert_eq!(archived.manifest_token, "a".repeat(64));
    reopened
        .restore_quarantined_training_item(&archived)
        .unwrap();
    assert_eq!(
        reopened.get_training_item(&draft.id).unwrap().unwrap(),
        original
    );
    assert_eq!(
        reopened.get_training_take(&take).unwrap().unwrap(),
        original.takes[0]
    );
}

#[test]
fn stale_cas_wrong_take_scope_and_recording_edits_leave_data_unchanged() {
    let store = Store::in_memory().unwrap();
    let first = draft();
    let second = draft();
    store
        .create_training_items(&[first.clone(), second.clone()])
        .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    store
        .start_training_take(&first.id, &id, 1, "synthetic:fixture")
        .unwrap();
    let before = item(&store, &first.id);
    assert!(store
        .start_training_take(
            &first.id,
            &uuid::Uuid::new_v4().to_string(),
            1,
            "synthetic:fixture"
        )
        .is_err());
    assert!(store
        .save_training_text(&first.id, 1, "Recording edit")
        .is_err());
    assert!(store.trash_training_item(&first.id, 1).is_err());
    assert!(store
        .accept_training_take(&first.id, &id, 1, "Not ready")
        .is_err());
    assert_eq!(item(&store, &first.id), before);
    store
        .finish_training_take(&id, 16_000, &"a".repeat(64), &quality())
        .unwrap();
    assert!(store
        .accept_training_take(&second.id, &id, 1, "Wrong scope")
        .is_err());
    let edited = store.save_training_text(&first.id, 1, "Changed").unwrap();
    assert!(matches!(
        store.accept_training_take(&first.id, &id, 1, "Stale"),
        Err(CoreError::TrainingRevisionConflict { .. })
    ));
    assert!(store.trash_training_item(&first.id, 1).is_err());
    assert_eq!(item(&store, &first.id), edited);
}

#[test]
fn finish_retries_cannot_change_hash_and_late_failure_cannot_downgrade_ready() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let id = ready(&store, &draft.id, 1);
    let before = item(&store, &draft.id);
    assert_eq!(
        store
            .finish_training_take(&id, 16_000, &"a".repeat(64), &quality())
            .unwrap(),
        before.takes[0]
    );
    assert!(store
        .finish_training_take(&id, 16_000, &"b".repeat(64), &quality())
        .is_err());
    assert_eq!(
        store
            .fail_training_take(&id, "Late shutdown", true)
            .unwrap(),
        before.takes[0]
    );
    assert_eq!(item(&store, &draft.id), before);
    assert!(store
        .start_training_take(&draft.id, &id, 1, "synthetic:fixture")
        .is_err());
    assert!(store
        .finish_training_take(
            &uuid::Uuid::new_v4().to_string(),
            16_000,
            &"a".repeat(64),
            &quality()
        )
        .is_err());
}

#[test]
fn metadata_quota_reserves_room_for_capture_finalization_and_failure_diagnostics() {
    for fail in [false, true] {
        let fixture = Fixture::new();
        let store = Store::open(&fixture.path).unwrap();
        let draft = draft();
        store
            .create_training_items(std::slice::from_ref(&draft))
            .unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        store
            .start_training_take(&draft.id, &id, 1, "synthetic:fixture")
            .unwrap();
        let connection = fixture.connection();
        // Inject a synthetic oversized immutable original solely to exercise the
        // exact metadata boundary. It must remain preserved by status updates.
        let payload: String = connection
            .query_row(
                "SELECT payload FROM training_items WHERE id=?1",
                [&draft.id],
                |row| row.get(0),
            )
            .unwrap();
        let mut value: serde_json::Value = serde_json::from_str(&payload).unwrap();
        value["originalText"] = serde_json::Value::String(String::new());
        let base = serde_json::to_string(&value).unwrap();
        let take_bytes: usize = connection
            .query_row(
                "SELECT SUM(length(CAST(payload AS BLOB))) FROM training_takes",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let reserved_budget = 8 * 1024 * 1024 - 2048;
        value["originalText"] =
            serde_json::Value::String("x".repeat(reserved_budget - base.len() - take_bytes));
        connection
            .execute(
                "UPDATE training_items SET payload=?1 WHERE id=?2",
                rusqlite::params![serde_json::to_string(&value).unwrap(), draft.id],
            )
            .unwrap();
        if fail {
            let take = store
                .fail_training_take(&id, &"\"".repeat(512), true)
                .unwrap();
            assert_eq!(take.state, TrainingTakeState::Interrupted);
        } else {
            let take = store
                .finish_training_take(&id, 16_000, &"a".repeat(64), &quality())
                .unwrap();
            assert_eq!(take.state, TrainingTakeState::Ready);
        }
    }
}

#[test]
fn restart_recovers_training_only_and_catalog_does_not_recover_or_accept() {
    let fixture = Fixture::new();
    let draft = draft();
    let id = uuid::Uuid::new_v4().to_string();
    let before;
    {
        let store = Store::open(&fixture.path).unwrap();
        store
            .create_training_items(std::slice::from_ref(&draft))
            .unwrap();
        store
            .start_training_take(&draft.id, &id, 1, "synthetic:fixture")
            .unwrap();
        before = item(&store, &draft.id);
    }
    {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(item(&catalog, &draft.id), before);
    }
    {
        let store = Store::open(&fixture.path).unwrap();
        let recovered = item(&store, &draft.id);
        assert_eq!(recovered.takes[0].state, TrainingTakeState::Interrupted);
        assert_eq!(recovered.revision, before.revision);
        assert!(recovered.state_revision > before.state_revision);
        assert_eq!(recovered.takes[0].captured_text, before.text);
        assert!(!recovered.takes[0].transcript_confirmed);
        assert!(recovered.accepted_take_id.is_none());
        assert_eq!(store.recover_interrupted_training_takes().unwrap(), 0);
        assert!(store.list_meetings(100, 0).unwrap().is_empty());
        assert!(store.export_training_items().unwrap().is_empty());
    }
}

#[test]
fn sqlite_finalization_failure_can_reconcile_verified_wav_after_startup_without_accepting() {
    let fixture = Fixture::new();
    let draft = draft();
    let id = uuid::Uuid::new_v4().to_string();
    {
        let store = Store::open(&fixture.path).unwrap();
        store
            .create_training_items(std::slice::from_ref(&draft))
            .unwrap();
        store
            .start_training_take(&draft.id, &id, 1, "synthetic:fixture")
            .unwrap();
        fixture.connection().execute_batch("CREATE TRIGGER reject_finalization BEFORE UPDATE ON training_items BEGIN SELECT RAISE(ABORT,'synthetic finalization failure'); END;").unwrap();
        assert!(store
            .finish_training_take(&id, 16_000, &"a".repeat(64), &quality())
            .is_err());
        let unchanged = store.get_training_take(&id).unwrap().unwrap();
        assert_eq!(unchanged.state, TrainingTakeState::Recording);
        assert_eq!(unchanged.sample_count, 0);
        assert!(unchanged.sha256.is_none());
        fixture
            .connection()
            .execute_batch("DROP TRIGGER reject_finalization")
            .unwrap();
    }
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(
        store.get_training_take(&id).unwrap().unwrap().state,
        TrainingTakeState::Interrupted
    );
    // Only the desktop supplies these values after validating the owned WAV path,
    // exact PCM header, bounded sample count and full-file hash; core touches no audio.
    let recovered = store
        .finish_training_take(&id, 16_000, &"a".repeat(64), &quality())
        .unwrap();
    assert_eq!(recovered.state, TrainingTakeState::Ready);
    assert_eq!(recovered.captured_text, draft.text);
    assert!(!recovered.transcript_confirmed);
    assert!(item(&store, &draft.id).accepted_take_id.is_none());
    assert_eq!(item(&store, &draft.id).revision, 1);
    assert!(store.export_training_items().unwrap().is_empty());
}

#[test]
fn failed_or_trashed_takes_cannot_be_reconciled_or_resurrected() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    store
        .start_training_take(&draft.id, &id, 1, "synthetic:fixture")
        .unwrap();
    store
        .fail_training_take(&id, "Capture failed", false)
        .unwrap();
    assert!(store
        .finish_training_take(&id, 16_000, &"a".repeat(64), &quality())
        .is_err());
    let next = uuid::Uuid::new_v4().to_string();
    store
        .start_training_take(&draft.id, &next, 1, "synthetic:fixture")
        .unwrap();
    store
        .fail_training_take(&next, "Interrupted", true)
        .unwrap();
    store.trash_training_item(&draft.id, 1).unwrap();
    assert!(store
        .finish_training_take(&next, 16_000, &"a".repeat(64), &quality())
        .is_err());
    assert!(item(&store, &draft.id).trashed);
    assert_eq!(item(&store, &draft.id).takes.len(), 2);
}

#[test]
fn invalid_text_paths_sources_measurements_and_duration_fail_without_mutation() {
    let store = Store::in_memory().unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let before = item(&store, &draft.id);
    for text in [
        "".to_owned(),
        "  ".into(),
        "bad\0text".into(),
        "я".repeat(8_193),
    ] {
        assert!(store.save_training_text(&draft.id, 1, &text).is_err());
    }
    for take_id in [
        "../outside".to_owned(),
        uuid::Uuid::new_v4().to_string().to_uppercase(),
    ] {
        assert!(store
            .start_training_take(&draft.id, &take_id, 1, "synthetic:fixture")
            .is_err());
    }
    assert!(store
        .start_training_take(
            &draft.id,
            &uuid::Uuid::new_v4().to_string(),
            1,
            "system:default"
        )
        .is_err());
    assert_eq!(item(&store, &draft.id), before);
    let id = uuid::Uuid::new_v4().to_string();
    store
        .start_training_take(&draft.id, &id, 1, "synthetic:fixture")
        .unwrap();
    let recording = item(&store, &draft.id);
    assert!(store
        .finish_training_take(&id, 0, &"a".repeat(64), &quality())
        .is_err());
    assert!(store
        .finish_training_take(&id, 320_001, &"a".repeat(64), &quality())
        .is_err());
    assert!(store
        .finish_training_take(&id, 16_000, "not-sha", &quality())
        .is_err());
    assert!(store
        .finish_training_take(
            &id,
            16_000,
            &"a".repeat(64),
            &TrainingQuality {
                peak: f64::NAN,
                ..quality()
            }
        )
        .is_err());
    assert!(store
        .finish_training_take(
            &id,
            16_000,
            &"a".repeat(64),
            &TrainingQuality {
                clipped_samples: 16_001,
                ..quality()
            }
        )
        .is_err());
    assert_eq!(item(&store, &draft.id), recording);
}

#[test]
fn transaction_failures_roll_back_capture_acceptance_and_state_clock_together() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let draft = draft();
    store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap();
    let id = ready(&store, &draft.id, 1);
    let before = item(&store, &draft.id);
    let connection = fixture.connection();
    connection.execute_batch("CREATE TRIGGER reject_item BEFORE UPDATE ON training_items BEGIN SELECT RAISE(ABORT,'synthetic item failure'); END;").unwrap();
    assert!(store
        .accept_training_take(&draft.id, &id, 1, "Would be confirmed")
        .is_err());
    assert!(store
        .save_training_text(&draft.id, 1, "Would be edited")
        .is_err());
    assert!(store
        .start_training_take(
            &draft.id,
            &uuid::Uuid::new_v4().to_string(),
            1,
            "synthetic:fixture"
        )
        .is_err());
    assert_eq!(item(&store, &draft.id), before);
    assert!(
        !store
            .get_training_take(&id)
            .unwrap()
            .unwrap()
            .transcript_confirmed
    );
    assert!(store.export_training_items().unwrap().is_empty());
}

#[test]
fn batch_identity_error_and_capacity_never_partially_insert_or_drop_trash() {
    let store = Store::in_memory().unwrap();
    let existing = draft();
    store
        .create_training_items(std::slice::from_ref(&existing))
        .unwrap();
    let new = draft();
    let mut conflict = existing.clone();
    conflict.text = "Different immutable source".into();
    assert!(store
        .create_training_items(&[new.clone(), conflict])
        .is_err());
    assert!(store.get_training_item(&new.id).unwrap().is_none());
    for _ in 0..7 {
        store
            .create_training_items(&(0..64).map(|_| draft()).collect::<Vec<_>>())
            .unwrap();
    }
    store
        .create_training_items(&(0..51).map(|_| draft()).collect::<Vec<_>>())
        .unwrap();
    assert_eq!(store.list_training_items(true).unwrap().len(), 500);
    store.trash_training_item(&existing.id, 1).unwrap();
    assert!(store.create_training_items(&[draft()]).is_err());
    assert_eq!(store.list_training_items(true).unwrap().len(), 500);
    assert!(item(&store, &existing.id).trashed);
}

#[test]
fn whole_generation_batch_over_sixty_four_is_atomic_on_late_sql_failure() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let drafts = (0..100).map(|_| draft()).collect::<Vec<_>>();
    fixture.connection().execute_batch("CREATE TRIGGER reject_late_generation BEFORE INSERT ON training_items WHEN (SELECT COUNT(*) FROM training_items)>=79 BEGIN SELECT RAISE(ABORT,'synthetic late batch failure'); END;").unwrap();
    assert!(store.create_training_items(&drafts).is_err());
    assert!(store.list_training_items(true).unwrap().is_empty());
    fixture
        .connection()
        .execute_batch("DROP TRIGGER reject_late_generation")
        .unwrap();
    assert_eq!(store.create_training_items(&drafts).unwrap().len(), 100);
    assert_eq!(store.list_training_items(true).unwrap().len(), 100);
}

#[test]
fn count_and_json_budget_preflight_reject_before_any_insert_is_attempted() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    store
        .create_training_items(&(0..499).map(|_| draft()).collect::<Vec<_>>())
        .unwrap();
    fixture.connection().execute_batch("CREATE TRIGGER reject_all_generation BEFORE INSERT ON training_items BEGIN SELECT RAISE(ABORT,'insert should not be attempted'); END;").unwrap();
    assert!(
        matches!(store.create_training_items(&[draft(),draft()]),Err(CoreError::Validation(message)) if message.contains("500"))
    );
    assert_eq!(store.list_training_items(true).unwrap().len(), 499);

    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    fixture.connection().execute_batch("CREATE TRIGGER reject_all_generation BEFORE INSERT ON training_items BEGIN SELECT RAISE(ABORT,'insert should not be attempted'); END;").unwrap();
    let drafts = (0..260)
        .map(|_| {
            let mut draft = draft();
            draft.text = "x".repeat(16_384);
            draft
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(store.create_training_items(&drafts),Err(CoreError::Validation(message)) if message.contains("8 MiB"))
    );
    assert!(store.list_training_items(true).unwrap().is_empty());
}

#[test]
fn training_survives_dictionary_deletion_meeting_deletion_and_ordinary_retention() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let draft = draft();
    let created = store
        .create_training_items(std::slice::from_ref(&draft))
        .unwrap()
        .remove(0);
    let transcript = TranscriptSegment {
        id: "row".into(),
        session_id: draft.id.clone(),
        source_id: "mic:default".into(),
        source_type: SourceType::Microphone,
        start_ms: 0,
        end_ms: Some(1_000),
        text: "Unrelated meeting text".into(),
        original_text: None,
        edited: false,
        state: TranscriptState::Final,
        revision: 1,
        confidence: None,
        language: None,
        stable_prefix: String::new(),
    };
    store.save_final(&transcript).unwrap();
    store.delete_meeting(&draft.id).unwrap();
    store
        .purge_expired_at(1, chrono::Utc::now().timestamp_millis() + 86_400_000 * 10)
        .unwrap();
    fixture
        .connection()
        .execute(
            "DELETE FROM terminology_dictionaries WHERE id='common.lang-rust'",
            [],
        )
        .unwrap();
    assert_eq!(item(&store, &draft.id), created);
}

#[test]
fn schema_nine_backup_preserves_existing_payloads_and_never_mass_creates_dataset() {
    let fixture = Fixture::new();
    {
        let store = Store::open(&fixture.path).unwrap();
        let transcript = TranscriptSegment {
            id: "row".into(),
            session_id: "meeting".into(),
            source_id: "mic:default".into(),
            source_type: SourceType::Microphone,
            start_ms: 0,
            end_ms: Some(1_000),
            text: "# Raw original ASR".into(),
            original_text: None,
            edited: false,
            state: TranscriptState::Final,
            revision: 1,
            confidence: None,
            language: None,
            stable_prefix: String::new(),
        };
        store.save_final(&transcript).unwrap();
        store
            .edit_final_segment("meeting", "row", 1, "Corrected text")
            .unwrap();
        store
            .rename_meeting("meeting", "Manual meeting name", 0)
            .unwrap();
    }
    let connection = fixture.connection();
    connection
        .execute(
            "UPDATE settings SET payload=?1 WHERE id=1",
            ["{ \"language\":\"ru\",\"custom\":\"keep bytes\" }"],
        )
        .unwrap();
    connection
        .execute_batch(
            "DROP TABLE training_takes; DROP TABLE training_items; PRAGMA user_version=8;",
        )
        .unwrap();
    let queries = [
        "SELECT payload FROM settings",
        "SELECT payload FROM segments",
        "SELECT payload FROM transcript_versions ORDER BY revision",
        "SELECT original || current FROM meeting_segments",
        "SELECT payload FROM meeting_titles",
        "SELECT payload FROM terminology_dictionaries ORDER BY id",
    ];
    let snapshot = |db: &Connection| -> Vec<Vec<String>> {
        queries
            .iter()
            .map(|query| {
                db.prepare(query)
                    .unwrap()
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .unwrap()
            })
            .collect()
    };
    let before = snapshot(&connection);
    let catalog = Store::open_catalog(&fixture.path).unwrap();
    assert_eq!(snapshot(&connection), before);
    assert_eq!(
        connection
            .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        9
    );
    let backup = Connection::open(catalog.migration_backup_path().unwrap()).unwrap();
    assert!(catalog
        .migration_backup_path()
        .unwrap()
        .to_string_lossy()
        .contains("pre-training-v9"));
    assert_eq!(
        backup
            .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        8
    );
    assert_eq!(snapshot(&backup), before);
    assert!(catalog.list_training_items(true).unwrap().is_empty());
    drop(catalog);
    assert!(Store::open_catalog(&fixture.path)
        .unwrap()
        .migration_backup_path()
        .is_none());
}
