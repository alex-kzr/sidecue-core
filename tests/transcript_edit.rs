#![expect(
    clippy::unwrap_used,
    reason = "Fixture setup and assertions should fail immediately"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use sidecue_core::{
    default_actions, render_prompt, CoreError, SourceType, Store, TranscriptAggregator,
    TranscriptHypothesis, TranscriptSegment, TranscriptState,
};

const SESSION: &str = "edit-fixture-session";

fn hypothesis(text: &str, state: TranscriptState) -> TranscriptHypothesis {
    TranscriptHypothesis {
        kind: sidecue_core::HypothesisKind::Provider,
        session_id: SESSION.into(),
        source_id: "fixture-mic".into(),
        source_type: SourceType::Microphone,
        epoch: 0,
        start_ms: 1_000,
        end_ms: Some(2_000),
        text: text.into(),
        state,
        confidence: Some(0.9),
        language: Some("ru".into()),
    }
}

fn final_row(aggregator: &mut TranscriptAggregator, store: &Store) -> TranscriptSegment {
    let row = aggregator
        .apply(hypothesis("raw provider words", TranscriptState::Final))
        .unwrap()
        .unwrap();
    store.save_final(&row).unwrap();
    row
}

fn edit(
    aggregator: &mut TranscriptAggregator,
    store: &Store,
    row: &TranscriptSegment,
    text: &str,
) -> TranscriptSegment {
    aggregator
        .validate_manual_revision(&row.session_id, &row.id, row.revision)
        .unwrap();
    let corrected = store
        .edit_final_segment(&row.session_id, &row.id, row.revision, text)
        .unwrap();
    aggregator
        .apply_manual_revision(corrected.clone(), row.revision)
        .unwrap();
    corrected
}

struct DatabaseFixture {
    directory: PathBuf,
    path: PathBuf,
}

impl DatabaseFixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "sidecue-transcript-edit-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("transcript.sqlite");
        Self { directory, path }
    }

    fn connection(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.path).unwrap()
    }

    fn payload(&self, id: &str) -> String {
        self.connection()
            .query_row("SELECT payload FROM segments WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

impl Drop for DatabaseFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn edits_preserve_exact_corrected_whitespace_and_first_raw_text() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    let first = edit(&mut aggregator, &store, &original, "  corrected\nwords  ");
    let second = edit(&mut aggregator, &store, &first, "second correction");
    assert_eq!(first.text, "  corrected\nwords  ");
    assert_eq!(first.stable_prefix, first.text);
    assert_eq!(first.revision, original.revision + 1);
    assert!(first.edited);
    assert_eq!(
        second.original_text.as_deref(),
        Some(original.text.as_str())
    );
    assert_eq!(second.revision, first.revision + 1);
    assert_eq!(
        store.get_final_segment(SESSION, &original.id).unwrap(),
        Some(second.clone())
    );
    assert_eq!(aggregator.segments(SESSION), vec![second]);
}

#[test]
fn manual_override_rejects_all_late_provider_states_and_direct_revision_updates() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    let corrected = edit(&mut aggregator, &store, &original, "corrected words");
    for state in [
        TranscriptState::Partial,
        TranscriptState::Stable,
        TranscriptState::Final,
    ] {
        assert!(aggregator
            .apply(hypothesis("late raw replacement", state))
            .unwrap()
            .is_none());
    }
    let mut forged_provider = original.clone();
    forged_provider.text = "late raw replacement".into();
    forged_provider
        .stable_prefix
        .clone_from(&forged_provider.text);
    forged_provider.revision = corrected.revision + 100;
    assert!(!aggregator.upsert(forged_provider.clone()).unwrap());
    store.save_final(&forged_provider).unwrap();
    assert_eq!(
        store.get_final_segment(SESSION, &original.id).unwrap(),
        Some(corrected.clone())
    );
    assert_eq!(aggregator.segments(SESSION), vec![corrected]);
}

#[test]
fn restore_retains_raw_marker_and_releases_provider_updates_with_monotonic_revision() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    let corrected = edit(&mut aggregator, &store, &original, "corrected words");
    let restored = store
        .restore_final_segment(SESSION, &original.id, corrected.revision)
        .unwrap();
    assert!(aggregator
        .apply_manual_revision(restored.clone(), corrected.revision)
        .unwrap());
    assert!(!restored.edited);
    assert_eq!(restored.text, original.text);
    assert_eq!(
        restored.original_text.as_deref(),
        Some(original.text.as_str())
    );
    assert_eq!(restored.revision, corrected.revision + 1);
    assert!(aggregator
        .apply(hypothesis(&original.text, TranscriptState::Final))
        .unwrap()
        .is_none());
    let updated = aggregator
        .apply(hypothesis("new provider final", TranscriptState::Final))
        .unwrap()
        .unwrap();
    store.save_final(&updated).unwrap();
    assert_eq!(updated.revision, restored.revision + 1);
    assert_eq!(updated.original_text, None);
    assert!(!updated.edited);
    assert_eq!(
        store.get_final_segment(SESSION, &original.id).unwrap(),
        Some(updated)
    );
}

#[test]
fn restart_or_resident_reset_hydrates_exact_persisted_revision_before_provider_update() {
    let fixture = DatabaseFixture::new();
    let original;
    let restored;
    {
        let store = Store::open(&fixture.path).unwrap();
        let mut aggregator = TranscriptAggregator::default();
        original = final_row(&mut aggregator, &store);
        let corrected = edit(&mut aggregator, &store, &original, "corrected words");
        restored = store
            .restore_final_segment(SESSION, &original.id, corrected.revision)
            .unwrap();
        aggregator
            .apply_manual_revision(restored.clone(), corrected.revision)
            .unwrap();
        aggregator.delete_session(SESSION);
        let input = hypothesis("provider after reset", TranscriptState::Final);
        assert_eq!(input.segment_id(), original.id);
        aggregator
            .upsert(
                store
                    .get_final_segment(SESSION, &input.segment_id())
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
        let updated = aggregator.apply(input).unwrap().unwrap();
        assert_eq!(updated.revision, restored.revision + 1);
    }
    let store = Store::open(&fixture.path).unwrap();
    let mut restarted = TranscriptAggregator::default();
    let input = hypothesis("provider after restart", TranscriptState::Final);
    restarted
        .upsert(
            store
                .get_final_segment(SESSION, &input.segment_id())
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    let updated = restarted.apply(input).unwrap().unwrap();
    assert_eq!(updated.revision, restored.revision + 1);
    assert_eq!(updated.original_text, None);
}

#[test]
fn wrong_session_stale_revision_and_other_channel_leave_original_rows_unchanged() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    let mut system_input = hypothesis("system original", TranscriptState::Final);
    system_input.source_id = "fixture-system".into();
    system_input.source_type = SourceType::System;
    let system = aggregator.apply(system_input).unwrap().unwrap();
    store.save_final(&system).unwrap();
    let corrected = edit(&mut aggregator, &store, &original, "mic corrected");
    assert!(matches!(
        store.edit_final_segment(SESSION, &original.id, original.revision, "stale"),
        Err(CoreError::RevisionConflict {
            expected: 1,
            current: 2,
            ..
        })
    ));
    assert!(store
        .edit_final_segment(
            "wrong-session",
            &original.id,
            corrected.revision,
            "cross session"
        )
        .is_err());
    assert!(aggregator
        .validate_manual_revision("wrong-session", &original.id, corrected.revision)
        .is_err());
    assert_eq!(
        store
            .get_final_segment("wrong-session", &original.id)
            .unwrap(),
        None
    );
    assert_eq!(
        store.get_final_segment(SESSION, &system.id).unwrap(),
        Some(system)
    );
    assert_eq!(
        store.get_final_segment(SESSION, &original.id).unwrap(),
        Some(corrected)
    );
}

#[test]
fn invalid_edit_requests_do_not_modify_the_persisted_payload() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    let before = fixture.payload(&original.id);
    for text in [
        "".to_owned(),
        " \n\t ".to_owned(),
        "x".repeat(65_537),
        "🙂".repeat(16_385),
    ] {
        assert!(store
            .edit_final_segment(SESSION, &original.id, original.revision, &text)
            .is_err());
    }
    for revision in [0, u64::MAX, original.revision + 1] {
        assert!(store
            .edit_final_segment(SESSION, &original.id, revision, "valid correction")
            .is_err());
    }
    assert_eq!(fixture.payload(&original.id), before);
    let exact_limit = "🙂".repeat(16_384);
    let corrected = edit(&mut aggregator, &store, &original, &exact_limit);
    assert_eq!(corrected.text.len(), 65_536);
}

#[test]
fn non_final_rows_and_invalid_manual_serializations_are_rejected() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let row = final_row(&mut aggregator, &store);
    let mut partial = row.clone();
    partial.state = TranscriptState::Partial;
    fixture
        .connection()
        .execute(
            "UPDATE segments SET payload=?1 WHERE id=?2",
            rusqlite::params![serde_json::to_string(&partial).unwrap(), row.id],
        )
        .unwrap();
    assert!(store
        .edit_final_segment(SESSION, &row.id, row.revision, "correction")
        .is_err());
    let mut partial_resident = TranscriptAggregator::default();
    partial_resident.upsert(partial.clone()).unwrap();
    assert!(partial_resident
        .validate_manual_revision(SESSION, &row.id, row.revision)
        .is_err());
    let mut forged = row.clone();
    forged.edited = true;
    assert!(forged.validate().is_err());
    forged.original_text = Some(row.text.clone());
    forged.state = TranscriptState::Partial;
    assert!(forged.validate().is_err());
    forged.state = TranscriptState::Final;
    forged.edited = false;
    forged.text = "not restored raw".into();
    assert!(forged.validate().is_err());
}

#[test]
fn snapshots_and_frozen_chat_keep_old_text_while_new_selection_and_context_use_correction() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    let mut next_input = hypothesis("selected second row", TranscriptState::Final);
    next_input.start_ms = 3_000;
    next_input.end_ms = Some(4_000);
    let next = aggregator.apply(next_input).unwrap().unwrap();
    store.save_final(&next).unwrap();
    let selected_ids = std::slice::from_ref(&next.id);
    let old = aggregator
        .create_snapshot(SESSION, &next.text, selected_ids, 30)
        .unwrap();
    store.save_snapshot(&old).unwrap();
    let action = default_actions().remove(0);
    let chat = store.create_chat(&old, &action).unwrap();
    let corrected = edit(
        &mut aggregator,
        &store,
        &original,
        "effective corrected context",
    );
    let new_context = aggregator
        .create_snapshot(SESSION, &next.text, selected_ids, 30)
        .unwrap();
    assert_eq!(new_context.context_segments[0], corrected);
    assert_eq!(
        new_context.context_before.as_deref(),
        Some("effective corrected context")
    );
    assert!(render_prompt(&action, &new_context)
        .unwrap()
        .contains("effective corrected context"));
    assert!(!render_prompt(&action, &new_context)
        .unwrap()
        .contains(&original.text));
    assert_eq!(store.get_snapshot(&old.id).unwrap(), Some(old.clone()));
    assert_eq!(store.get_chat(&chat.id).unwrap().unwrap().snapshot, old);
    let new_selection = aggregator
        .create_snapshot(
            SESSION,
            &corrected.text,
            std::slice::from_ref(&corrected.id),
            0,
        )
        .unwrap();
    assert_eq!(new_selection.text, corrected.text);
    assert_eq!(
        new_selection.segment_revisions[&corrected.id],
        corrected.revision
    );
    let previous_selection = aggregator
        .create_snapshot_at_revisions(
            SESSION,
            &original.text,
            std::slice::from_ref(&original.id),
            &BTreeMap::from([(original.id.clone(), original.revision)]),
            0,
        )
        .unwrap();
    assert_eq!(
        previous_selection.segment_revisions[&original.id],
        original.revision
    );
    assert_eq!(previous_selection.text, original.text);
}

#[test]
fn corrected_and_restored_rows_persist_across_reopen_without_late_provider_overwrite() {
    let fixture = DatabaseFixture::new();
    let corrected;
    {
        let store = Store::open(&fixture.path).unwrap();
        let mut aggregator = TranscriptAggregator::default();
        let original = final_row(&mut aggregator, &store);
        corrected = edit(&mut aggregator, &store, &original, "persisted correction");
    }
    let restored;
    {
        let store = Store::open(&fixture.path).unwrap();
        let loaded = store
            .get_final_segment(SESSION, &corrected.id)
            .unwrap()
            .unwrap();
        assert_eq!(loaded, corrected);
        let mut aggregator = TranscriptAggregator::default();
        assert!(aggregator.upsert(loaded).unwrap());
        assert!(aggregator
            .apply(hypothesis(
                "late final after restart",
                TranscriptState::Final
            ))
            .unwrap()
            .is_none());
        restored = store
            .restore_final_segment(SESSION, &corrected.id, corrected.revision)
            .unwrap();
        aggregator
            .apply_manual_revision(restored.clone(), corrected.revision)
            .unwrap();
    }
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(
        store.get_final_segment(SESSION, &corrected.id).unwrap(),
        Some(restored)
    );
}

#[test]
fn version_three_migration_leaves_legacy_segment_snapshot_and_chat_json_untouched() {
    let fixture = DatabaseFixture::new();
    let original;
    let snapshot_id;
    let chat_id;
    {
        let store = Store::open(&fixture.path).unwrap();
        let mut aggregator = TranscriptAggregator::default();
        original = final_row(&mut aggregator, &store);
        let snapshot = aggregator
            .create_snapshot(
                SESSION,
                &original.text,
                std::slice::from_ref(&original.id),
                30,
            )
            .unwrap();
        snapshot_id = snapshot.id.clone();
        store.save_snapshot(&snapshot).unwrap();
        chat_id = store
            .create_chat(&snapshot, &default_actions().remove(0))
            .unwrap()
            .id;
    }
    let connection = fixture.connection();
    let mut legacy_json = serde_json::to_value(&original).unwrap();
    legacy_json.as_object_mut().unwrap().remove("originalText");
    legacy_json.as_object_mut().unwrap().remove("edited");
    let legacy = serde_json::to_string(&legacy_json).unwrap();
    connection
        .execute(
            "UPDATE segments SET payload=?1 WHERE id=?2",
            rusqlite::params![legacy, original.id],
        )
        .unwrap();
    connection.pragma_update(None, "user_version", 3).unwrap();
    let old_snapshot: String = connection
        .query_row(
            "SELECT payload FROM snapshots WHERE id=?1",
            [&snapshot_id],
            |row| row.get(0),
        )
        .unwrap();
    let old_chat: String = connection
        .query_row(
            "SELECT snapshot_json FROM chats WHERE id=?1",
            [&chat_id],
            |row| row.get(0),
        )
        .unwrap();
    drop(connection);
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(
        store.get_final_segment(SESSION, &original.id).unwrap(),
        Some(original.clone())
    );
    assert_eq!(fixture.payload(&original.id), legacy);
    let connection = fixture.connection();
    let version: u32 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 9);
    let loaded_snapshot: String = connection
        .query_row(
            "SELECT payload FROM snapshots WHERE id=?1",
            [&snapshot_id],
            |row| row.get(0),
        )
        .unwrap();
    let loaded_chat: String = connection
        .query_row(
            "SELECT snapshot_json FROM chats WHERE id=?1",
            [&chat_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(loaded_snapshot, old_snapshot);
    assert_eq!(loaded_chat, old_chat);
    let corrected = store
        .edit_final_segment(SESSION, &original.id, original.revision, "legacy corrected")
        .unwrap();
    assert_eq!(
        corrected.original_text.as_deref(),
        Some(original.text.as_str())
    );
}

#[test]
fn nonresident_history_edits_persist_without_resurrecting_volatile_session_rows() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    aggregator.delete_session(SESSION);
    aggregator
        .validate_manual_revision(SESSION, &original.id, original.revision)
        .unwrap();
    let corrected = store
        .edit_final_segment(
            SESSION,
            &original.id,
            original.revision,
            "history corrected",
        )
        .unwrap();
    assert!(!aggregator
        .apply_manual_revision(corrected.clone(), original.revision)
        .unwrap());
    assert!(aggregator.segments(SESSION).is_empty());
    assert_eq!(
        store.get_final_segment(SESSION, &original.id).unwrap(),
        Some(corrected)
    );
}

#[test]
fn manual_mirror_rejects_forged_metadata_and_preserves_resident_row() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    let corrected = store
        .edit_final_segment(SESSION, &original.id, original.revision, "corrected")
        .unwrap();
    let mut forged = corrected.clone();
    forged.language = Some("en".into());
    assert!(aggregator
        .apply_manual_revision(forged, original.revision)
        .is_err());
    assert_eq!(aggregator.segments(SESSION), vec![original.clone()]);
    assert!(aggregator
        .apply_manual_revision(corrected, original.revision)
        .unwrap());
}

#[test]
fn idempotent_retries_preserve_revision_and_sqlite_revision_overflow_is_rejected() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = final_row(&mut aggregator, &store);
    assert_eq!(
        store
            .restore_final_segment(SESSION, &original.id, original.revision)
            .unwrap(),
        original
    );
    let corrected = edit(&mut aggregator, &store, &original, "corrected");
    assert_eq!(
        store
            .edit_final_segment(SESSION, &corrected.id, corrected.revision, &corrected.text)
            .unwrap(),
        corrected
    );
    let mut maximum = hypothesis("maximum revision", TranscriptState::Final);
    maximum.start_ms = 5_000;
    maximum.end_ms = Some(6_000);
    let mut row = aggregator.apply(maximum).unwrap().unwrap();
    row.revision = i64::MAX as u64;
    store.save_final(&row).unwrap();
    assert!(store
        .edit_final_segment(SESSION, &row.id, row.revision, "overflow")
        .is_err());
    assert_eq!(
        store.get_final_segment(SESSION, &row.id).unwrap(),
        Some(row)
    );
}

#[test]
fn original_text_counts_toward_recent_revision_and_snapshot_context_bounds() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = aggregator
        .apply(hypothesis(&"x".repeat(65_536), TranscriptState::Final))
        .unwrap()
        .unwrap();
    store.save_final(&original).unwrap();
    let first = edit(&mut aggregator, &store, &original, "first correction");
    let mut current = first.clone();
    for index in 0..140 {
        current = edit(
            &mut aggregator,
            &store,
            &current,
            &format!("correction {index}"),
        );
    }
    assert!(matches!(
        aggregator.create_snapshot_at_revisions(
            SESSION,
            &first.text,
            std::slice::from_ref(&first.id),
            &BTreeMap::from([(first.id.clone(), first.revision)]),
            0
        ),
        Err(CoreError::UnknownRevision { .. })
    ));
    let mut next_input = hypothesis("next row", TranscriptState::Final);
    next_input.start_ms = 3_000;
    next_input.end_ms = Some(4_000);
    let next = aggregator.apply(next_input).unwrap().unwrap();
    let snapshot = aggregator
        .create_snapshot(SESSION, &next.text, std::slice::from_ref(&next.id), 30)
        .unwrap();
    assert!(snapshot.context_segments.is_empty());
    assert_eq!(snapshot.context_before, None);
    assert_eq!(aggregator.segments(SESSION).len(), 2);
}
