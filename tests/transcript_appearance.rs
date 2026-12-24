#![expect(
    clippy::unwrap_used,
    reason = "Test fixtures and assertions deliberately fail immediately on errors"
)]

use std::path::PathBuf;

use sidecue_core::{Settings, Store, TranscriptAppearance, TranscriptFontFamily};
use serde_json::{json, Value};

struct DatabaseFixture {
    directory: PathBuf,
    path: PathBuf,
}

impl DatabaseFixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("sidecue-appearance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("settings.sqlite");
        drop(Store::open(&path).unwrap());
        Self { directory, path }
    }

    fn set_raw_settings(&self, payload: &str) {
        let connection = rusqlite::Connection::open(&self.path).unwrap();
        connection
            .execute("UPDATE settings SET payload=?1 WHERE id=1", [payload])
            .unwrap();
    }

    fn raw_settings(&self) -> String {
        let connection = rusqlite::Connection::open(&self.path).unwrap();
        connection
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

fn customized_settings() -> Settings {
    Settings {
        language: "multi".into(),
        endpointing_ms: 1_400,
        capture_frame_ms: 40,
        transport_packet_ms: 200,
        retention_days: 23,
        codex_path: Some(r"C:\tools\custom-codex.exe".into()),
        cloud_consent: true,
        agent_consent: true,
        transcript_appearance: TranscriptAppearance {
            font_family: TranscriptFontFamily::Mono,
            font_size_px: 22,
            line_height_percent: 180,
            padding_vertical_px: 12,
            padding_horizontal_px: 14,
        },
        ..Settings::default()
    }
}

#[test]
fn legacy_and_partial_settings_receive_documented_appearance_defaults() {
    let legacy: Settings = serde_json::from_value(json!({
        "language": "en", "endpointingMs": 500, "retentionDays": 7,
        "codexPath": null, "cloudConsent": false, "agentConsent": false
    }))
    .unwrap();
    assert_eq!(
        legacy.transcript_appearance,
        TranscriptAppearance::default()
    );
    legacy.validate().unwrap();

    let partial: Settings = serde_json::from_value(json!({
        "language": "multi",
        "transcriptAppearance": {"fontFamily": "sans", "fontSizePx": 20}
    }))
    .unwrap();
    assert_eq!(
        partial.transcript_appearance,
        TranscriptAppearance {
            font_family: TranscriptFontFamily::Sans,
            font_size_px: 20,
            ..TranscriptAppearance::default()
        }
    );
    assert_eq!(partial.language, "multi");
    partial.validate().unwrap();
}

#[test]
fn appearance_serialization_has_exact_keys_and_unknown_font_uses_serif() {
    assert_eq!(
        serde_json::to_value(TranscriptAppearance::default()).unwrap(),
        json!({
            "fontFamily": "serif", "fontSizePx": 16, "lineHeightPercent": 152,
            "paddingVerticalPx": 8, "paddingHorizontalPx": 6
        })
    );
    for (identifier, expected) in [
        ("serif", TranscriptFontFamily::Serif),
        ("sans", TranscriptFontFamily::Sans),
        ("mono", TranscriptFontFamily::Mono),
        ("unknown-font", TranscriptFontFamily::Serif),
        ("", TranscriptFontFamily::Serif),
    ] {
        let settings: Settings = serde_json::from_value(json!({
            "transcriptAppearance": {"fontFamily": identifier, "fontSizePx": 24}
        }))
        .unwrap();
        assert_eq!(settings.transcript_appearance.font_family, expected);
        assert_eq!(settings.transcript_appearance.font_size_px, 24);
        settings.validate().unwrap();
    }
}

#[test]
fn typed_appearance_validates_every_bound_without_clamping() {
    let lower = TranscriptAppearance {
        font_size_px: 12,
        line_height_percent: 120,
        padding_vertical_px: 0,
        padding_horizontal_px: 0,
        ..TranscriptAppearance::default()
    };
    let upper = TranscriptAppearance {
        font_size_px: 28,
        line_height_percent: 220,
        padding_vertical_px: 24,
        padding_horizontal_px: 32,
        ..TranscriptAppearance::default()
    };
    lower.validate().unwrap();
    upper.validate().unwrap();
    for invalid in [
        TranscriptAppearance {
            font_size_px: 11,
            ..lower
        },
        TranscriptAppearance {
            font_size_px: 29,
            ..upper
        },
        TranscriptAppearance {
            line_height_percent: 119,
            ..lower
        },
        TranscriptAppearance {
            line_height_percent: 221,
            ..upper
        },
        TranscriptAppearance {
            padding_vertical_px: 25,
            ..upper
        },
        TranscriptAppearance {
            padding_horizontal_px: 33,
            ..upper
        },
        TranscriptAppearance {
            font_size_px: u32::MAX,
            ..upper
        },
        TranscriptAppearance {
            line_height_percent: u32::MAX,
            ..upper
        },
        TranscriptAppearance {
            padding_vertical_px: u32::MAX,
            ..upper
        },
        TranscriptAppearance {
            padding_horizontal_px: u32::MAX,
            ..upper
        },
    ] {
        assert!(invalid.validate().is_err(), "accepted {invalid:?}");
        let settings = Settings {
            transcript_appearance: invalid,
            ..Settings::default()
        };
        assert!(settings.validate().is_err());
    }
}

#[test]
fn legacy_store_load_supplies_defaults_without_rewriting_settings() {
    let fixture = DatabaseFixture::new();
    let mut payload = serde_json::to_value(customized_settings()).unwrap();
    payload
        .as_object_mut()
        .unwrap()
        .remove("transcriptAppearance");
    let raw = serde_json::to_string_pretty(&payload).unwrap();
    fixture.set_raw_settings(&raw);
    let mut expected = customized_settings();
    expected.transcript_appearance = TranscriptAppearance::default();
    for _ in 0..2 {
        let store = Store::open(&fixture.path).unwrap();
        assert_eq!(store.get_settings().unwrap(), expected);
        assert_eq!(fixture.raw_settings(), raw);
    }
}

#[test]
fn partial_store_load_preserves_valid_fields_and_unrelated_preferences() {
    let fixture = DatabaseFixture::new();
    let mut payload = serde_json::to_value(customized_settings()).unwrap();
    payload["transcriptAppearance"] = json!({"fontFamily": "sans", "fontSizePx": 26});
    payload["futureUserPreference"] = json!({"enabled": true});
    let raw = serde_json::to_string_pretty(&payload).unwrap();
    fixture.set_raw_settings(&raw);
    let mut expected = customized_settings();
    expected.transcript_appearance = TranscriptAppearance {
        font_family: TranscriptFontFamily::Sans,
        font_size_px: 26,
        ..TranscriptAppearance::default()
    };
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(store.get_settings().unwrap(), expected);
    assert_eq!(fixture.raw_settings(), raw);
}

#[test]
fn malformed_numeric_appearance_fields_use_only_their_own_defaults() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let base = customized_settings();
    let defaults = serde_json::to_value(TranscriptAppearance::default()).unwrap();
    let invalid_values = [
        Value::Null,
        json!(true),
        json!("18"),
        json!([]),
        json!({}),
        json!(-1),
        json!(18.5),
        json!(18.0),
        json!(u64::MAX),
        json!(1.0e300),
    ];
    for (field, too_small, too_large) in [
        ("fontSizePx", Some(11), 29),
        ("lineHeightPercent", Some(119), 221),
        ("paddingVerticalPx", None, 25),
        ("paddingHorizontalPx", None, 33),
    ] {
        let mut invalids = invalid_values.to_vec();
        invalids.push(json!(too_large));
        if let Some(too_small) = too_small {
            invalids.push(json!(too_small));
        }
        for invalid in invalids {
            let mut payload = serde_json::to_value(&base).unwrap();
            payload["transcriptAppearance"][field] = invalid.clone();
            let raw = serde_json::to_string(&payload).unwrap();
            fixture.set_raw_settings(&raw);
            let actual = store.get_settings().unwrap();
            let mut expected = serde_json::to_value(&base).unwrap();
            expected["transcriptAppearance"][field] = defaults[field].clone();
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                expected,
                "{field}: {invalid}"
            );
            assert_eq!(fixture.raw_settings(), raw);
        }
    }
}

#[test]
fn malformed_appearance_objects_and_fonts_fall_back_without_resetting_consents() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let base = customized_settings();
    for appearance in [
        Value::Null,
        json!("mono"),
        json!(123),
        json!([]),
        json!(false),
    ] {
        let mut payload = serde_json::to_value(&base).unwrap();
        payload["transcriptAppearance"] = appearance;
        let raw = serde_json::to_string(&payload).unwrap();
        fixture.set_raw_settings(&raw);
        let mut expected = base.clone();
        expected.transcript_appearance = TranscriptAppearance::default();
        assert_eq!(store.get_settings().unwrap(), expected);
        assert_eq!(fixture.raw_settings(), raw);
    }
    for font in [
        Value::Null,
        json!(123),
        json!(false),
        json!([]),
        json!({}),
        json!("other"),
    ] {
        let mut payload = serde_json::to_value(&base).unwrap();
        payload["transcriptAppearance"]["fontFamily"] = font;
        let raw = serde_json::to_string(&payload).unwrap();
        fixture.set_raw_settings(&raw);
        let mut expected = base.clone();
        expected.transcript_appearance.font_family = TranscriptFontFamily::Serif;
        assert_eq!(store.get_settings().unwrap(), expected);
        assert_eq!(fixture.raw_settings(), raw);
    }
}

#[test]
fn nondefault_appearance_and_other_preferences_persist_after_reopen() {
    let fixture = DatabaseFixture::new();
    let expected = customized_settings();
    {
        let store = Store::open(&fixture.path).unwrap();
        store.save_settings(&expected).unwrap();
        assert_eq!(store.get_settings().unwrap(), expected);
    }
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(store.get_settings().unwrap(), expected);
    let payload: Value = serde_json::from_str(&fixture.raw_settings()).unwrap();
    assert_eq!(payload["transcriptAppearance"]["fontFamily"], "mono");
    assert_eq!(payload["transcriptAppearance"]["fontSizePx"], 22);
}

#[test]
fn every_rejected_appearance_save_leaves_previous_settings_payload_intact() {
    let fixture = DatabaseFixture::new();
    let expected = customized_settings();
    let store = Store::open(&fixture.path).unwrap();
    store.save_settings(&expected).unwrap();
    let original_raw = fixture.raw_settings();
    for invalid in [
        TranscriptAppearance {
            font_size_px: 11,
            ..expected.transcript_appearance
        },
        TranscriptAppearance {
            font_size_px: 29,
            ..expected.transcript_appearance
        },
        TranscriptAppearance {
            line_height_percent: 119,
            ..expected.transcript_appearance
        },
        TranscriptAppearance {
            line_height_percent: 221,
            ..expected.transcript_appearance
        },
        TranscriptAppearance {
            padding_vertical_px: 25,
            ..expected.transcript_appearance
        },
        TranscriptAppearance {
            padding_horizontal_px: 33,
            ..expected.transcript_appearance
        },
    ] {
        let rejected = Settings {
            transcript_appearance: invalid,
            language: "ru".into(),
            retention_days: 1,
            cloud_consent: false,
            agent_consent: false,
            ..expected.clone()
        };
        assert!(store.save_settings(&rejected).is_err());
        assert_eq!(store.get_settings().unwrap(), expected);
        assert_eq!(fixture.raw_settings(), original_raw);
    }
    drop(store);
    let reopened = Store::open(&fixture.path).unwrap();
    assert_eq!(reopened.get_settings().unwrap(), expected);
}

#[test]
fn store_does_not_normalize_invalid_audio_preferences() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut payload = serde_json::to_value(customized_settings()).unwrap();
    payload["captureFrameMs"] = json!(30);
    payload["transcriptAppearance"] = Value::Null;
    let raw = serde_json::to_string(&payload).unwrap();
    fixture.set_raw_settings(&raw);
    assert!(store.get_settings().is_err());
    assert_eq!(fixture.raw_settings(), raw);
}
