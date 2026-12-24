#![expect(
    clippy::unwrap_used,
    reason = "Fixture setup and assertions fail immediately"
)]

use std::path::PathBuf;

use sidecue_core::{
    default_actions, derive_chat_title, validate_model_identifier, AgentAction, ChatAppearance,
    ChatMessageStatus, SelectionSnapshot, Settings, SourceType, Store, Theme, TranscriptAggregator,
    TranscriptFontFamily, TranscriptHypothesis, TranscriptState,
};
use serde_json::{json, Value};

fn snapshot(text: &str) -> SelectionSnapshot {
    let mut aggregator = TranscriptAggregator::default();
    let row = aggregator
        .apply(TranscriptHypothesis {
            kind: sidecue_core::HypothesisKind::Provider,
            session_id: "personalization-session".into(),
            source_id: "fixture-mic".into(),
            source_type: SourceType::Microphone,
            epoch: 0,
            start_ms: 1_000,
            end_ms: Some(2_000),
            text: text.into(),
            state: TranscriptState::Final,
            confidence: None,
            language: None,
        })
        .unwrap()
        .unwrap();
    aggregator
        .create_snapshot("personalization-session", text, &[row.id], 30)
        .unwrap()
}

struct DatabaseFixture {
    directory: PathBuf,
    path: PathBuf,
}
impl DatabaseFixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "sidecue-personalization-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("preferences.sqlite");
        Self { directory, path }
    }
    fn connection(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.path).unwrap()
    }
    fn raw_settings(&self) -> String {
        self.connection()
            .query_row("SELECT payload FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })
            .unwrap()
    }
    fn raw_chat_preferences(&self, id: &str) -> String {
        self.connection()
            .query_row(
                "SELECT payload FROM chat_preferences WHERE chat_id=?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }
}
impl Drop for DatabaseFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn legacy_serialized_fields_default_and_unknown_theme_is_rejected_at_api_boundary() {
    let old_settings: Settings =
        serde_json::from_value(json!({"language":"en","cloudConsent":true})).unwrap();
    assert_eq!(
        (old_settings.theme, old_settings.main_zoom_percent),
        (Theme::Light, 100)
    );
    assert!(old_settings.cloud_consent);
    let mut old_action = serde_json::to_value(default_actions().remove(0)).unwrap();
    old_action.as_object_mut().unwrap().remove("model");
    let old_action: AgentAction = serde_json::from_value(old_action).unwrap();
    assert!(old_action.model.is_none());
    let old_chat = Store::in_memory()
        .unwrap()
        .create_chat(&snapshot("legacy text"), &old_action)
        .unwrap();
    let mut old_json = serde_json::to_value(&old_chat).unwrap();
    for field in ["model", "appearance", "zoomPercent"] {
        old_json.as_object_mut().unwrap().remove(field);
    }
    let loaded: sidecue_core::ChatThread = serde_json::from_value(old_json).unwrap();
    assert_eq!(loaded.appearance, ChatAppearance::default());
    assert_eq!(loaded.zoom_percent, 100);
    assert!(loaded.model.is_none());
    assert!(serde_json::from_value::<Settings>(json!({"theme":"sepia"})).is_err());
    assert!(serde_json::from_value::<Settings>(json!({"mainZoomPercent":99.5})).is_err());
    let appearance: ChatAppearance =
        serde_json::from_value(json!({"fontFamily":"unknown"})).unwrap();
    assert_eq!(appearance, ChatAppearance::default());
}

#[test]
fn safe_model_identifiers_reject_whitespace_shell_metacharacters_and_oversized_names() {
    for model in ["gpt-6", "openai/gpt-6.1_codex", "A1", &"m".repeat(128)] {
        validate_model_identifier(model).unwrap();
    }
    for model in [
        "",
        "-flag",
        "../model",
        "my model",
        "model\n",
        "$(exec)",
        "model;exec",
        "model&exec",
        "model|exec",
        "model`exec",
        "model=other",
        "модель",
        &"m".repeat(129),
    ] {
        assert!(
            validate_model_identifier(model).is_err(),
            "accepted {model:?}"
        );
    }
    let mut action = default_actions().remove(0);
    action.model = Some("unsafe;name".into());
    assert!(Store::in_memory().unwrap().save_action(&action).is_err());
}

#[test]
fn chat_model_is_frozen_independently_from_future_action_edits_or_deletion() {
    let fixture = DatabaseFixture::new();
    let mut action = default_actions().remove(0);
    action.model = Some("model-one".into());
    let id = {
        let store = Store::open(&fixture.path).unwrap();
        store.save_action(&action).unwrap();
        let chat = store
            .create_chat(&snapshot("frozen original"), &action)
            .unwrap();
        assert_eq!(chat.model.as_deref(), Some("model-one"));
        let mut edited = action.clone();
        edited.model = Some("model-two".into());
        store.save_action(&edited).unwrap();
        store.delete_action(&action.id).unwrap();
        store.set_chat_zoom(&chat.id, 150).unwrap();
        store
            .set_chat_appearance(
                &chat.id,
                &ChatAppearance {
                    font_family: TranscriptFontFamily::Mono,
                    font_size_px: 20,
                },
            )
            .unwrap();
        assert!(store
            .create_chat_with_model(&snapshot("mismatch"), &action, Some("model-two"))
            .is_err());
        assert!(store
            .create_chat_with_model(&snapshot("mismatch"), &action, None)
            .is_err());
        chat.id
    };
    let store = Store::open(&fixture.path).unwrap();
    let chat = store.get_chat(&id).unwrap().unwrap();
    assert_eq!(chat.model.as_deref(), Some("model-one"));
    assert_eq!(chat.action.model.as_deref(), Some("model-one"));
    assert_eq!(
        store.list_chats().unwrap()[0].model.as_deref(),
        Some("model-one")
    );
}

#[test]
fn reliably_resolved_default_is_frozen_and_unknown_default_remains_honest_null() {
    let store = Store::in_memory().unwrap();
    let action = default_actions().remove(0);
    let unknown = store
        .create_chat(&snapshot("unknown model"), &action)
        .unwrap();
    let resolved = store
        .create_chat_with_model(
            &snapshot("resolved model"),
            &action,
            Some("local-config-model"),
        )
        .unwrap();
    assert!(unknown.model.is_none());
    assert!(resolved.action.model.is_none());
    assert_eq!(resolved.model.as_deref(), Some("local-config-model"));
    assert!(store
        .create_chat_with_model(&snapshot("invalid model"), &action, Some("unsafe model"))
        .is_err());
    assert_eq!(store.list_chats().unwrap().len(), 2);
}

#[test]
fn title_normalizes_unicode_whitespace_and_uses_frozen_action_and_word_boundaries() {
    assert_eq!(
        derive_chat_title("Объяснить", " \tRust\n\r без\u{00a0} потерь  "),
        "Объяснить: Rust без потерь"
    );
    assert_eq!(
        derive_chat_title("  My\n action ", " first\u{0000}second "),
        "My action: first second"
    );
    let text = "один два три четыре пять шесть семь восемь девять десять одиннадцать двенадцать тринадцать";
    let title = derive_chat_title("Объяснить", text);
    assert!(title.chars().count() <= 80 && title.len() <= 256 && title.ends_with('…'));
    let excerpt = title
        .strip_prefix("Объяснить: ")
        .unwrap()
        .trim_end_matches('…');
    assert!(text.starts_with(excerpt));
    assert!(text[excerpt.len()..].starts_with(' '));
}

#[test]
fn title_reserves_separator_and_excerpt_for_maximum_action_and_four_byte_unicode() {
    let store = Store::in_memory().unwrap();
    let mut action = default_actions().remove(0);
    action.title = "😀".repeat(64);
    assert_eq!(action.title.len(), 256);
    let text = "🦀".repeat(200);
    let chat = store.create_chat(&snapshot(&text), &action).unwrap();
    assert!(chat.title.chars().count() <= 80);
    assert!(chat.title.len() <= 256);
    assert!(chat.title.contains(": 🦀"));
    assert!(chat.title.ends_with('…'));
    assert_eq!(chat.action.title, action.title);
    assert_eq!(chat.snapshot.text, text);
    let long_word = derive_chat_title("Action", &"ж".repeat(400));
    assert!(long_word.ends_with('…') && long_word.chars().count() <= 80 && long_word.len() <= 256);
}

#[test]
fn targeted_main_and_chat_preferences_are_independent_persist_and_preserve_frozen_input() {
    let fixture = DatabaseFixture::new();
    let (first_id, second_id, expected_snapshot, expected_action) = {
        let store = Store::open(&fixture.path).unwrap();
        let mut settings = store.get_settings().unwrap();
        settings.cloud_consent = true;
        settings.agent_consent = true;
        settings.retention_days = 21;
        settings.codex_path = Some(r"C:\tools\custom-codex.exe".into());
        settings.transcript_appearance.font_size_px = 26;
        store.save_settings(&settings).unwrap();
        let selection = snapshot("independent styles");
        let action = default_actions().remove(0);
        let first = store.create_chat(&selection, &action).unwrap();
        let second = store.create_chat(&selection, &action).unwrap();
        let before = store
            .begin_turn(&first.id, "style-request", "question")
            .unwrap();
        let appearance = ChatAppearance {
            font_family: TranscriptFontFamily::Mono,
            font_size_px: 22,
        };
        store.set_chat_appearance(&first.id, &appearance).unwrap();
        store.set_chat_zoom(&first.id, 175).unwrap();
        store.set_main_zoom(125).unwrap();
        let changed = store.set_theme(Theme::Dark).unwrap();
        assert_eq!(
            (changed.main_zoom_percent, changed.theme),
            (125, Theme::Dark)
        );
        assert_eq!(
            changed.transcript_appearance,
            settings.transcript_appearance
        );
        assert!(changed.cloud_consent && changed.agent_consent);
        assert_eq!(changed.codex_path, settings.codex_path);
        assert_eq!(changed.retention_days, 21);
        let after = store.get_chat(&first.id).unwrap().unwrap();
        assert_eq!(after.messages, before.messages);
        assert_eq!(after.snapshot, before.snapshot);
        assert_eq!(after.action, before.action);
        assert_eq!(after.appearance, appearance);
        assert_eq!(store.get_chat(&second.id).unwrap().unwrap(), second);
        store
            .finish_chat_turn(
                &first.id,
                "style-request",
                ChatMessageStatus::Completed,
                None,
            )
            .unwrap();
        (first.id, second.id, selection, action)
    };
    let store = Store::open(&fixture.path).unwrap();
    let first = store.get_chat(&first_id).unwrap().unwrap();
    assert_eq!(
        (
            first.appearance.font_family,
            first.appearance.font_size_px,
            first.zoom_percent
        ),
        (TranscriptFontFamily::Mono, 22, 175)
    );
    let second = store.get_chat(&second_id).unwrap().unwrap();
    assert_eq!(second.appearance, ChatAppearance::default());
    assert_eq!(second.zoom_percent, 100);
    assert_eq!(first.snapshot, expected_snapshot);
    assert_eq!(first.action, expected_action);
    assert_eq!(
        (
            store.get_settings().unwrap().theme,
            store.get_settings().unwrap().main_zoom_percent
        ),
        (Theme::Dark, 125)
    );
}

#[test]
fn targeted_settings_updates_preserve_unknown_preferences_without_stale_bulk_overwrite() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut value = serde_json::to_value(store.get_settings().unwrap()).unwrap();
    value["futurePreference"] = json!({"custom":true});
    value["cloudConsent"] = json!(true);
    value["agentConsent"] = json!(true);
    fixture
        .connection()
        .execute(
            "UPDATE settings SET payload=?1 WHERE id=1",
            [serde_json::to_string(&value).unwrap()],
        )
        .unwrap();
    store.set_main_zoom(180).unwrap();
    store.set_theme(Theme::Dark).unwrap();
    let updated: Value = serde_json::from_str(&fixture.raw_settings()).unwrap();
    value["mainZoomPercent"] = json!(180);
    value["theme"] = json!("dark");
    assert_eq!(updated, value);
}

#[test]
fn corrupted_theme_and_main_zoom_fall_back_in_memory_without_rewriting_other_preferences() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut base = serde_json::to_value(store.get_settings().unwrap()).unwrap();
    base["language"] = json!("multi");
    base["cloudConsent"] = json!(true);
    base["agentConsent"] = json!(true);
    for invalid in [
        Value::Null,
        json!("invalid"),
        json!(-1),
        json!(99.5),
        json!(true),
        json!([]),
        json!(u64::MAX),
        json!(1.0e300),
        json!(74),
        json!(201),
    ] {
        let mut value = base.clone();
        value["theme"] = invalid.clone();
        value["mainZoomPercent"] = invalid;
        let raw = serde_json::to_string(&value).unwrap();
        fixture
            .connection()
            .execute("UPDATE settings SET payload=?1 WHERE id=1", [&raw])
            .unwrap();
        let settings = store.get_settings().unwrap();
        assert_eq!(
            (settings.theme, settings.main_zoom_percent),
            (Theme::Light, 100)
        );
        assert_eq!(settings.language, "multi");
        assert!(settings.cloud_consent && settings.agent_consent);
        assert_eq!(fixture.raw_settings(), raw);
    }
}

#[test]
fn chat_display_field_fallback_preserves_valid_fields_model_and_raw_payload() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let chat = store
        .create_chat_with_model(
            &snapshot("fallback test"),
            &default_actions().remove(0),
            Some("frozen-model"),
        )
        .unwrap();
    let base = json!({"appearance":{"fontFamily":"mono","fontSizePx":24},"zoomPercent":150,"model":"frozen-model"});
    for (field, invalid, expected) in [
        ("fontFamily", json!("unknown"), json!("serif")),
        ("fontFamily", Value::Null, json!("serif")),
        ("fontSizePx", json!(-1), json!(14)),
        ("fontSizePx", json!(999), json!(14)),
        ("fontSizePx", json!(24.0), json!(14)),
        ("fontSizePx", json!("24"), json!(14)),
        ("fontSizePx", json!(u64::MAX), json!(14)),
    ] {
        let mut value = base.clone();
        value["appearance"][field] = invalid;
        let raw = serde_json::to_string(&value).unwrap();
        fixture
            .connection()
            .execute(
                "UPDATE chat_preferences SET payload=?1 WHERE chat_id=?2",
                rusqlite::params![raw, chat.id],
            )
            .unwrap();
        let loaded = store.get_chat(&chat.id).unwrap().unwrap();
        let loaded_value = serde_json::to_value(loaded.appearance).unwrap();
        assert_eq!(loaded_value[field], expected);
        assert_eq!(loaded.zoom_percent, 150);
        assert_eq!(loaded.model.as_deref(), Some("frozen-model"));
        assert_eq!(fixture.raw_chat_preferences(&chat.id), raw);
    }
    for invalid in [
        Value::Null,
        json!(-1),
        json!(74),
        json!(201),
        json!(150.0),
        json!("150"),
        json!({}),
        json!(u64::MAX),
    ] {
        let mut value = base.clone();
        value["zoomPercent"] = invalid;
        let raw = serde_json::to_string(&value).unwrap();
        fixture
            .connection()
            .execute(
                "UPDATE chat_preferences SET payload=?1 WHERE chat_id=?2",
                rusqlite::params![raw, chat.id],
            )
            .unwrap();
        let loaded = store.get_chat(&chat.id).unwrap().unwrap();
        assert_eq!(loaded.zoom_percent, 100);
        assert_eq!(loaded.appearance.font_size_px, 24);
        assert_eq!(loaded.appearance.font_family, TranscriptFontFamily::Mono);
        assert_eq!(fixture.raw_chat_preferences(&chat.id), raw);
    }
}

#[test]
fn invalid_display_saves_preserve_previous_preferences_and_zoom_boundaries_are_accepted() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let chat = store
        .create_chat(&snapshot("size boundaries"), &default_actions().remove(0))
        .unwrap();
    for percent in [75, 200] {
        assert_eq!(
            store.set_main_zoom(percent).unwrap().main_zoom_percent,
            percent
        );
        assert_eq!(
            store.set_chat_zoom(&chat.id, percent).unwrap().zoom_percent,
            percent
        );
    }
    for size in [12, 28] {
        store
            .set_chat_appearance(
                &chat.id,
                &ChatAppearance {
                    font_size_px: size,
                    ..ChatAppearance::default()
                },
            )
            .unwrap();
    }
    let before = store.get_chat(&chat.id).unwrap().unwrap();
    let raw = fixture.raw_chat_preferences(&chat.id);
    let settings_raw = fixture.raw_settings();
    for invalid in [0, 74, 201, u32::MAX] {
        assert!(store.set_main_zoom(invalid).is_err());
        assert!(store.set_chat_zoom(&chat.id, invalid).is_err());
        assert_eq!(fixture.raw_settings(), settings_raw);
        assert_eq!(fixture.raw_chat_preferences(&chat.id), raw);
    }
    for invalid in [0, 11, 29, u32::MAX] {
        assert!(store
            .set_chat_appearance(
                &chat.id,
                &ChatAppearance {
                    font_size_px: invalid,
                    ..ChatAppearance::default()
                }
            )
            .is_err());
        assert_eq!(store.get_chat(&chat.id).unwrap().unwrap(), before);
        assert_eq!(fixture.raw_chat_preferences(&chat.id), raw);
    }
}

#[test]
fn v2_upgrade_migrates_bare_titles_from_frozen_data_preserves_custom_title_and_old_models() {
    let fixture = DatabaseFixture::new();
    let selection = snapshot(" old\n selected   subject ");
    let mut action = default_actions().remove(0);
    action.title = "Original action".into();
    let (legacy_id, custom_id) = {
        let store = Store::open(&fixture.path).unwrap();
        store.save_action(&action).unwrap();
        let legacy = store.create_chat(&selection, &action).unwrap();
        let custom = store.create_chat(&selection, &action).unwrap();
        store
            .begin_turn(&legacy.id, "legacy-request", "previous user question")
            .unwrap();
        store
            .append_chat_delta(&legacy.id, "legacy-request", "previous answer")
            .unwrap();
        store
            .finish_chat_turn(
                &legacy.id,
                "legacy-request",
                ChatMessageStatus::Completed,
                None,
            )
            .unwrap();
        let mut changed = action.clone();
        changed.title = "Edited live action".into();
        changed.model = Some("new-model".into());
        store.save_action(&changed).unwrap();
        (legacy.id, custom.id)
    };
    let settings_raw = fixture.raw_settings();
    {
        let connection = fixture.connection();
        let mut old_action = serde_json::to_value(&action).unwrap();
        old_action.as_object_mut().unwrap().remove("model");
        connection
            .execute(
                "UPDATE chats SET title=?1,action_json=?2 WHERE id=?3",
                rusqlite::params![
                    action.title,
                    serde_json::to_string(&old_action).unwrap(),
                    legacy_id
                ],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE chats SET title='Custom existing title' WHERE id=?1",
                [&custom_id],
            )
            .unwrap();
        connection
            .execute_batch("DROP TABLE chat_preferences; PRAGMA user_version=2;")
            .unwrap();
    }
    for _ in 0..2 {
        let store = Store::open(&fixture.path).unwrap();
        let legacy = store.get_chat(&legacy_id).unwrap().unwrap();
        assert_eq!(legacy.title, "Original action: old selected subject");
        assert_eq!(legacy.action.title, "Original action");
        assert!(legacy.model.is_none());
        assert_eq!(legacy.appearance, ChatAppearance::default());
        assert_eq!(legacy.zoom_percent, 100);
        assert_eq!(legacy.messages[0].text, "previous user question");
        assert_eq!(legacy.messages[1].text, "previous answer");
        assert_eq!(
            store.get_chat(&custom_id).unwrap().unwrap().title,
            "Custom existing title"
        );
        let summary = store
            .list_chats()
            .unwrap()
            .into_iter()
            .find(|row| row.id == legacy_id)
            .unwrap();
        assert_eq!(summary.action_title, "Original action");
        assert_eq!(summary.title, legacy.title);
        assert_eq!(fixture.raw_settings(), settings_raw);
    }
    let version: u32 = fixture
        .connection()
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 9);
}
