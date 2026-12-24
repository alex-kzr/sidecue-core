#![expect(
    clippy::unwrap_used,
    reason = "Fixtures and assertions fail immediately"
)]

use std::path::PathBuf;

use sidecue_core::{
    default_actions, render_chat_prompt, AgentAction, ChatAppearance, ChatMessageStatus,
    SelectionSnapshot, SourceType, Store, TranscriptAggregator, TranscriptHypothesis,
    TranscriptState,
};
use serde_json::{json, Value};

fn snapshot() -> SelectionSnapshot {
    let mut transcript = TranscriptAggregator::default();
    let segment = transcript
        .apply(TranscriptHypothesis {
            kind: sidecue_core::HypothesisKind::Provider,
            session_id: "chat-model-fixture".into(),
            source_id: "fixture-microphone".into(),
            source_type: SourceType::Microphone,
            epoch: 0,
            start_ms: 1_000,
            end_ms: Some(2_000),
            text: "Frozen selected context".into(),
            state: TranscriptState::Final,
            confidence: None,
            language: None,
        })
        .unwrap()
        .unwrap();
    transcript
        .create_snapshot("chat-model-fixture", &segment.text, &[segment.id], 0)
        .unwrap()
}

fn explicit_action() -> AgentAction {
    AgentAction {
        model: Some("original-model".into()),
        ..default_actions().remove(0)
    }
}

struct DatabaseFixture {
    directory: PathBuf,
    path: PathBuf,
}

impl DatabaseFixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("sidecue-chat-model-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("transcript.sqlite");
        Self { directory, path }
    }

    fn raw_preferences(&self, chat_id: &str) -> String {
        rusqlite::Connection::open(&self.path)
            .unwrap()
            .query_row(
                "SELECT payload FROM chat_preferences WHERE chat_id=?1",
                [chat_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn set_preferences(&self, chat_id: &str, value: &Value) {
        rusqlite::Connection::open(&self.path)
            .unwrap()
            .execute(
                "UPDATE chat_preferences SET payload=?1 WHERE chat_id=?2",
                rusqlite::params![serde_json::to_string(value).unwrap(), chat_id],
            )
            .unwrap();
    }
}

impl Drop for DatabaseFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn model_switch_preserves_history_frozen_input_other_chats_and_global_configuration() {
    let store = Store::in_memory().unwrap();
    let action = explicit_action();
    store.save_action(&action).unwrap();
    let first = store.create_chat(&snapshot(), &action).unwrap();
    let second = store.create_chat(&snapshot(), &action).unwrap();
    let settings = store.get_settings().unwrap();
    let actions = store.list_actions().unwrap();
    store
        .begin_turn(&first.id, "first", "First question")
        .unwrap();
    store
        .append_chat_delta(&first.id, "first", "Saved answer")
        .unwrap();
    store
        .finish_chat_turn(&first.id, "first", ChatMessageStatus::Completed, None)
        .unwrap();
    let before = store.get_chat(&first.id).unwrap().unwrap();
    let after = store
        .set_chat_model(&first.id, Some("provider/new-model"))
        .unwrap();
    assert_eq!(after.model.as_deref(), Some("provider/new-model"));
    assert!(after.model_override);
    assert_eq!(after.model_revision, 1);
    assert_eq!(after.messages, before.messages);
    assert_eq!(after.action, before.action);
    assert_eq!(after.snapshot, before.snapshot);
    assert_eq!(after.title, before.title);
    assert_eq!(after.created_at, before.created_at);
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(store.get_chat(&second.id).unwrap().unwrap(), second);
    assert_eq!(store.get_settings().unwrap(), settings);
    assert_eq!(store.list_actions().unwrap(), actions);
    let followup = store
        .begin_turn(&first.id, "next", "Follow-up question")
        .unwrap();
    assert_eq!(followup.model, after.model);
    let prompt = render_chat_prompt(&followup, "next").unwrap();
    assert!(prompt.contains("Frozen selected context"));
    assert!(prompt.contains("First question"));
    assert!(prompt.contains("Saved answer"));
    assert!(prompt.contains("Follow-up question"));
}

#[test]
fn explicit_null_is_persisted_across_reopen_without_falling_back_to_original_action() {
    let fixture = DatabaseFixture::new();
    let expected = {
        let store = Store::open(&fixture.path).unwrap();
        let chat = store.create_chat(&snapshot(), &explicit_action()).unwrap();
        store.set_chat_model(&chat.id, Some("new-model")).unwrap();
        let cleared = store.set_chat_model(&chat.id, None).unwrap();
        assert_eq!(cleared.model_revision, 2);
        assert!(cleared.model.is_none());
        assert_eq!(cleared.action.model.as_deref(), Some("original-model"));
        cleared
    };
    for _ in 0..2 {
        let store = Store::open(&fixture.path).unwrap();
        assert_eq!(store.get_chat(&expected.id).unwrap().unwrap(), expected);
        let summary = store.list_chats().unwrap().remove(0);
        assert!(summary.model.is_none());
        assert_eq!(summary.model_revision, 2);
    }
    let preferences: Value = serde_json::from_str(&fixture.raw_preferences(&expected.id)).unwrap();
    assert_eq!(preferences["model"], Value::Null);
    assert_eq!(preferences["modelOverride"], true);
}

#[test]
fn pending_and_running_model_changes_are_rejected_atomically_but_other_chat_can_change() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let first = store.create_chat(&snapshot(), &explicit_action()).unwrap();
    let second = store.create_chat(&snapshot(), &explicit_action()).unwrap();
    store.begin_turn(&first.id, "active", "Question").unwrap();
    let preferences = fixture.raw_preferences(&first.id);
    for running in [false, true] {
        if running {
            store.mark_chat_running(&first.id, "active").unwrap();
        }
        let before = store.get_chat(&first.id).unwrap().unwrap();
        for model in [None, Some("new-model"), Some("original-model")] {
            assert!(store.set_chat_model(&first.id, model).is_err());
            assert_eq!(store.get_chat(&first.id).unwrap().unwrap(), before);
            assert_eq!(fixture.raw_preferences(&first.id), preferences);
        }
    }
    assert_eq!(
        store
            .set_chat_model(&second.id, Some("second-model"))
            .unwrap()
            .model
            .as_deref(),
        Some("second-model")
    );
    store
        .finish_chat_turn(&first.id, "active", ChatMessageStatus::Cancelled, None)
        .unwrap();
    assert_eq!(
        store
            .set_chat_model(&first.id, None)
            .unwrap()
            .model_revision,
        1
    );
}

#[test]
fn failed_and_cancelled_history_survives_switch_and_retry_with_new_model() {
    let store = Store::in_memory().unwrap();
    let chat = store.create_chat(&snapshot(), &explicit_action()).unwrap();
    store
        .begin_turn(&chat.id, "unavailable", "Retry this exact question")
        .unwrap();
    store
        .finish_chat_turn(
            &chat.id,
            "unavailable",
            ChatMessageStatus::Failed,
            Some("The selected model is unavailable"),
        )
        .unwrap();
    store
        .set_chat_model(&chat.id, Some("available-model"))
        .unwrap();
    store
        .begin_turn(&chat.id, "cancelled", "Retry this exact question")
        .unwrap();
    store
        .append_chat_delta(&chat.id, "cancelled", "Partial answer")
        .unwrap();
    store
        .finish_chat_turn(&chat.id, "cancelled", ChatMessageStatus::Cancelled, None)
        .unwrap();
    store.set_chat_model(&chat.id, Some("third-model")).unwrap();
    let retry = store
        .begin_turn(&chat.id, "retry", "Retry this exact question")
        .unwrap();
    assert_eq!(retry.model.as_deref(), Some("third-model"));
    assert_eq!(retry.messages[1].status, ChatMessageStatus::Failed);
    assert_eq!(retry.messages[3].status, ChatMessageStatus::Cancelled);
    assert_eq!(retry.messages[3].text, "Partial answer");
    assert!(render_chat_prompt(&retry, "retry")
        .unwrap()
        .contains("Partial answer"));
}

#[test]
fn model_updates_and_later_appearance_updates_preserve_unknown_preference_fields() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let chat = store.create_chat(&snapshot(), &explicit_action()).unwrap();
    let mut value: Value = serde_json::from_str(&fixture.raw_preferences(&chat.id)).unwrap();
    value["futurePreference"] = json!({"nested":[1,"keep this",true]});
    fixture.set_preferences(&chat.id, &value);
    store.set_chat_model(&chat.id, Some("new-model")).unwrap();
    store
        .set_chat_appearance(&chat.id, &ChatAppearance::default())
        .unwrap();
    store.set_chat_zoom(&chat.id, 150).unwrap();
    value["model"] = json!("new-model");
    value["modelOverride"] = json!(true);
    value["modelRevision"] = json!(1);
    value["zoomPercent"] = json!(150);
    assert_eq!(
        serde_json::from_str::<Value>(&fixture.raw_preferences(&chat.id)).unwrap(),
        value
    );
    let changed = store.set_chat_model(&chat.id, Some("new-model")).unwrap();
    assert_eq!(changed.model_revision, 2);
    assert_eq!(changed.zoom_percent, 150);
}

#[test]
fn legacy_preferences_keep_original_model_validation_until_authorized_override() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let action = explicit_action();
    let chat = store.create_chat(&snapshot(), &action).unwrap();
    let legacy = json!({"model":"original-model","appearance":{"fontFamily":"mono","fontSizePx":18},"zoomPercent":125,"future":"untouched"});
    fixture.set_preferences(&chat.id, &legacy);
    let raw = fixture.raw_preferences(&chat.id);
    let loaded = store.get_chat(&chat.id).unwrap().unwrap();
    assert!(!loaded.model_override);
    assert_eq!(loaded.model_revision, 0);
    assert_eq!(fixture.raw_preferences(&chat.id), raw);
    let mut invalid = legacy.clone();
    invalid["model"] = json!("different-model");
    for flag in [
        None,
        Some(json!(false)),
        Some(json!("true")),
        Some(Value::Null),
    ] {
        let mut value = invalid.clone();
        if let Some(flag) = flag {
            value["modelOverride"] = flag;
        }
        fixture.set_preferences(&chat.id, &value);
        let before = fixture.raw_preferences(&chat.id);
        assert!(store.get_chat(&chat.id).is_err());
        assert!(store.list_chats().is_err());
        assert_eq!(fixture.raw_preferences(&chat.id), before);
    }
    fixture.set_preferences(&chat.id, &legacy);
    let changed = store
        .set_chat_model(&chat.id, Some("different-model"))
        .unwrap();
    assert!(changed.model_override);
    assert_eq!(changed.appearance.font_size_px, 18);
    assert_eq!(changed.zoom_percent, 125);
    assert!(store
        .create_chat_with_model(&snapshot(), &action, Some("different-model"))
        .is_err());
    assert!(store
        .create_chat_with_model(&snapshot(), &action, None)
        .is_err());
}

#[test]
fn unsafe_model_identifiers_and_revision_overflow_leave_saved_history_and_preferences_intact() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let chat = store.create_chat(&snapshot(), &explicit_action()).unwrap();
    let before = fixture.raw_preferences(&chat.id);
    for model in [
        "",
        "--model",
        "bad model",
        "bad\nmodel",
        "model;echo",
        "`secret`",
        "a$(secret)",
    ] {
        assert!(store.set_chat_model(&chat.id, Some(model)).is_err());
        assert_eq!(fixture.raw_preferences(&chat.id), before);
        assert_eq!(store.get_chat(&chat.id).unwrap().unwrap(), chat);
    }
    let mut saturated: Value = serde_json::from_str(&before).unwrap();
    saturated["modelRevision"] = json!(u32::MAX);
    fixture.set_preferences(&chat.id, &saturated);
    let before = fixture.raw_preferences(&chat.id);
    assert!(store.set_chat_model(&chat.id, Some("new-model")).is_err());
    assert_eq!(fixture.raw_preferences(&chat.id), before);
    assert!(store
        .set_chat_model("missing-chat", Some("new-model"))
        .is_err());
}

#[test]
fn missing_legacy_preference_row_is_recreated_only_for_the_changed_chat() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let chat = store.create_chat(&snapshot(), &explicit_action()).unwrap();
    rusqlite::Connection::open(&fixture.path)
        .unwrap()
        .execute("DELETE FROM chat_preferences WHERE chat_id=?1", [&chat.id])
        .unwrap();
    assert_eq!(store.get_chat(&chat.id).unwrap().unwrap(), chat);
    let changed = store.set_chat_model(&chat.id, None).unwrap();
    assert_eq!(changed.model_revision, 1);
    assert!(changed.model_override && changed.model.is_none());
    assert_eq!(changed.snapshot, chat.snapshot);
    assert_eq!(changed.action, chat.action);
}
