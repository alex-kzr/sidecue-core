#![expect(
    clippy::unwrap_used,
    reason = "Fixture setup and assertions fail immediately"
)]

use std::path::PathBuf;

use sidecue_core::{
    default_actions, ChatMessageStatus, Settings, SourceType, Store, Theme, TranscriptAggregator,
    TranscriptFontFamily, TranscriptHypothesis, TranscriptState,
};
use serde_json::{json, Value};

struct DatabaseFixture {
    directory: PathBuf,
    path: PathBuf,
}

impl DatabaseFixture {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!(
            "sidecue-settings-startup-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("settings.sqlite");
        Self { directory, path }
    }

    fn write_raw(&self, payload: &str) {
        rusqlite::Connection::open(&self.path)
            .unwrap()
            .execute("UPDATE settings SET payload=?1 WHERE id=1", [payload])
            .unwrap();
    }

    fn read_raw(&self) -> String {
        rusqlite::Connection::open(&self.path)
            .unwrap()
            .query_row("SELECT payload FROM settings WHERE id=1", [], |row| {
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

fn custom_settings(language: &str) -> Settings {
    let mut settings = Settings {
        language: language.to_owned(),
        theme: Theme::Dark,
        main_zoom_percent: 125,
        endpointing_ms: 800,
        capture_frame_ms: 40,
        transport_packet_ms: 200,
        retention_days: 21,
        codex_path: Some(r"C:\fixture\custom-codex.exe".into()),
        cloud_consent: true,
        agent_consent: true,
        ..Settings::default()
    };
    settings.transcript_appearance.font_family = TranscriptFontFamily::Mono;
    settings.transcript_appearance.font_size_px = 22;
    settings
}

#[test]
fn russian_english_and_multi_save_close_and_reopen_with_all_preferences_unchanged() {
    let fixture = DatabaseFixture::new();
    for language in ["ru", "en", "multi"] {
        let expected = custom_settings(language);
        let encoded = serde_json::to_string(&expected).unwrap();
        assert_eq!(
            serde_json::from_str::<Settings>(&encoded).unwrap(),
            expected
        );
        {
            let store = Store::open(&fixture.path).unwrap();
            store.save_settings(&expected).unwrap();
            assert_eq!(store.get_settings().unwrap(), expected);
        }
        let raw = fixture.read_raw();
        for _ in 0..2 {
            let store = Store::open(&fixture.path).unwrap();
            assert_eq!(
                store.get_settings().unwrap(),
                expected,
                "language={language}"
            );
            assert_eq!(fixture.read_raw(), raw);
        }
    }
}

#[test]
fn legacy_russian_english_and_multi_json_reopen_without_rewriting_original_payload() {
    let fixture = DatabaseFixture::new();
    drop(Store::open(&fixture.path).unwrap());
    for language in ["ru", "en", "multi"] {
        let old_json = json!({
            "language": language, "endpointingMs": 500, "retentionDays": 21,
            "codexPath": "C:\\fixture\\legacy-codex.exe",
            "cloudConsent": true, "agentConsent": false,
        });
        let raw = serde_json::to_string_pretty(&old_json).unwrap();
        fixture.write_raw(&raw);
        let expected: Settings = serde_json::from_value(old_json).unwrap();
        for _ in 0..2 {
            let store = Store::open(&fixture.path).unwrap();
            assert_eq!(
                store.get_settings().unwrap(),
                expected,
                "legacy language={language}"
            );
            assert_eq!(fixture.read_raw(), raw);
        }
    }
}

#[test]
fn invalid_stored_language_recovers_startup_without_resetting_preferences_or_history() {
    let fixture = DatabaseFixture::new();
    let expected = custom_settings("ru");
    let (row, selection, chat) = {
        let store = Store::open(&fixture.path).unwrap();
        store.save_settings(&expected).unwrap();
        let mut aggregator = TranscriptAggregator::default();
        let row = aggregator
            .apply(TranscriptHypothesis {
                kind: sidecue_core::HypothesisKind::Provider,
                session_id: "language-recovery-session".into(),
                source_id: "fixture-mic".into(),
                source_type: SourceType::Microphone,
                epoch: 0,
                start_ms: 1_000,
                end_ms: Some(2_000),
                text: "synthetic retained transcript".into(),
                state: TranscriptState::Final,
                confidence: None,
                language: Some("ru".into()),
            })
            .unwrap()
            .unwrap();
        let selection = aggregator
            .create_snapshot(
                &row.session_id,
                &row.text,
                std::slice::from_ref(&row.id),
                30,
            )
            .unwrap();
        store.save_final(&row).unwrap();
        store.save_snapshot(&selection).unwrap();
        let chat = store
            .create_chat(&selection, &default_actions().remove(0))
            .unwrap();
        store
            .begin_turn(&chat.id, "recovery-request", "retained user question")
            .unwrap();
        store
            .append_chat_delta(&chat.id, "recovery-request", "retained assistant answer")
            .unwrap();
        store
            .finish_chat_turn(
                &chat.id,
                "recovery-request",
                ChatMessageStatus::Completed,
                None,
            )
            .unwrap();
        let chat = store.get_chat(&chat.id).unwrap().unwrap();
        (row, selection, chat)
    };
    let mut base = serde_json::to_value(&expected).unwrap();
    base["futureUserPreference"] = json!({"custom":true});
    for invalid in [
        json!("ru-en"),
        json!("ru,en"),
        json!("unsupported"),
        json!(""),
        json!(" multi "),
        Value::Null,
        json!(true),
        json!(17),
        json!(["ru", "en"]),
        json!({"language":"multi"}),
    ] {
        let mut payload = base.clone();
        payload["language"] = invalid;
        let raw = serde_json::to_string_pretty(&payload).unwrap();
        fixture.write_raw(&raw);
        for _ in 0..2 {
            let store = Store::open(&fixture.path).unwrap();
            assert_eq!(store.get_settings().unwrap(), expected);
            assert_eq!(fixture.read_raw(), raw);
            assert_eq!(
                store.list_segments(&row.session_id, 10).unwrap(),
                vec![row.clone()]
            );
            assert_eq!(
                store.get_snapshot(&selection.id).unwrap().unwrap(),
                selection
            );
            assert_eq!(store.get_chat(&chat.id).unwrap().unwrap(), chat);
        }
    }
}

#[test]
fn missing_language_uses_russian_default_without_rewriting_other_saved_fields() {
    let fixture = DatabaseFixture::new();
    drop(Store::open(&fixture.path).unwrap());
    let expected = custom_settings("ru");
    let mut payload = serde_json::to_value(&expected).unwrap();
    payload.as_object_mut().unwrap().remove("language");
    let raw = serde_json::to_string_pretty(&payload).unwrap();
    fixture.write_raw(&raw);
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(store.get_settings().unwrap(), expected);
    assert_eq!(fixture.read_raw(), raw);
}

#[test]
fn invalid_language_save_is_rejected_without_mutating_previous_multi_configuration() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let expected = custom_settings("multi");
    store.save_settings(&expected).unwrap();
    let raw = fixture.read_raw();
    for invalid in ["ru-en", "ru,en", "unsupported", "", " multi "] {
        let mut rejected = expected.clone();
        rejected.language = invalid.to_owned();
        rejected.cloud_consent = false;
        rejected.agent_consent = false;
        assert!(store.save_settings(&rejected).is_err());
        assert_eq!(store.get_settings().unwrap(), expected);
        assert_eq!(fixture.read_raw(), raw);
    }
    drop(store);
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(store.get_settings().unwrap(), expected);
}

#[test]
fn legacy_asr_settings_keep_deepgram_without_rewriting_the_profile() {
    let fixture = DatabaseFixture::new();
    drop(Store::open(&fixture.path).unwrap());
    let mut payload = serde_json::to_value(Settings::default()).unwrap();
    for key in ["asrBackend", "asrModel", "asrPythonPath", "asrModelPath"] {
        payload.as_object_mut().unwrap().remove(key);
    }
    let raw = serde_json::to_string_pretty(&payload).unwrap();
    fixture.write_raw(&raw);
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(store.get_settings().unwrap(), Settings::default());
    assert_eq!(fixture.read_raw(), raw);
}

#[test]
fn local_asr_rejects_incompatible_model_and_language_without_changing_settings() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let previous = store.get_settings().unwrap();
    let mut invalid = previous.clone();
    invalid.asr_backend = "gigaam".into();
    invalid.language = "multi".into();
    assert!(store.save_settings(&invalid).is_err());
    invalid.language = "ru".into();
    invalid.asr_model = "parakeet-tdt-0.6b-v3".into();
    assert!(store.save_settings(&invalid).is_err());
    assert_eq!(store.get_settings().unwrap(), previous);
    invalid.asr_model = "v3_e2e_ctc".into();
    store.save_settings(&invalid).unwrap();
    assert_eq!(store.get_settings().unwrap().asr_model, "v3_e2e_ctc");
}

#[test]
fn session_asr_selection_is_immutable_and_survives_settings_changes() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut selected = Settings {
        asr_backend: "gigaam".into(),
        language: "ru".into(),
        ..Default::default()
    };
    store.save_session_asr_config("capture", &selected).unwrap();
    store.save_session_asr_config("capture", &selected).unwrap();
    let frozen = store.get_session_asr_config("capture").unwrap().unwrap();
    assert_eq!(
        (
            frozen.backend.as_str(),
            frozen.model.as_str(),
            frozen.language.as_str()
        ),
        ("gigaam", "v3_e2e_rnnt", "ru")
    );

    selected.asr_model = "v3_e2e_ctc".into();
    assert!(store.save_session_asr_config("capture", &selected).is_err());
    store.save_settings(&Settings::default()).unwrap();
    rusqlite::Connection::open(&fixture.path).unwrap().execute(
        "INSERT INTO sessions(id,created_at,created_ms) VALUES('capture','2026-10-14T00:00:00Z',1)", [],
    ).unwrap();
    assert_eq!(store.list_sessions().unwrap()[0].asr, Some(frozen.clone()));
    drop(store);
    let reopened = Store::open(&fixture.path).unwrap();
    assert_eq!(
        reopened.get_session_asr_config("capture").unwrap(),
        Some(frozen)
    );
    reopened.delete_session("capture").unwrap();
    assert!(reopened
        .get_session_asr_config("capture")
        .unwrap()
        .is_none());
}

#[test]
fn legacy_session_has_no_invented_asr_selection() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    rusqlite::Connection::open(&fixture.path).unwrap().execute(
        "INSERT INTO sessions(id,created_at,created_ms) VALUES('legacy','2026-10-14T00:00:00Z',1)", [],
    ).unwrap();
    assert_eq!(store.list_sessions().unwrap()[0].asr, None);
}
