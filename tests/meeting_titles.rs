#![expect(clippy::unwrap_used, reason = "Synthetic fixtures fail immediately")]

use rusqlite::{params, Connection};
use sidecue_core::{
    validate_meeting_title, CoreError, MediaState, MeetingMedia, MeetingSummary,
    MeetingTitleOrigin, MeetingTitleStatus, Settings, SourceType, Store, TranscriptSegment,
    TranscriptState,
};

struct Fixture {
    directory: std::path::PathBuf,
    path: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("sidecue-title-fixture-{}", uuid::Uuid::new_v4()));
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

fn segment(session: &str, id: &str, text: &str, start_ms: u64) -> TranscriptSegment {
    TranscriptSegment {
        id: id.into(),
        session_id: session.into(),
        source_id: "mic:default".into(),
        source_type: SourceType::Microphone,
        start_ms,
        end_ms: Some(start_ms + 1_000),
        text: text.into(),
        original_text: None,
        edited: false,
        state: TranscriptState::Final,
        revision: 1,
        confidence: None,
        language: None,
        stable_prefix: text.into(),
    }
}

fn metadata(store: &Store, session: &str) -> sidecue_core::MeetingTitleMetadata {
    store.get_meeting(session).unwrap().unwrap().title
}

#[test]
fn completed_capture_queues_once_claims_once_and_preserves_chat_settings() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", "Обсудили план релиза", 0))
        .unwrap();
    assert!(store
        .request_meeting_title("session", None, false)
        .unwrap()
        .is_none());
    let finished = store.finish_meeting("session").unwrap();
    assert!(finished.title.ended_at_ms.is_some());
    let job = store
        .request_meeting_title("session", Some("gpt-6.1-sol"), false)
        .unwrap()
        .unwrap();
    assert_eq!(job.context, "Обсудили план релиза");
    assert_eq!(job.expected_title_revision, 0);
    assert_eq!(metadata(&store, "session").revision, 0);
    assert_eq!(
        store.finish_meeting("session").unwrap().title.ended_at_ms,
        finished.title.ended_at_ms
    );
    assert!(store
        .request_meeting_title("session", None, false)
        .unwrap()
        .is_none());
    assert!(store
        .request_meeting_title("session", None, true)
        .unwrap()
        .is_none());
    assert!(store
        .claim_meeting_title("session", &job.request_id)
        .unwrap());
    assert!(!store
        .claim_meeting_title("session", &job.request_id)
        .unwrap());
    assert!(store
        .complete_meeting_title("session", &job.request_id, 5, "Stale")
        .unwrap()
        .is_none());
    let named = store
        .complete_meeting_title("session", &job.request_id, 0, "План релиза")
        .unwrap()
        .unwrap();
    assert_eq!(named.title.origin, MeetingTitleOrigin::Ai);
    assert_eq!(named.title.revision, 1);
    assert_eq!(named.title.text.as_deref(), Some("План релиза"));
    assert!(named.title.request_id.is_none());
    assert!(store
        .complete_meeting_title("session", &job.request_id, 0, "Replay")
        .unwrap()
        .is_none());
    assert!(store
        .request_meeting_title("session", None, false)
        .unwrap()
        .is_none());
    assert_eq!(store.get_settings().unwrap(), Settings::default());
    assert!(store.list_chats().unwrap().is_empty());
}

#[test]
fn manual_rename_wins_over_queued_running_late_failure_and_stale_editor() {
    for running in [false, true] {
        let store = Store::in_memory().unwrap();
        store
            .save_final(&segment("session", "row", "Synthetic plan", 0))
            .unwrap();
        store.finish_meeting("session").unwrap();
        let job = store
            .request_meeting_title("session", None, false)
            .unwrap()
            .unwrap();
        if running {
            assert!(store
                .claim_meeting_title("session", &job.request_id)
                .unwrap());
        }
        let renamed = store.rename_meeting("session", " Мой план ", 0).unwrap();
        assert_eq!(renamed.title.text.as_deref(), Some("Мой план"));
        assert_eq!(renamed.title.origin, MeetingTitleOrigin::Manual);
        assert_eq!(renamed.title.revision, 1);
        assert!(!store
            .is_meeting_title_request_current("session", &job.request_id)
            .unwrap());
        assert!(store
            .complete_meeting_title("session", &job.request_id, 0, "Late AI")
            .unwrap()
            .is_none());
        assert!(store
            .fail_meeting_title("session", &job.request_id, "Late failure")
            .unwrap()
            .is_none());
        assert!(store
            .request_meeting_title("session", None, true)
            .unwrap()
            .is_none());
        assert!(matches!(
            store.rename_meeting("session", "Stale editor", 0),
            Err(CoreError::MeetingTitleRevisionConflict {
                expected: 0,
                current: 1,
                ..
            })
        ));
        assert_eq!(metadata(&store, "session"), renamed.title);
        let next = store
            .rename_meeting("session", "Updated manual", 1)
            .unwrap();
        assert_eq!(next.title.revision, 2);
        assert_eq!(
            store
                .get_segment_evidence("session", "row")
                .unwrap()
                .unwrap()
                .original
                .text,
            "Synthetic plan"
        );
    }
}

#[test]
fn failed_naming_requires_explicit_retry_and_rejects_prior_token() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", "Synthetic plan", 0))
        .unwrap();
    store.finish_meeting("session").unwrap();
    let old = store
        .request_meeting_title("session", Some("model-a"), false)
        .unwrap()
        .unwrap();
    store
        .claim_meeting_title("session", &old.request_id)
        .unwrap();
    let failed = store
        .fail_meeting_title("session", &old.request_id, "Agent unavailable")
        .unwrap()
        .unwrap();
    assert_eq!(failed.title.status, MeetingTitleStatus::Failed);
    assert_eq!(failed.title.revision, 0);
    assert_eq!(failed.title.error.as_deref(), Some("Agent unavailable"));
    assert!(store
        .request_meeting_title("session", None, false)
        .unwrap()
        .is_none());
    let retry = store
        .request_meeting_title("session", Some("model-b"), true)
        .unwrap()
        .unwrap();
    assert_ne!(retry.request_id, old.request_id);
    assert_eq!(retry.model.as_deref(), Some("model-b"));
    assert!(metadata(&store, "session").error.is_none());
    assert!(store
        .complete_meeting_title("session", &old.request_id, 0, "Late")
        .unwrap()
        .is_none());
    assert!(store
        .fail_meeting_title("session", &old.request_id, "Late")
        .unwrap()
        .is_none());
    assert!(store
        .claim_meeting_title("session", &retry.request_id)
        .unwrap());
    assert!(store
        .complete_meeting_title("session", &retry.request_id, 0, "Recovered title")
        .unwrap()
        .is_some());
}

#[test]
fn lifecycle_revision_orders_terminal_failure_and_retry_above_late_queued_ack() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", "Synthetic meeting", 0))
        .unwrap();
    assert_eq!(metadata(&store, "session").state_revision, 0);
    let finished = store.finish_meeting("session").unwrap();
    assert_eq!(finished.title.state_revision, 1);
    assert_eq!(
        store
            .finish_meeting("session")
            .unwrap()
            .title
            .state_revision,
        1
    );
    let first = store
        .request_meeting_title("session", None, false)
        .unwrap()
        .unwrap();
    let queued_ack = metadata(&store, "session");
    assert_eq!(queued_ack.state_revision, 2);
    assert_eq!(queued_ack.revision, 0);
    assert!(store
        .claim_meeting_title("session", &first.request_id)
        .unwrap());
    assert_eq!(metadata(&store, "session").state_revision, 3);
    assert!(!store
        .claim_meeting_title("session", &first.request_id)
        .unwrap());
    assert_eq!(metadata(&store, "session").state_revision, 3);
    let failed = store
        .fail_meeting_title("session", &first.request_id, "Synthetic failure")
        .unwrap()
        .unwrap();
    assert!(failed.title.request_id.is_none());
    assert_eq!(failed.title.revision, queued_ack.revision);
    assert_eq!(failed.title.state_revision, 4);
    assert!(failed.title.state_revision > queued_ack.state_revision);
    let second = store
        .request_meeting_title("session", Some("model-b"), true)
        .unwrap()
        .unwrap();
    assert_ne!(first.request_id, second.request_id);
    let second_queued = metadata(&store, "session");
    assert_eq!(second_queued.state_revision, 5);
    assert_eq!(second_queued.revision, 0);
    assert!(store
        .fail_meeting_title("session", &first.request_id, "Late first failure")
        .unwrap()
        .is_none());
    assert_eq!(metadata(&store, "session"), second_queued);
    assert!(store
        .claim_meeting_title("session", &second.request_id)
        .unwrap());
    assert_eq!(metadata(&store, "session").state_revision, 6);
    let named = store
        .complete_meeting_title("session", &second.request_id, 0, "Synthetic title")
        .unwrap()
        .unwrap();
    assert_eq!(named.title.state_revision, 7);
    assert_eq!(named.title.revision, 1);
    let manual = store.rename_meeting("session", "Manual title", 1).unwrap();
    assert_eq!(manual.title.state_revision, 8);
    assert_eq!(manual.title.revision, 2);
}

#[test]
fn recovery_advances_lifecycle_revision_and_legacy_metadata_defaults_zero() {
    let fixture = Fixture::new();
    let queued_ack;
    {
        let store = Store::open(&fixture.path).unwrap();
        store
            .save_final(&segment("session", "row", "Synthetic meeting", 0))
            .unwrap();
        store.finish_meeting("session").unwrap();
        store
            .request_meeting_title("session", None, false)
            .unwrap()
            .unwrap();
        queued_ack = metadata(&store, "session");
    }
    {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(metadata(&catalog, "session"), queued_ack);
    }
    {
        let store = Store::open(&fixture.path).unwrap();
        let interrupted = metadata(&store, "session");
        assert_eq!(interrupted.status, MeetingTitleStatus::Interrupted);
        assert!(interrupted.request_id.is_none());
        assert_eq!(interrupted.revision, queued_ack.revision);
        assert_eq!(interrupted.state_revision, queued_ack.state_revision + 1);
    }
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(
        metadata(&store, "session").state_revision,
        queued_ack.state_revision + 1
    );
    let legacy: sidecue_core::MeetingTitleMetadata =
        serde_json::from_value(serde_json::json!({"revision":5,"status":"failed"})).unwrap();
    assert_eq!(legacy.state_revision, 0);
    let serialized = serde_json::to_value(metadata(&store, "session")).unwrap();
    assert!(serialized.get("stateRevision").is_some());
    assert!(serialized.get("state_revision").is_none());
}

#[test]
fn no_mass_requests_catalog_does_not_recover_and_startup_interrupts_without_resend() {
    let fixture = Fixture::new();
    let old_job;
    {
        let store = Store::open(&fixture.path).unwrap();
        for (session, id) in [
            ("old", "old-row"),
            ("queued", "queued-row"),
            ("running", "running-row"),
        ] {
            store
                .save_final(&segment(session, id, "Synthetic meeting", 0))
                .unwrap();
        }
        assert!(store
            .request_meeting_title("old", None, false)
            .unwrap()
            .is_none());
        for session in ["queued", "running"] {
            store.finish_meeting(session).unwrap();
        }
        store
            .request_meeting_title("queued", None, false)
            .unwrap()
            .unwrap();
        old_job = store
            .request_meeting_title("running", None, false)
            .unwrap()
            .unwrap();
        store
            .claim_meeting_title("running", &old_job.request_id)
            .unwrap();
    }
    {
        let catalog = Store::open_catalog(&fixture.path).unwrap();
        assert_eq!(
            metadata(&catalog, "queued").status,
            MeetingTitleStatus::Queued
        );
        assert_eq!(
            metadata(&catalog, "running").status,
            MeetingTitleStatus::Running
        );
    }
    {
        let store = Store::open(&fixture.path).unwrap();
        assert_eq!(metadata(&store, "old").status, MeetingTitleStatus::Idle);
        assert!(metadata(&store, "old").ended_at_ms.is_none());
        for session in ["queued", "running"] {
            assert_eq!(
                metadata(&store, session).status,
                MeetingTitleStatus::Interrupted
            );
            assert!(metadata(&store, session).request_id.is_none());
            assert!(store
                .request_meeting_title(session, None, false)
                .unwrap()
                .is_none());
        }
        assert!(store
            .complete_meeting_title("running", &old_job.request_id, 0, "Late after restart")
            .unwrap()
            .is_none());
        assert!(store
            .request_meeting_title("old", None, true)
            .unwrap()
            .is_some());
    }
    let connection = fixture.connection();
    assert_eq!(
        connection
            .query_row::<usize, _, _>(
                "SELECT COUNT(*) FROM meeting_titles WHERE job IS NOT NULL",
                [],
                |row| row.get(0)
            )
            .unwrap(),
        1
    );
}

#[test]
fn context_samples_start_middle_end_current_text_in_chronological_utf8_budget() {
    let store = Store::in_memory().unwrap();
    let rows: Vec<_> = (0..200)
        .map(|index| {
            segment(
                "session",
                &format!("row-{index}"),
                &format!("MARKER-{index:03} {}", "я".repeat(1_000)),
                index * 1_000,
            )
        })
        .collect();
    store.save_finals(&rows).unwrap();
    store
        .edit_final_segment(
            "session",
            "row-100",
            1,
            &format!("CURRENT-MIDDLE {}", "я".repeat(1_000)),
        )
        .unwrap();
    store.finish_meeting("session").unwrap();
    let job = store
        .request_meeting_title("session", None, false)
        .unwrap()
        .unwrap();
    assert!(job.context.len() <= 16 * 1024);
    assert_eq!(job.segment_count, 200);
    assert_eq!(job.included_segment_count, 96);
    assert!(job.truncated);
    let start = job.context.find("MARKER-000").unwrap();
    let middle = job.context.find("CURRENT-MIDDLE").unwrap();
    let end = job.context.find("MARKER-199").unwrap();
    assert!(start < middle && middle < end);
    assert!(!job.context.contains("MARKER-100"));
    assert!(!serde_json::to_string(&job).unwrap().contains("audio"));
    assert_eq!(
        store
            .get_segment_evidence("session", "row-100")
            .unwrap()
            .unwrap()
            .original
            .text,
        rows[100].text
    );
}

#[test]
fn empty_unicode_meeting_skips_without_job_or_retry_loop() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", "\u{2003}\u{3000}\n ", 0))
        .unwrap();
    store.finish_meeting("session").unwrap();
    assert!(store
        .request_meeting_title("session", None, false)
        .unwrap()
        .is_none());
    assert_eq!(
        metadata(&store, "session").status,
        MeetingTitleStatus::Skipped
    );
    assert!(metadata(&store, "session").request_id.is_none());
    assert!(store
        .request_meeting_title("session", None, false)
        .unwrap()
        .is_none());
}

#[test]
fn concurrent_catalog_requests_have_exactly_one_durable_job_and_claim() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    store
        .save_final(&segment("session", "row", "Synthetic meeting", 0))
        .unwrap();
    store.finish_meeting("session").unwrap();
    let first = Store::open_catalog(&fixture.path).unwrap();
    let second = Store::open_catalog(&fixture.path).unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let first_barrier = std::sync::Arc::clone(&barrier);
    let first_thread = std::thread::spawn(move || {
        first_barrier.wait();
        first
            .request_meeting_title("session", Some("model-a"), false)
            .unwrap()
    });
    let second_thread = std::thread::spawn(move || {
        barrier.wait();
        second
            .request_meeting_title("session", Some("model-b"), false)
            .unwrap()
    });
    let jobs = [first_thread.join().unwrap(), second_thread.join().unwrap()];
    assert_eq!(jobs.iter().filter(|job| job.is_some()).count(), 1);
    let job = jobs.into_iter().flatten().next().unwrap();
    assert_eq!(
        metadata(&store, "session").request_id.as_deref(),
        Some(job.request_id.as_str())
    );
    assert!(store
        .claim_meeting_title("session", &job.request_id)
        .unwrap());
    assert!(!Store::open_catalog(&fixture.path)
        .unwrap()
        .claim_meeting_title("session", &job.request_id)
        .unwrap());
    assert_eq!(
        fixture
            .connection()
            .query_row::<usize, _, _>(
                "SELECT COUNT(*) FROM meeting_titles WHERE job IS NOT NULL",
                [],
                |row| row.get(0)
            )
            .unwrap(),
        1
    );
}

#[test]
fn recording_audio_blocks_finish_and_naming_until_finalized() {
    let store = Store::in_memory().unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let mut media = MeetingMedia {
        session_id: session.clone(),
        source_id: "mic:default".into(),
        source_type: SourceType::Microphone,
        relative_path: format!("{session}/{}.wav", uuid::Uuid::new_v4()),
        start_ms: 0,
        sample_rate: 16_000,
        channels: 1,
        bits_per_sample: 16,
        sample_count: 16_000,
        duration_ms: 1_000,
        gaps: Vec::new(),
        state: MediaState::Recording,
        error: None,
    };
    store.set_meeting_media(&media).unwrap();
    store
        .save_final(&segment(&session, "row", "Synthetic meeting", 0))
        .unwrap();
    assert!(store.finish_meeting(&session).is_err());
    assert!(metadata(&store, &session).ended_at_ms.is_none());
    assert!(store.request_meeting_title(&session, None, true).is_err());
    media.state = MediaState::Finalized;
    store.set_meeting_media(&media).unwrap();
    store.finish_meeting(&session).unwrap();
    assert!(store
        .request_meeting_title(&session, None, false)
        .unwrap()
        .is_some());
}

#[test]
fn unicode_blank_rows_do_not_hide_only_nonempty_evidence_from_sampling() {
    let store = Store::in_memory().unwrap();
    let rows: Vec<_> = (0..200)
        .map(|index| {
            segment(
                "session",
                &format!("row-{index}"),
                if index == 101 {
                    "Only real statement"
                } else {
                    "\u{2003}\u{3000}\n"
                },
                index * 1_000,
            )
        })
        .collect();
    store.save_finals(&rows).unwrap();
    store.finish_meeting("session").unwrap();
    let job = store
        .request_meeting_title("session", None, false)
        .unwrap()
        .unwrap();
    assert_eq!(job.context, "Only real statement");
    assert_eq!(job.segment_count, 1);
    assert_eq!(job.included_segment_count, 1);
    assert!(!job.truncated);
}

#[test]
fn meeting_model_setting_and_manual_title_survive_reopen_without_chat_model_changes() {
    let fixture = Fixture::new();
    let settings = Settings {
        meeting_title_model: Some("gpt-6.1-sol".into()),
        agent_consent: true,
        ..Settings::default()
    };
    {
        let store = Store::open(&fixture.path).unwrap();
        store.save_settings(&settings).unwrap();
        store
            .save_final(&segment("session", "row", "Synthetic meeting", 0))
            .unwrap();
        store.rename_meeting("session", "User title", 0).unwrap();
    }
    let store = Store::open(&fixture.path).unwrap();
    assert_eq!(store.get_settings().unwrap(), settings);
    assert_eq!(
        metadata(&store, "session").text.as_deref(),
        Some("User title")
    );
    assert_eq!(
        metadata(&store, "session").origin,
        MeetingTitleOrigin::Manual
    );
    assert!(store.list_chats().unwrap().is_empty());
    assert!(store
        .request_meeting_title("session", None, true)
        .unwrap()
        .is_none());
}

#[test]
fn title_and_model_validation_rejects_controls_lengths_and_preserves_state() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", "Synthetic meeting", 0))
        .unwrap();
    let before = metadata(&store, "session");
    for invalid in [
        "".to_owned(),
        "  ".into(),
        "name\nnext".into(),
        "name\rnext".into(),
        "name\t".into(),
        "name\u{2028}next".into(),
        "я".repeat(121),
        "🙂".repeat(121),
    ] {
        assert!(validate_meeting_title(&invalid).is_err());
        assert!(store.rename_meeting("session", &invalid, 0).is_err());
        assert_eq!(metadata(&store, "session"), before);
    }
    assert!(validate_meeting_title(&"🙂".repeat(120)).is_ok());
    assert!(store
        .request_meeting_title("session", Some("--unsafe"), true)
        .is_err());
    let invalid = Settings {
        meeting_title_model: Some("bad\nmodel".into()),
        ..Settings::default()
    };
    assert!(store.save_settings(&invalid).is_err());
    let valid = Settings {
        meeting_title_model: Some("gpt-6.1-sol".into()),
        ..Settings::default()
    };
    store.save_settings(&valid).unwrap();
    assert_eq!(store.get_settings().unwrap(), valid);
    assert!(store.list_chats().unwrap().is_empty());
}

#[test]
fn deletion_cascades_job_and_late_completion_does_not_resurrect_archive() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    store
        .save_final(&segment("session", "row", "Synthetic meeting", 0))
        .unwrap();
    store.finish_meeting("session").unwrap();
    let job = store
        .request_meeting_title("session", None, false)
        .unwrap()
        .unwrap();
    store
        .claim_meeting_title("session", &job.request_id)
        .unwrap();
    store.delete_meeting("session").unwrap();
    assert!(!store
        .is_meeting_title_request_current("session", &job.request_id)
        .unwrap());
    assert!(store
        .complete_meeting_title("session", &job.request_id, 0, "Late title")
        .unwrap()
        .is_none());
    assert!(store
        .fail_meeting_title("session", &job.request_id, "Late error")
        .unwrap()
        .is_none());
    assert!(store.rename_meeting("session", "Deleted", 0).is_err());
    assert!(store.request_meeting_title("session", None, true).is_err());
    assert!(store.get_meeting("session").unwrap().is_none());
    assert_eq!(
        fixture
            .connection()
            .query_row::<usize, _, _>("SELECT COUNT(*) FROM meeting_titles", [], |row| row.get(0))
            .unwrap(),
        0
    );
}

#[test]
fn failed_sql_rename_and_completion_roll_back_name_token_and_revision_together() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    store
        .save_final(&segment("session", "row", "Synthetic meeting", 0))
        .unwrap();
    store.finish_meeting("session").unwrap();
    let job = store
        .request_meeting_title("session", None, false)
        .unwrap()
        .unwrap();
    store
        .claim_meeting_title("session", &job.request_id)
        .unwrap();
    let before = metadata(&store, "session");
    let connection = fixture.connection();
    connection.execute_batch("CREATE TRIGGER reject_title BEFORE UPDATE ON meeting_titles BEGIN SELECT RAISE(ABORT,'synthetic title refusal'); END;").unwrap();
    assert!(store.rename_meeting("session", "Manual", 0).is_err());
    assert!(store
        .complete_meeting_title("session", &job.request_id, 0, "AI title")
        .is_err());
    assert_eq!(metadata(&store, "session"), before);
    assert!(store
        .is_meeting_title_request_current("session", &job.request_id)
        .unwrap());
    connection
        .execute_batch("DROP TRIGGER reject_title")
        .unwrap();
    assert!(store
        .complete_meeting_title("session", &job.request_id, 0, "AI title")
        .unwrap()
        .is_some());
}

#[test]
fn schema_eight_backup_preserves_all_existing_evidence_settings_and_chat_payloads() {
    let fixture = Fixture::new();
    let session = uuid::Uuid::new_v4().to_string();
    {
        let store = Store::open(&fixture.path).unwrap();
        store
            .save_final(&segment(&session, "row", "Original ASR", 0))
            .unwrap();
        store
            .edit_final_segment(&session, "row", 1, "Current corrected text")
            .unwrap();
        store
            .set_meeting_media(&MeetingMedia {
                session_id: session.clone(),
                source_id: "mic:default".into(),
                source_type: SourceType::Microphone,
                relative_path: format!("{session}/{}.wav", uuid::Uuid::new_v4()),
                start_ms: 0,
                sample_rate: 16_000,
                channels: 1,
                bits_per_sample: 16,
                sample_count: 16_000,
                duration_ms: 1_000,
                gaps: Vec::new(),
                state: MediaState::Finalized,
                error: None,
            })
            .unwrap();
    }
    let connection = fixture.connection();
    let settings = "{ \"language\":\"ru\",\"retentionDays\":365,\"agentConsent\":false,\"customUserField\":\"exact\" }";
    connection
        .execute("UPDATE settings SET payload=?1 WHERE id=1", [settings])
        .unwrap();
    connection
        .execute(
            "INSERT INTO snapshots(id,session_id,created_ms,payload) VALUES('snapshot',?1,1,?2)",
            params![session, "{ \"original\": \"snapshot\" }"],
        )
        .unwrap();
    connection.execute("INSERT INTO chats(id,title,created_at,updated_at,updated_ms,snapshot_json,action_json) VALUES('chat','Synthetic','now','now',1,?1,?2)", params!["{ \"immutable\": \"selection\" }", "{ \"immutable\": \"action\" }"]).unwrap();
    connection.execute("INSERT INTO chat_messages(id,chat_id,role,text,status,request_id,created_at,updated_at) VALUES('message','chat','assistant',?1,'completed','request','now','now')", ["# Raw Markdown\n\n**Keep** exactly"]).unwrap();
    connection
        .execute_batch("DROP TABLE meeting_titles; PRAGMA user_version=7;")
        .unwrap();
    let queries = [
        "SELECT payload FROM settings",
        "SELECT payload FROM segments",
        "SELECT payload FROM snapshots",
        "SELECT payload FROM transcript_versions ORDER BY revision",
        "SELECT original || current FROM meeting_segments",
        "SELECT payload FROM meeting_media",
        "SELECT snapshot_json || action_json FROM chats",
        "SELECT text FROM chat_messages",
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
    let backup_path = catalog.migration_backup_path().unwrap();
    assert!(backup_path.to_string_lossy().contains("pre-training-v9"));
    let backup = Connection::open(backup_path).unwrap();
    assert_eq!(
        backup
            .pragma_query_value::<u32, _>(None, "user_version", |row| row.get(0))
            .unwrap(),
        7
    );
    assert_eq!(snapshot(&backup), before);
    assert_eq!(
        metadata(&catalog, &session).status,
        MeetingTitleStatus::Idle
    );
    assert!(metadata(&catalog, &session).ended_at_ms.is_none());
    assert!(catalog
        .get_settings()
        .unwrap()
        .meeting_title_model
        .is_none());
    let old_json = serde_json::json!({"sessionId":session,"createdAt":"now","createdAtMs":0,"segmentCount":1,"media":[]});
    let legacy: MeetingSummary = serde_json::from_value(old_json).unwrap();
    assert_eq!(legacy.title.status, MeetingTitleStatus::Idle);
    drop(catalog);
    let reopened = Store::open_catalog(&fixture.path).unwrap();
    assert!(reopened.migration_backup_path().is_none());
    assert_eq!(snapshot(&connection), before);
}
