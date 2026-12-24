//! Synthetic core stress. Audio timestamps advance one hour without recording or sleeps.
#![expect(
    clippy::unwrap_used,
    reason = "Synthetic fixture assertions deliberately fail immediately on errors"
)]

use std::collections::BTreeMap;
use std::time::Instant;

use sidecue_core::{
    SourceType, Store, TranscriptAggregator, TranscriptHypothesis, TranscriptSegment,
    TranscriptState,
};

fn input(
    session: &str,
    source: SourceType,
    index: u64,
    text: &str,
    state: TranscriptState,
) -> TranscriptHypothesis {
    TranscriptHypothesis {
        kind: sidecue_core::HypothesisKind::Provider,
        session_id: session.to_owned(),
        source_id: match source {
            SourceType::Microphone => "mic-fixture",
            SourceType::System => "system-fixture",
        }
        .to_owned(),
        source_type: source,
        epoch: index / 1_200,
        start_ms: index * 500,
        end_ms: Some(index * 500 + 450),
        text: text.to_owned(),
        state,
        confidence: Some(0.9),
        language: Some("multi".to_owned()),
    }
}

fn new_directory() -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!("sidecue-stress-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

#[test]
fn accelerated_sixty_audio_minutes_bound_history_and_release_session_resources() {
    let started = Instant::now();
    let directory = new_directory();
    let path = directory.join("stress.sqlite");
    let store = Store::open(&path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let session = "synthetic-hour";
    let mut first_snapshot = None;
    let mut last_snapshot = None;
    let mut snapshots_saved = 0_u64;
    let mut max_current_rows = 0_usize;
    let mut max_live_text_capacity_bytes = 0_usize;
    let mut event_count = 0_u64;
    for index in 0..7_200 {
        for source in [SourceType::Microphone, SourceType::System] {
            let partial = format!("Rust и React {index}");
            let complete =
                format!("Rust и React {index}: LangGraph, Temporal и Kubernetes сравниваются.");
            let selected = aggregator
                .apply(input(
                    session,
                    source,
                    index,
                    &partial,
                    TranscriptState::Partial,
                ))
                .unwrap()
                .unwrap();
            aggregator
                .apply(input(
                    session,
                    source,
                    index,
                    &complete,
                    TranscriptState::Partial,
                ))
                .unwrap();
            aggregator
                .apply(input(
                    session,
                    source,
                    index,
                    &complete,
                    TranscriptState::Partial,
                ))
                .unwrap();
            let final_row = aggregator
                .apply(input(
                    session,
                    source,
                    index,
                    &complete,
                    TranscriptState::Final,
                ))
                .unwrap()
                .unwrap();
            store.save_final(&final_row).unwrap();
            assert!(aggregator
                .apply(input(
                    session,
                    source,
                    index,
                    &complete,
                    TranscriptState::Final
                ))
                .unwrap()
                .is_none());
            assert!(aggregator
                .apply(input(
                    session,
                    source,
                    index,
                    "late partial",
                    TranscriptState::Partial
                ))
                .unwrap()
                .is_none());
            event_count += 6;
            if index % 24 == 0 {
                let revisions = BTreeMap::from([(selected.id.clone(), selected.revision)]);
                let snapshot = aggregator
                    .create_snapshot_at_revisions(
                        session,
                        &partial,
                        std::slice::from_ref(&selected.id),
                        &revisions,
                        30,
                    )
                    .unwrap();
                assert!(snapshot.provisional);
                store.save_snapshot(&snapshot).unwrap();
                if first_snapshot.is_none() {
                    first_snapshot = Some(snapshot.clone());
                }
                last_snapshot = Some(snapshot);
                snapshots_saved += 1;
            }
        }
        if index % 600 == 0 || index == 7_199 {
            let rows = aggregator.segments(session);
            max_current_rows = max_current_rows.max(rows.len());
            max_live_text_capacity_bytes = max_live_text_capacity_bytes.max(
                rows.iter()
                    .map(|row| row.text.capacity() + row.stable_prefix.capacity())
                    .sum(),
            );
            assert!(rows.len() <= 10_000 && max_live_text_capacity_bytes <= 32 * 1_024 * 1_024);
        }
    }
    let retained_rows = store.list_segments(session, 10_000).unwrap();
    assert_eq!(retained_rows.len(), 10_000);
    assert!(retained_rows
        .windows(2)
        .all(|pair| pair[0].start_ms <= pair[1].start_ms));
    assert_eq!(
        retained_rows
            .iter()
            .filter(|row| row.source_type == SourceType::Microphone)
            .count(),
        5_000
    );
    assert_eq!(retained_rows.last().unwrap().start_ms, 3_599_500);
    let first_snapshot = first_snapshot.unwrap();
    let last_snapshot = last_snapshot.unwrap();
    assert!(store.get_snapshot(&first_snapshot.id).unwrap().is_none());
    assert_eq!(
        store.get_snapshot(&last_snapshot.id).unwrap(),
        Some(last_snapshot)
    );
    let metadata = rusqlite::Connection::open(&path).unwrap();
    let snapshots_retained: usize = metadata
        .query_row("SELECT COUNT(*) FROM snapshots", [], |row| row.get(0))
        .unwrap();
    assert_eq!(snapshots_retained, 500);
    drop(metadata);
    // These are core session/reset/delete cycles, not device or network Start/Stop tests.
    for cycle in 0..100 {
        let id = format!("reset-session-{cycle}");
        for source in [SourceType::Microphone, SourceType::System] {
            let row = aggregator
                .apply(input(
                    &id,
                    source,
                    0,
                    "session reset fixture",
                    TranscriptState::Final,
                ))
                .unwrap()
                .unwrap();
            store.save_final(&row).unwrap();
            let snapshot = aggregator
                .create_snapshot(
                    &id,
                    "session reset fixture",
                    std::slice::from_ref(&row.id),
                    30,
                )
                .unwrap();
            store.save_snapshot(&snapshot).unwrap();
        }
        aggregator.delete_session(&id);
        store.delete_session(&id).unwrap();
        assert!(
            aggregator.segments(&id).is_empty()
                && store.list_segments(&id, 100).unwrap().is_empty()
        );
    }
    aggregator.delete_session(session);
    store.delete_session(session).unwrap();
    assert!(aggregator.segments(session).is_empty() && store.list_sessions().unwrap().is_empty());
    let database_peak_bytes = std::fs::metadata(&path).unwrap().len();
    drop(store);
    let renamed = directory.join("released.sqlite");
    std::fs::rename(&path, &renamed).unwrap();
    {
        let reopened = Store::open(&renamed).unwrap();
        assert!(reopened.list_sessions().unwrap().is_empty());
    }
    std::fs::remove_dir_all(directory).unwrap();
    eprintln!(
        "{}",
        serde_json::json!({
            "scope": "core-only accelerated synthetic timestamps; no real audio or cloud",
            "audioTimeMs": 3_600_000, "wallClockMs": started.elapsed().as_millis(),
            "hypothesisEvents": event_count, "finalSegmentInputs": 14_400,
            "sourceCount": 2, "connectionEpochsPerSource": 6,
            "maxCurrentRowCount": max_current_rows,
            "maxLiveTextCapacityBytes": max_live_text_capacity_bytes,
            "retainedFinalRows": retained_rows.len(), "snapshotsSaved": snapshots_saved,
            "snapshotsRetained": snapshots_retained, "sessionClearDeleteCycles": 100,
            "databasePeakBytes": database_peak_bytes, "finalSessions": 0,
            "sqliteFileRenameAfterDrop": true
        })
    );
}

#[test]
fn oversized_rows_hit_the_byte_budget_before_the_row_count_cap() {
    let mut aggregator = TranscriptAggregator::default();
    let text = "x".repeat(65_000);
    for index in 0..600 {
        aggregator
            .apply(input(
                "large-rows",
                SourceType::Microphone,
                index,
                &text,
                TranscriptState::Final,
            ))
            .unwrap();
    }
    let rows = aggregator.segments("large-rows");
    let bytes: usize = rows
        .iter()
        .map(|row| row.text.capacity() + row.stable_prefix.capacity())
        .sum();
    assert!(rows.len() < 600 && bytes <= 32 * 1_024 * 1_024);
    aggregator.delete_session("large-rows");
    assert!(aggregator.segments("large-rows").is_empty());
}

#[test]
fn retention_write_batches_are_bounded_and_throttled_without_sleeping() {
    let directory = new_directory();
    let path = directory.join("retention.sqlite");
    let store = Store::open(&path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let first = aggregator
        .apply(input(
            "retention-session",
            SourceType::Microphone,
            0,
            "retention fixture",
            TranscriptState::Final,
        ))
        .unwrap()
        .unwrap();
    store.save_final(&first).unwrap();
    let snapshot = aggregator
        .create_snapshot(
            "retention-session",
            "retention fixture",
            std::slice::from_ref(&first.id),
            30,
        )
        .unwrap();
    store.save_snapshot(&snapshot).unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    store.purge_expired_at(7, now - 61_000).unwrap();
    let metadata = rusqlite::Connection::open(&path).unwrap();
    {
        let transaction = metadata.unchecked_transaction().unwrap();
        transaction
            .execute(
                "UPDATE segments SET created_ms=?1",
                [now - 8 * 24 * 60 * 60 * 1_000],
            )
            .unwrap();
        transaction
            .execute(
                "UPDATE snapshots SET created_ms=?1",
                [now - 8 * 24 * 60 * 60 * 1_000],
            )
            .unwrap();
        for index in 1..1_101 {
            let row = TranscriptSegment {
                id: format!("expired-{index}"),
                start_ms: index,
                end_ms: Some(index + 1),
                ..first.clone()
            };
            transaction.execute("INSERT INTO segments(id,session_id,start_ms,source_id,revision,created_ms,payload) VALUES(?1,?2,?3,?4,?5,?6,?7)", rusqlite::params![row.id, row.session_id, row.start_ms as i64, row.source_id, row.revision as i64, now - 8 * 24 * 60 * 60 * 1_000, serde_json::to_string(&row).unwrap()]).unwrap();
        }
        transaction.commit().unwrap();
    }
    let fresh = aggregator
        .apply(input(
            "retention-session",
            SourceType::Microphone,
            10_000,
            "fresh fixture",
            TranscriptState::Final,
        ))
        .unwrap()
        .unwrap();
    store.save_final(&fresh).unwrap();
    let expired_after_first: usize = metadata
        .query_row(
            "SELECT COUNT(*) FROM segments WHERE created_ms<?1",
            [now - 7 * 24 * 60 * 60 * 1_000],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(expired_after_first, 101);
    assert!(store.get_snapshot(&snapshot.id).unwrap().is_none());
    let second = aggregator
        .apply(input(
            "retention-session",
            SourceType::Microphone,
            10_001,
            "fresh fixture",
            TranscriptState::Final,
        ))
        .unwrap()
        .unwrap();
    store.save_final(&second).unwrap();
    let expired_after_second: usize = metadata
        .query_row(
            "SELECT COUNT(*) FROM segments WHERE created_ms<?1",
            [now - 7 * 24 * 60 * 60 * 1_000],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(expired_after_second, 101);
    assert_eq!(store.purge_expired(7).unwrap(), 101);
    assert_eq!(
        store
            .list_segments("retention-session", 10_000)
            .unwrap()
            .len(),
        2
    );
    store.delete_session("retention-session").unwrap();
    drop(metadata);
    drop(store);
    std::fs::remove_dir_all(directory).unwrap();
}
