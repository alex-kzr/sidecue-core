#![expect(
    clippy::unwrap_used,
    reason = "Synthetic fixture failures should fail immediately"
)]

use rusqlite::{params, Connection};
use sidecue_core::{
    CoreError, MediaGap, MediaState, MeetingMedia, SourceType, Store, TranscriptSegment,
    TranscriptState, TranscriptVersionKind,
};

fn segment(session: &str, id: &str, revision: u64, text: &str) -> TranscriptSegment {
    TranscriptSegment {
        id: id.into(),
        session_id: session.into(),
        source_id: "mic:default".into(),
        source_type: SourceType::Microphone,
        start_ms: 1000,
        end_ms: Some(2000),
        text: text.into(),
        original_text: None,
        edited: false,
        state: TranscriptState::Final,
        revision,
        confidence: None,
        language: Some("ru".into()),
        stable_prefix: text.into(),
    }
}

struct Fixture {
    directory: std::path::PathBuf,
    path: std::path::PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("sidecue-meeting-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("fixture.sqlite");
        Self { directory, path }
    }
    fn connection(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }
    fn make_legacy(&self) {
        self.connection().execute_batch("PRAGMA foreign_keys=OFF; DROP TABLE transcript_versions; DROP TABLE meeting_segments; DROP TABLE meeting_media; DROP TABLE meetings; PRAGMA user_version=6;").unwrap();
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn media(session: &str) -> MeetingMedia {
    MeetingMedia {
        session_id: session.into(),
        source_id: "mic:default".into(),
        source_type: SourceType::Microphone,
        relative_path: format!("{session}/{}.wav", uuid::Uuid::new_v4()),
        start_ms: 0,
        sample_rate: 16000,
        channels: 1,
        bits_per_sample: 16,
        sample_count: 16000,
        duration_ms: 1000,
        gaps: Vec::new(),
        state: MediaState::Recording,
        error: None,
    }
}

#[test]
fn provider_manual_restore_versions_preserve_first_asr_and_pre_edit_original() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", 1, "first ASR"))
        .unwrap();
    store
        .save_final(&segment("session", "row", 2, "second ASR"))
        .unwrap();
    let edited = store
        .edit_final_segment("session", "row", 2, " manual correction ")
        .unwrap();
    assert_eq!(edited.original_text.as_deref(), Some("second ASR"));
    let first_pair = store
        .get_segment_evidence("session", "row")
        .unwrap()
        .unwrap();
    assert_eq!(first_pair.original.text, "first ASR");
    assert_eq!(first_pair.current.text, " manual correction ");
    store
        .save_final(&segment("session", "row", 50, "late ASR"))
        .unwrap();
    assert_eq!(
        store
            .get_segment_evidence("session", "row")
            .unwrap()
            .unwrap(),
        first_pair
    );
    let restored = store
        .restore_final_segment("session", "row", edited.revision)
        .unwrap();
    assert_eq!(restored.text, "second ASR");
    store
        .save_final(&segment(
            "session",
            "row",
            restored.revision + 1,
            "third ASR",
        ))
        .unwrap();
    let versions = store
        .list_transcript_versions("session", "row", 0, 64)
        .unwrap();
    assert_eq!(
        versions.iter().map(|v| v.kind).collect::<Vec<_>>(),
        vec![
            TranscriptVersionKind::ProviderFinal,
            TranscriptVersionKind::ProviderFinal,
            TranscriptVersionKind::ManualEdit,
            TranscriptVersionKind::Restore,
            TranscriptVersionKind::ProviderFinal
        ]
    );
    assert!(versions.iter().all(|v| v.recorded_at_ms.is_some()
        && v.source_id == "mic:default"
        && v.start_ms == 1000
        && v.end_ms == Some(2000)));
    assert_eq!(
        store
            .get_segment_evidence("session", "row")
            .unwrap()
            .unwrap()
            .original,
        versions[0]
    );
}

#[test]
fn stale_cross_session_and_empty_edits_leave_ledger_unchanged() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", 1, "ASR"))
        .unwrap();
    let current = store
        .edit_final_segment("session", "row", 1, "corrected")
        .unwrap();
    let before = store.get_segment_evidence("session", "row").unwrap();
    assert!(matches!(
        store.edit_final_segment("session", "row", 1, "stale"),
        Err(CoreError::RevisionConflict { .. })
    ));
    assert!(store
        .edit_final_segment("other", "row", current.revision, "cross session")
        .is_err());
    assert!(store
        .edit_final_segment("session", "row", current.revision, "  ")
        .is_err());
    store
        .edit_final_segment("session", "row", current.revision, "corrected")
        .unwrap();
    assert_eq!(
        store.get_segment_evidence("session", "row").unwrap(),
        before
    );
}

#[test]
fn final_batch_failure_rolls_back_both_rows_and_evidence() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "existing", 1, "ASR"))
        .unwrap();
    store
        .edit_final_segment("session", "existing", 1, "manual")
        .unwrap();
    assert!(store
        .save_finals(&[
            segment("session", "new", 1, "new"),
            segment("session", "existing", 3, "late")
        ])
        .is_err());
    assert!(store.get_final_segment("session", "new").unwrap().is_none());
    assert!(store
        .get_segment_evidence("session", "new")
        .unwrap()
        .is_none());
}

#[test]
fn sqlite_ledger_failure_rolls_back_manual_payload_and_revision() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let original = segment("session", "row", 1, "ASR");
    store.save_final(&original).unwrap();
    fixture.connection().execute_batch("CREATE TRIGGER reject_version BEFORE INSERT ON transcript_versions BEGIN SELECT RAISE(ABORT,'synthetic ledger failure'); END;").unwrap();
    assert!(store
        .edit_final_segment("session", "row", 1, "manual")
        .is_err());
    assert_eq!(
        store.get_final_segment("session", "row").unwrap(),
        Some(original)
    );
    assert_eq!(
        store
            .get_segment_evidence("session", "row")
            .unwrap()
            .unwrap()
            .version_count,
        1
    );
}

#[test]
fn schema_eight_backup_and_legacy_bootstrap_preserve_existing_payload_bytes() {
    let fixture = Fixture::new();
    {
        let store = Store::open(&fixture.path).unwrap();
        store
            .save_final(&segment("session", "row", 1, "legacy ASR"))
            .unwrap();
        store
            .edit_final_segment("session", "row", 1, "legacy manual")
            .unwrap();
    }
    let connection = fixture.connection();
    connection.execute("INSERT INTO snapshots(id,session_id,created_ms,payload) VALUES('snapshot','session',1,?1)",["{\"immutable\": \"legacy snapshot payload\"}"]).unwrap();
    let settings = "{\"language\":\"ru\",\"endpointingMs\":500,\"retentionDays\":7,\"codexPath\":null,\"cloudConsent\":false,\"agentConsent\":false,\"userField\":\"keep exactly\"}";
    connection
        .execute("UPDATE settings SET payload=?1 WHERE id=1", [settings])
        .unwrap();
    let row_before: String = connection
        .query_row("SELECT payload FROM segments WHERE id='row'", [], |r| {
            r.get(0)
        })
        .unwrap();
    drop(connection);
    fixture.make_legacy();
    let store = Store::open_catalog(&fixture.path).unwrap();
    let backup = store.migration_backup_path().unwrap();
    assert!(backup
        .file_name()
        .unwrap()
        .to_string_lossy()
        .contains("pre-training-v9"));
    let backup = Connection::open(backup).unwrap();
    assert_eq!(
        backup
            .pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
            .unwrap(),
        6
    );
    assert_eq!(
        backup
            .query_row::<String, _, _>("SELECT payload FROM segments WHERE id='row'", [], |r| r
                .get(0))
            .unwrap(),
        row_before
    );
    let connection = fixture.connection();
    assert_eq!(
        connection
            .pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
            .unwrap(),
        9
    );
    assert_eq!(
        connection
            .query_row::<String, _, _>("SELECT payload FROM segments WHERE id='row'", [], |r| r
                .get(0))
            .unwrap(),
        row_before
    );
    assert_eq!(
        connection
            .query_row::<String, _, _>("SELECT payload FROM settings WHERE id=1", [], |r| r.get(0))
            .unwrap(),
        settings
    );
    assert_eq!(
        connection
            .query_row::<String, _, _>(
                "SELECT payload FROM snapshots WHERE id='snapshot'",
                [],
                |r| r.get(0)
            )
            .unwrap(),
        "{\"immutable\": \"legacy snapshot payload\"}"
    );
    let evidence = store
        .get_segment_evidence("session", "row")
        .unwrap()
        .unwrap();
    assert_eq!(
        evidence.original.kind,
        TranscriptVersionKind::LegacyOriginal
    );
    assert_eq!(evidence.original.text, "legacy ASR");
    assert_eq!(evidence.original.recorded_at_ms, None);
    assert_eq!(evidence.current.kind, TranscriptVersionKind::LegacyCurrent);
    assert_eq!(evidence.current.text, "legacy manual");
    assert_eq!(evidence.current.recorded_at_ms, None);
    assert_eq!(
        store
            .list_transcript_versions("session", "row", 0, 64)
            .unwrap()
            .len(),
        2
    );
    assert!(store
        .list_transcript_versions("session", "row", 0, 1)
        .is_err());
    assert_eq!(
        store
            .list_transcript_versions("session", "row", 0, 2)
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn failed_legacy_migration_preserves_schema_and_original_database() {
    let fixture = Fixture::new();
    {
        let store = Store::open(&fixture.path).unwrap();
        store
            .save_final(&segment("session", "row", 1, "ASR"))
            .unwrap();
    }
    fixture.make_legacy();
    fixture
        .connection()
        .execute(
            "UPDATE segments SET payload=?1 WHERE id='row'",
            ["not JSON"],
        )
        .unwrap();
    assert!(Store::open_catalog(&fixture.path).is_err());
    let connection = fixture.connection();
    assert_eq!(
        connection
            .pragma_query_value::<u32, _>(None, "user_version", |r| r.get(0))
            .unwrap(),
        6
    );
    assert_eq!(
        connection
            .query_row::<String, _, _>("SELECT payload FROM segments WHERE id='row'", [], |r| r
                .get(0))
            .unwrap(),
        "not JSON"
    );
    assert!(!connection
        .query_row::<bool, _, _>(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='meeting_segments')",
            [],
            |r| r.get(0)
        )
        .unwrap());
}

#[test]
fn archive_survives_ordinary_history_purge_and_explicit_delete_returns_audio() {
    let fixture = Fixture::new();
    let session = uuid::Uuid::new_v4().to_string();
    {
        let store = Store::open(&fixture.path).unwrap();
        store
            .save_final(&segment(&session, "row", 1, "ASR"))
            .unwrap();
        let mut audio = media(&session);
        audio.state = MediaState::Finalized;
        store.set_meeting_media(&audio).unwrap();
        store
            .purge_expired_at(1, chrono::Utc::now().timestamp_millis() + 2 * 86_400_000)
            .unwrap();
        assert!(store.get_final_segment(&session, "row").unwrap().is_none());
        assert!(store
            .get_segment_evidence(&session, "row")
            .unwrap()
            .is_some());
        assert_eq!(store.delete_meeting(&session).unwrap(), vec![audio]);
        assert!(store
            .get_segment_evidence(&session, "row")
            .unwrap()
            .is_none());
    }
    let store = Store::open(&fixture.path).unwrap();
    assert!(store.get_meeting(&session).unwrap().is_none());
}

#[test]
fn media_manifest_validates_paths_channels_progress_and_recovery() {
    let store = Store::in_memory().unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let mut audio = media(&session);
    for path in [
        "../escape.wav".to_owned(),
        format!("{session}/../../escape.wav"),
        format!("{}/{}.wav", uuid::Uuid::new_v4(), uuid::Uuid::new_v4()),
    ] {
        let mut invalid = audio.clone();
        invalid.relative_path = path;
        assert!(store.set_meeting_media(&invalid).is_err());
    }
    store.set_meeting_media(&audio).unwrap();
    audio.sample_count = 32000;
    audio.duration_ms = 2000;
    audio.gaps = vec![MediaGap {
        start_ms: 500,
        end_ms: 600,
    }];
    store.set_meeting_media(&audio).unwrap();
    let mut backwards = audio.clone();
    backwards.sample_count = 16000;
    backwards.duration_ms = 1000;
    assert!(store.set_meeting_media(&backwards).is_err());
    let mut duplicate = audio.clone();
    duplicate.source_id = "another mic".into();
    assert!(store.set_meeting_media(&duplicate).is_err());
    assert_eq!(store.recover_interrupted_meetings().unwrap(), 1);
    assert_eq!(store.recover_interrupted_meetings().unwrap(), 0);
    let recovered = store
        .get_meeting(&session)
        .unwrap()
        .unwrap()
        .media
        .remove(0);
    assert_eq!(recovered.state, MediaState::Interrupted);
    assert_eq!(recovered.sample_count, 32000);
    assert_eq!(recovered.relative_path, audio.relative_path);
    let mut recovered_again = recovered.clone();
    recovered_again.sample_count += 16000;
    recovered_again.duration_ms += 1000;
    recovered_again.error = Some("Recovered actual WAV samples".into());
    store.set_meeting_media(&recovered_again).unwrap();
    assert!(store.set_meeting_media(&audio).is_err());
}

#[test]
fn six_hour_source_duration_accepts_nonzero_offset_and_recovers_terminal_gap() {
    let store = Store::in_memory().unwrap();
    let session = uuid::Uuid::new_v4().to_string();
    let mut audio = media(&session);
    audio.start_ms = 250;
    audio.sample_count = 345_600_000;
    audio.duration_ms = 21_600_000;
    audio.state = MediaState::Finalized;
    store.set_meeting_media(&audio).unwrap();
    assert_eq!(
        store.get_meeting(&session).unwrap().unwrap().media,
        vec![audio.clone()]
    );
    let mut invalid = audio;
    invalid.sample_count += 16;
    invalid.duration_ms += 1;
    assert!(invalid.validate().is_err());
    invalid.start_ms = u64::MAX;
    assert!(invalid.validate().is_err());
    let other_session = uuid::Uuid::new_v4().to_string();
    let mut recovering = media(&other_session);
    recovering.start_ms = 250;
    recovering.gaps = vec![MediaGap {
        start_ms: 21_600_249,
        end_ms: 21_600_250,
    }];
    store.set_meeting_media(&recovering).unwrap();
    store.recover_interrupted_meetings().unwrap();
    recovering.state = MediaState::Interrupted;
    recovering.error = Some("Recovered channel at the timeline boundary".into());
    store.set_meeting_media(&recovering).unwrap();
    assert_eq!(
        store.get_meeting(&other_session).unwrap().unwrap().media[0],
        recovering
    );
}

#[test]
fn evidence_pages_bound_window_rows_bytes_and_version_cursor() {
    let store = Store::in_memory().unwrap();
    for index in 0..5 {
        let mut row = segment("session", &format!("row-{index}"), 1, &"x".repeat(65536));
        row.start_ms = 1000 + index * 1000;
        row.end_ms = Some(row.start_ms + 500);
        store.save_final(&row).unwrap();
    }
    let page = store
        .list_meeting_fragments("session", 0, 10000, 0, 128)
        .unwrap();
    assert!(!page.is_empty());
    assert!(serde_json::to_vec(&page).unwrap().len() <= 262144);
    assert!(page.len() < 5);
    let exported = store.export_meeting_evidence("session", 0, 128).unwrap();
    assert_eq!(exported.next_offset, Some(exported.segments.len()));
    assert!(store
        .list_meeting_fragments("session", 0, 120001, 0, 128)
        .is_err());
    assert!(store
        .list_meeting_fragments("session", 0, 10000, 0, 129)
        .is_err());
    assert!(store
        .list_transcript_versions("session", "row-0", 0, 65)
        .is_err());
    store
        .edit_final_segment("session", "row-0", 1, "manual")
        .unwrap();
    let versions = store
        .list_transcript_versions("session", "row-0", 1, 1)
        .unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].revision, 2);
    assert!(store
        .get_segment_evidence("other", "row-0")
        .unwrap()
        .is_none());
}

#[test]
fn version_and_text_limits_reject_atomically_without_evicting_original() {
    let store = Store::in_memory().unwrap();
    store
        .save_final(&segment("session", "row", 1, "ASR"))
        .unwrap();
    for revision in 2..=256 {
        store
            .edit_final_segment(
                "session",
                "row",
                revision - 1,
                &format!("manual {revision}"),
            )
            .unwrap();
    }
    let before = store.get_segment_evidence("session", "row").unwrap();
    assert!(store
        .edit_final_segment("session", "row", 256, "overflow")
        .is_err());
    assert_eq!(
        store.get_segment_evidence("session", "row").unwrap(),
        before
    );
    let large = "x".repeat(65536);
    store
        .save_final(&segment("session", "large", 1, &large))
        .unwrap();
    for revision in 2..=4 {
        store
            .edit_final_segment(
                "session",
                "large",
                revision - 1,
                &format!("{}{revision}", &large[..65535]),
            )
            .unwrap();
    }
    assert!(store
        .edit_final_segment("session", "large", 4, &"z".repeat(65536))
        .is_err());
    assert_eq!(
        store
            .get_segment_evidence("session", "large")
            .unwrap()
            .unwrap()
            .version_count,
        4
    );
}

#[test]
fn explicit_archive_limit_reports_capacity_without_silent_media_deletion() {
    let store = Store::in_memory().unwrap();
    for index in 0..100 {
        store.begin_meeting(&format!("meeting-{index}")).unwrap();
        store
            .pin_meeting_evidence(&format!("meeting-{index}"))
            .unwrap();
    }
    assert!(store.begin_meeting("one-too-many").is_err());
    assert_eq!(store.list_meetings(100, 0).unwrap().len(), 100);
    store.delete_meeting("meeting-0").unwrap();
    store.begin_meeting("one-too-many").unwrap();
}

#[test]
fn capacity_prunes_only_plain_archives_preserving_audio_manual_restore_and_pins() {
    let store = Store::in_memory().unwrap();
    let audio_session = uuid::Uuid::new_v4().to_string();
    store.set_meeting_media(&media(&audio_session)).unwrap();
    store
        .save_final(&segment("manual", "manual-row", 1, "ASR"))
        .unwrap();
    store
        .edit_final_segment("manual", "manual-row", 1, "manual text")
        .unwrap();
    store
        .save_final(&segment("restore", "restored-row", 1, "ASR"))
        .unwrap();
    store
        .edit_final_segment("restore", "restored-row", 1, "manual text")
        .unwrap();
    store
        .restore_final_segment("restore", "restored-row", 2)
        .unwrap();
    store
        .save_final(&segment("pinned", "pinned-row", 1, "ASR"))
        .unwrap();
    store.pin_meeting_evidence("pinned").unwrap();
    for index in 0..97 {
        let session = format!("plain-{index}");
        store
            .save_final(&segment(&session, &format!("row-{index}"), 1, "ASR"))
            .unwrap();
    }
    assert_eq!(store.list_meetings(100, 0).unwrap().len(), 100);
    assert!(store.get_meeting("plain-0").unwrap().is_none());
    assert!(store.get_meeting(&audio_session).unwrap().is_some());
    assert!(store.get_meeting("manual").unwrap().is_some());
    assert!(store.get_meeting("restore").unwrap().is_some());
    assert!(store.get_meeting("pinned").unwrap().is_some());
}

#[test]
fn full_plain_segment_archive_rolls_forward_but_pinned_archive_rejects_atomically() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let first = segment("session", "first", 1, "ASR");
    store.save_final(&first).unwrap();
    let connection = fixture.connection();
    let template:String=connection.query_row("SELECT current FROM meeting_segments WHERE session_id='session' AND segment_id='first'",[],|r|r.get(0)).unwrap();
    connection.execute("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<9999) INSERT INTO meeting_segments(session_id,segment_id,start_ms,end_ms,source_id,original,current,edited,version_count,text_bytes) SELECT 'session','bulk-'||i,2000+i,3000+i,'mic:default',json_set(?1,'$.segmentId','bulk-'||i,'$.startMs',2000+i,'$.endMs',3000+i),json_set(?1,'$.segmentId','bulk-'||i,'$.startMs',2000+i,'$.endMs',3000+i),0,1,3 FROM n",[template]).unwrap();
    connection
        .execute(
            "UPDATE meetings SET segment_count=10000,text_bytes=30000 WHERE session_id='session'",
            [],
        )
        .unwrap();
    let mut incoming = segment("session", "incoming", 1, "ASR");
    incoming.start_ms = 15000;
    incoming.end_ms = Some(16000);
    store.save_final(&incoming).unwrap();
    assert!(store
        .get_segment_evidence("session", "first")
        .unwrap()
        .is_none());
    assert_eq!(
        store.get_meeting("session").unwrap().unwrap().segment_count,
        10000
    );
    store.pin_meeting_evidence("session").unwrap();
    let mut blocked = incoming;
    blocked.id = "blocked".into();
    blocked.start_ms = 17000;
    blocked.end_ms = Some(18000);
    assert!(store.save_final(&blocked).is_err());
    assert!(store
        .get_final_segment("session", "blocked")
        .unwrap()
        .is_none());
    assert!(store
        .get_segment_evidence("session", "blocked")
        .unwrap()
        .is_none());
    assert_eq!(
        store.get_meeting("session").unwrap().unwrap().segment_count,
        10000
    );
}

#[test]
fn failed_multirow_evidence_write_rolls_back_prior_accepted_row() {
    let fixture = Fixture::new();
    let store = Store::open(&fixture.path).unwrap();
    fixture.connection().execute_batch("CREATE TRIGGER reject_second BEFORE INSERT ON transcript_versions WHEN NEW.segment_id='second' BEGIN SELECT RAISE(ABORT,'synthetic second row failure'); END;").unwrap();
    assert!(store
        .save_finals(&[
            segment("session", "first", 1, "first"),
            segment("session", "second", 1, "second")
        ])
        .is_err());
    assert!(store
        .get_segment_evidence("session", "first")
        .unwrap()
        .is_none());
    assert!(store
        .get_final_segment("session", "first")
        .unwrap()
        .is_none());
    assert!(store.get_meeting("session").unwrap().is_none());
    let remaining: usize = fixture
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM transcript_versions WHERE session_id=?1",
            params!["session"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(remaining, 0);
}
