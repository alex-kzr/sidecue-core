#![expect(
    clippy::unwrap_used,
    reason = "Fixture setup and assertions fail immediately"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use sidecue_core::{
    default_actions, CoreError, HypothesisKind, SourceType, Store, TranscriptAggregator,
    TranscriptHypothesis, TranscriptMutation, TranscriptPatch, TranscriptScope, TranscriptState,
};

fn scope() -> TranscriptScope {
    TranscriptScope {
        session_id: "session".into(),
        source_id: "mic".into(),
        source_type: SourceType::Microphone,
        epoch: 0,
    }
}

fn hypothesis(
    start: u64,
    end: u64,
    text: &str,
    state: TranscriptState,
    kind: HypothesisKind,
) -> TranscriptHypothesis {
    TranscriptHypothesis {
        kind,
        session_id: "session".into(),
        source_id: "mic".into(),
        source_type: SourceType::Microphone,
        epoch: 0,
        start_ms: start,
        end_ms: Some(end),
        text: text.into(),
        state,
        confidence: None,
        language: Some("ru".into()),
    }
}

fn provider(start: u64, end: u64, text: &str, state: TranscriptState) -> TranscriptMutation {
    TranscriptMutation::Upsert(hypothesis(
        start,
        end,
        text,
        state,
        HypothesisKind::Provider,
    ))
}

fn carry(start: u64, end: u64, text: &str) -> TranscriptMutation {
    TranscriptMutation::Upsert(hypothesis(
        start,
        end,
        text,
        TranscriptState::Partial,
        HypothesisKind::Carry,
    ))
}

fn publish(
    aggregator: &mut TranscriptAggregator,
    store: &Store,
    changes: Vec<TranscriptMutation>,
) -> Option<TranscriptPatch> {
    let plan = aggregator.prepare_patch(scope(), changes).unwrap();
    store.save_finals(plan.final_upserts()).unwrap();
    plan.commit()
}

fn visible(aggregator: &TranscriptAggregator) -> Vec<String> {
    aggregator
        .segments("session")
        .into_iter()
        .map(|row| row.text)
        .collect()
}

fn seed_tail(aggregator: &mut TranscriptAggregator, store: &Store) -> TranscriptPatch {
    publish(
        aggregator,
        store,
        vec![provider(
            0,
            9_100,
            "alpha beta tail",
            TranscriptState::Partial,
        )],
    )
    .unwrap();
    publish(
        aggregator,
        store,
        vec![
            provider(0, 8_490, "alpha beta", TranscriptState::Final),
            carry(8_490, 9_100, "tail"),
        ],
    )
    .unwrap()
}

struct DatabaseFixture {
    directory: PathBuf,
    path: PathBuf,
}
impl DatabaseFixture {
    fn new() -> Self {
        let directory =
            std::env::temp_dir().join(format!("sidecue-patch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("patch.sqlite");
        Self { directory, path }
    }
    fn connection(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(&self.path).unwrap()
    }
}
impl Drop for DatabaseFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

#[test]
fn provider_uuid_is_pinned_and_carry_at_same_boundary_has_a_different_identity() {
    let input = hypothesis(
        0,
        9_100,
        "alpha beta tail",
        TranscriptState::Partial,
        HypothesisKind::Provider,
    );
    assert_eq!(input.segment_id(), "93b572e5-6610-5dea-b0f3-aab09527807d");
    let mut tail = input.clone();
    tail.kind = HypothesisKind::Carry;
    assert_ne!(input.segment_id(), tail.segment_id());
    let mut legacy = serde_json::to_value(&input).unwrap();
    legacy.as_object_mut().unwrap().remove("kind");
    let decoded: TranscriptHypothesis = serde_json::from_value(legacy).unwrap();
    assert_eq!(decoded.kind, HypothesisKind::Provider);
    assert_eq!(decoded.segment_id(), input.segment_id());
}

#[test]
fn shorter_final_keeps_tail_then_replacement_retires_carry_atomically_without_duplicates() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let initial = publish(
        &mut aggregator,
        &store,
        vec![provider(
            0,
            9_100,
            "alpha beta tail",
            TranscriptState::Partial,
        )],
    )
    .unwrap();
    assert_eq!(visible(&aggregator), ["alpha beta tail"]);
    let prepared = aggregator
        .prepare_patch(
            scope(),
            vec![
                provider(0, 8_490, "alpha beta", TranscriptState::Final),
                carry(8_490, 9_100, "tail"),
            ],
        )
        .unwrap();
    assert_eq!(prepared.final_upserts().len(), 1);
    store.save_finals(prepared.final_upserts()).unwrap();
    let final_with_tail = prepared.commit().unwrap();
    assert_eq!(final_with_tail.sequence, initial.sequence + 1);
    assert_eq!(visible(&aggregator), ["alpha beta", "tail"]);
    let tail = final_with_tail
        .upserts
        .iter()
        .find(|row| row.state == TranscriptState::Partial)
        .unwrap();
    let replacement_id = hypothesis(
        8_490,
        9_100,
        "tail",
        TranscriptState::Final,
        HypothesisKind::Provider,
    )
    .segment_id();
    assert_ne!(tail.id, replacement_id);
    let replacement = publish(
        &mut aggregator,
        &store,
        vec![
            provider(8_490, 9_100, "tail", TranscriptState::Final),
            TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
        ],
    )
    .unwrap();
    assert_eq!(replacement.sequence, final_with_tail.sequence + 1);
    assert_eq!(replacement.removals[0].id, tail.id);
    assert_eq!(replacement.removals[0].revision, tail.revision);
    assert_eq!(visible(&aggregator), ["alpha beta", "tail"]);
    assert!(aggregator
        .segments("session")
        .iter()
        .all(|row| row.state == TranscriptState::Final));
    assert_eq!(store.list_segments("session", 100).unwrap().len(), 2);
}

#[test]
fn carry_is_always_partial_unchanged_repeats_are_noop_and_changed_patch_includes_current_carry() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = seed_tail(&mut aggregator, &store);
    let tail = original
        .upserts
        .iter()
        .find(|row| row.state == TranscriptState::Partial)
        .unwrap();
    assert_eq!(tail.stable_prefix, "");
    assert!(publish(&mut aggregator, &store, vec![carry(8_490, 9_100, "tail")]).is_none());
    let changed = publish(
        &mut aggregator,
        &store,
        vec![provider(
            10_000,
            11_000,
            "other result",
            TranscriptState::Partial,
        )],
    )
    .unwrap();
    assert_eq!(
        changed.upserts.iter().find(|row| row.id == tail.id),
        Some(tail)
    );
    assert_eq!(changed.sequence, original.sequence + 1);
    assert!(store.save_final(tail).is_err());
    assert!(store.save_finals(std::slice::from_ref(tail)).is_err());
    assert_eq!(store.list_segments("session", 100).unwrap().len(), 1);
    let mut promoted = tail.clone();
    promoted.state = TranscriptState::Final;
    promoted.revision += 1;
    assert!(aggregator.upsert(promoted).is_err());
}

#[test]
fn retired_carry_stays_retired_and_selected_old_revision_stays_provisional_and_frozen() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let seeded = seed_tail(&mut aggregator, &store);
    let tail = seeded
        .upserts
        .iter()
        .find(|row| row.state == TranscriptState::Partial)
        .unwrap();
    let selected_ids = std::slice::from_ref(&tail.id);
    let revisions = BTreeMap::from([(tail.id.clone(), tail.revision)]);
    let frozen = aggregator
        .create_snapshot_at_revisions("session", &tail.text, selected_ids, &revisions, 30)
        .unwrap();
    store.save_snapshot(&frozen).unwrap();
    let chat = store
        .create_chat(&frozen, &default_actions().remove(0))
        .unwrap();
    publish(
        &mut aggregator,
        &store,
        vec![
            TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
            provider(8_490, 9_100, "tail confirmed", TranscriptState::Final),
        ],
    )
    .unwrap();
    assert!(aggregator.get_segment(&tail.id).is_none());
    let selected_after_retire = aggregator
        .create_snapshot_at_revisions("session", &tail.text, selected_ids, &revisions, 30)
        .unwrap();
    assert!(selected_after_retire.provisional);
    assert_eq!(selected_after_retire.segment_revisions, revisions);
    assert_eq!(
        store.get_snapshot(&frozen.id).unwrap(),
        Some(frozen.clone())
    );
    assert_eq!(store.get_chat(&chat.id).unwrap().unwrap().snapshot, frozen);
    assert!(publish(
        &mut aggregator,
        &store,
        vec![carry(8_490, 9_200, "late resurrected tail")]
    )
    .is_none());
    assert!(publish(
        &mut aggregator,
        &store,
        vec![TranscriptMutation::RetireCarry { boundary_ms: 8_490 }]
    )
    .is_none());
    assert_eq!(visible(&aggregator), ["alpha beta", "tail confirmed"]);
    assert!(aggregator
        .create_snapshot_at_revisions("other-session", &tail.text, selected_ids, &revisions, 0)
        .is_err());
}

#[test]
fn changing_boundary_retires_old_carry_and_keeps_genuinely_repeated_timed_words_distinct() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    publish(
        &mut aggregator,
        &store,
        vec![
            provider(0, 1_000, "yes", TranscriptState::Final),
            carry(1_000, 2_000, "yes"),
        ],
    )
    .unwrap();
    let next = publish(
        &mut aggregator,
        &store,
        vec![
            TranscriptMutation::RetireCarry { boundary_ms: 1_000 },
            provider(1_000, 2_000, "yes", TranscriptState::Final),
            carry(2_000, 3_000, "yes"),
        ],
    )
    .unwrap();
    assert_eq!(next.removals.len(), 1);
    assert_eq!(visible(&aggregator), ["yes", "yes", "yes"]);
    let rows = aggregator.segments("session");
    assert_eq!(
        rows.iter()
            .map(|row| row.id.as_str())
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    assert_eq!(rows[2].state, TranscriptState::Partial);
}

#[test]
fn invalid_patches_reject_the_whole_batch_and_preserve_existing_final_and_tail() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    seed_tail(&mut aggregator, &store);
    let before = aggregator.segments("session");
    let mut wrong_source = hypothesis(
        12_000,
        13_000,
        "wrong",
        TranscriptState::Final,
        HypothesisKind::Provider,
    );
    wrong_source.source_id = "other".into();
    let mut wrong_epoch = wrong_source.clone();
    wrong_epoch.source_id = "mic".into();
    wrong_epoch.epoch = 1;
    let mut invalid_confidence = hypothesis(
        12_000,
        13_000,
        "bad confidence",
        TranscriptState::Final,
        HypothesisKind::Provider,
    );
    invalid_confidence.confidence = Some(f32::NAN);
    let invalid_cases = vec![
        vec![TranscriptMutation::Upsert(wrong_source)],
        vec![TranscriptMutation::Upsert(wrong_epoch)],
        vec![TranscriptMutation::Upsert(invalid_confidence)],
        vec![provider(
            12_000,
            11_000,
            "bad interval",
            TranscriptState::Final,
        )],
        vec![carry(9_000, 10_000, "overlapping second carry")],
        vec![carry(8_490, 9_200, " ")],
        vec![carry(8_490, 9_200, &"x".repeat(65_537))],
        vec![TranscriptMutation::Upsert(hypothesis(
            8_490,
            9_200,
            "fake final",
            TranscriptState::Final,
            HypothesisKind::Carry,
        ))],
        vec![
            provider(12_000, 13_000, "one", TranscriptState::Final),
            provider(12_000, 13_000, "two", TranscriptState::Final),
        ],
        vec![
            TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
            carry(8_490, 9_200, "same retired boundary"),
        ],
        vec![TranscriptMutation::RetireCarry { boundary_ms: 9_999 }],
    ];
    for mut invalid in invalid_cases {
        invalid.insert(
            0,
            provider(
                0,
                8_490,
                "would replace valid final",
                TranscriptState::Final,
            ),
        );
        assert!(aggregator.prepare_patch(scope(), invalid).is_err());
        assert_eq!(aggregator.segments("session"), before);
    }
    let mut unsafe_epoch = scope();
    unsafe_epoch.epoch = 9_007_199_254_740_992;
    assert!(aggregator.prepare_patch(unsafe_epoch, vec![]).is_err());
    assert_eq!(store.list_segments("session", 100).unwrap().len(), 1);
}

#[test]
fn retirement_cannot_target_a_forged_provider_final_or_manual_row() {
    let store = Store::in_memory().unwrap();
    for manual in [false, true] {
        let mut aggregator = TranscriptAggregator::default();
        let mut row = aggregator
            .apply(hypothesis(
                8_490,
                9_100,
                "provider",
                TranscriptState::Final,
                HypothesisKind::Provider,
            ))
            .unwrap()
            .unwrap();
        row.id = hypothesis(
            8_490,
            9_100,
            "provider",
            TranscriptState::Partial,
            HypothesisKind::Carry,
        )
        .segment_id();
        row.edited = manual;
        if manual {
            row.original_text = Some("raw".into());
        }
        aggregator.upsert(row.clone()).unwrap();
        assert!(aggregator
            .prepare_patch(
                scope(),
                vec![TranscriptMutation::RetireCarry { boundary_ms: 8_490 }]
            )
            .is_err());
        assert_eq!(aggregator.get_segment(&row.id), Some(&row));
    }
    assert!(store.list_sessions().unwrap().is_empty());
}

#[test]
fn source_session_and_epoch_scopes_cannot_retire_each_others_carry() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let seed = seed_tail(&mut aggregator, &store);
    let tail = seed
        .upserts
        .iter()
        .find(|row| row.state == TranscriptState::Partial)
        .unwrap();
    let mut other_source = scope();
    other_source.source_id = "other".into();
    let mut other_type = scope();
    other_type.source_type = SourceType::System;
    for other in [other_source, other_type] {
        let plan = aggregator
            .prepare_patch(
                other,
                vec![TranscriptMutation::RetireCarry { boundary_ms: 8_490 }],
            )
            .unwrap();
        let patch = plan.commit();
        assert!(patch.as_ref().is_none_or(|patch| patch.removals.is_empty()));
        assert_eq!(aggregator.get_segment(&tail.id), Some(tail));
    }
    let mut other_epoch = scope();
    other_epoch.epoch = 1;
    assert!(aggregator
        .prepare_patch(
            other_epoch,
            vec![TranscriptMutation::RetireCarry { boundary_ms: 8_490 }]
        )
        .unwrap()
        .commit()
        .unwrap()
        .removals
        .is_empty());
    let mut other_session = scope();
    other_session.session_id = "other-session".into();
    aggregator
        .prepare_patch(
            other_session,
            vec![TranscriptMutation::RetireCarry { boundary_ms: 8_490 }],
        )
        .unwrap()
        .commit();
    assert_eq!(aggregator.get_segment(&tail.id), Some(tail));
}

#[test]
fn dropped_prepared_plan_changes_neither_rows_nor_sequence_or_snapshot_cache() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let seed = seed_tail(&mut aggregator, &store);
    let before = aggregator.segments("session");
    drop(
        aggregator
            .prepare_patch(
                scope(),
                vec![
                    TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
                    provider(8_490, 9_100, "replacement", TranscriptState::Final),
                ],
            )
            .unwrap(),
    );
    assert_eq!(aggregator.segments("session"), before);
    let next = publish(
        &mut aggregator,
        &store,
        vec![carry(8_490, 9_200, "tail extended")],
    )
    .unwrap();
    assert_eq!(next.sequence, seed.sequence + 1);
    assert_eq!(next.removals.len(), 0);
}

#[test]
fn sqlite_failure_rolls_back_all_finals_and_dropping_plan_preserves_visible_carry() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    seed_tail(&mut aggregator, &store);
    let before = aggregator.segments("session");
    fixture.connection().execute_batch("CREATE TRIGGER reject_second BEFORE INSERT ON segments WHEN NEW.start_ms=13000 BEGIN SELECT RAISE(ABORT, 'fixture rejected second final'); END;").unwrap();
    let changes = vec![
        TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
        provider(
            11_000,
            12_000,
            "first transaction final",
            TranscriptState::Final,
        ),
        provider(
            13_000,
            14_000,
            "second transaction final",
            TranscriptState::Final,
        ),
    ];
    let plan = aggregator.prepare_patch(scope(), changes.clone()).unwrap();
    assert_eq!(plan.final_upserts().len(), 2);
    assert!(store.save_finals(plan.final_upserts()).is_err());
    drop(plan);
    assert_eq!(aggregator.segments("session"), before);
    assert_eq!(store.list_segments("session", 100).unwrap().len(), 1);
    fixture
        .connection()
        .execute_batch("DROP TRIGGER reject_second;")
        .unwrap();
    let retry = publish(&mut aggregator, &store, changes).unwrap();
    assert_eq!(retry.removals.len(), 1);
    assert_eq!(store.list_segments("session", 100).unwrap().len(), 3);
}

#[test]
fn strict_final_transaction_never_silently_skips_manual_or_newer_database_baseline() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = aggregator
        .apply(hypothesis(
            0,
            8_490,
            "original",
            TranscriptState::Final,
            HypothesisKind::Provider,
        ))
        .unwrap()
        .unwrap();
    store.save_final(&original).unwrap();
    let edited = store
        .edit_final_segment(
            "session",
            &original.id,
            original.revision,
            "manual corrected",
        )
        .unwrap();
    let extra = aggregator
        .apply(hypothesis(
            10_000,
            11_000,
            "extra",
            TranscriptState::Final,
            HypothesisKind::Provider,
        ))
        .unwrap()
        .unwrap();
    let mut stale = original.clone();
    stale.text = "would replace manual".into();
    stale.stable_prefix.clone_from(&stale.text);
    stale.revision = edited.revision + 1;
    assert!(store.save_finals(&[extra.clone(), stale]).is_err());
    assert_eq!(store.get_final_segment("session", &extra.id).unwrap(), None);
    assert_eq!(
        store.get_final_segment("session", &original.id).unwrap(),
        Some(edited.clone())
    );
    store.save_finals(std::slice::from_ref(&edited)).unwrap();
    assert!(store.save_finals(&[extra.clone(), extra]).is_err());
}

#[test]
fn ignored_sql_writes_and_inconsistent_sql_revision_roll_back_batch_and_leave_plan_uncommitted() {
    for inconsistent_revision in [false, true] {
        let fixture = DatabaseFixture::new();
        let store = Store::open(&fixture.path).unwrap();
        let mut aggregator = TranscriptAggregator::default();
        let seeded = seed_tail(&mut aggregator, &store);
        let before = aggregator.segments("session");
        let original = seeded
            .upserts
            .iter()
            .find(|row| row.state == TranscriptState::Final)
            .unwrap();
        let second = if inconsistent_revision {
            fixture
                .connection()
                .execute(
                    "UPDATE segments SET revision=99 WHERE id=?1",
                    [&original.id],
                )
                .unwrap();
            provider(
                0,
                8_490,
                "must not overwrite inconsistent SQL revision",
                TranscriptState::Final,
            )
        } else {
            fixture.connection().execute_batch("CREATE TRIGGER ignore_second BEFORE INSERT ON segments WHEN NEW.start_ms=13000 BEGIN SELECT RAISE(IGNORE); END;").unwrap();
            provider(
                13_000,
                14_000,
                "must not be silently ignored",
                TranscriptState::Final,
            )
        };
        let plan = aggregator
            .prepare_patch(
                scope(),
                vec![
                    TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
                    provider(
                        11_000,
                        12_000,
                        "first write must roll back",
                        TranscriptState::Final,
                    ),
                    second,
                ],
            )
            .unwrap();
        assert!(matches!(
            store.save_finals(plan.final_upserts()),
            Err(CoreError::Validation(_))
        ));
        drop(plan);
        assert_eq!(aggregator.segments("session"), before);
        assert_eq!(
            store.list_segments("session", 100).unwrap(),
            vec![original.clone()]
        );
    }
}

#[test]
fn manual_final_remains_protected_in_resident_and_rehydrated_patch_paths() {
    let store = Store::in_memory().unwrap();
    let mut resident = TranscriptAggregator::default();
    let original = publish(
        &mut resident,
        &store,
        vec![provider(0, 8_490, "original", TranscriptState::Final)],
    )
    .unwrap()
    .upserts
    .remove(0);
    let edited = store
        .edit_final_segment(
            "session",
            &original.id,
            original.revision,
            "manual corrected",
        )
        .unwrap();
    resident
        .apply_manual_revision(edited.clone(), original.revision)
        .unwrap();
    assert!(publish(
        &mut resident,
        &store,
        vec![provider(0, 9_100, "late provider", TranscriptState::Final)]
    )
    .is_none());
    assert_eq!(resident.get_segment(&edited.id), Some(&edited));
    let mut rehydrated = TranscriptAggregator::default();
    rehydrated
        .upsert(
            store
                .get_final_segment("session", &edited.id)
                .unwrap()
                .unwrap(),
        )
        .unwrap();
    assert!(publish(
        &mut rehydrated,
        &store,
        vec![provider(
            0,
            9_100,
            "late provider",
            TranscriptState::Partial
        )]
    )
    .is_none());
    assert_eq!(rehydrated.get_segment(&edited.id), Some(&edited));
    let restored = store
        .restore_final_segment("session", &edited.id, edited.revision)
        .unwrap();
    rehydrated
        .apply_manual_revision(restored.clone(), edited.revision)
        .unwrap();
    let accepted = publish(
        &mut rehydrated,
        &store,
        vec![provider(0, 9_100, "new raw final", TranscriptState::Final)],
    )
    .unwrap();
    assert_eq!(accepted.upserts[0].revision, restored.revision + 1);
    assert_eq!(accepted.upserts[0].original_text, None);
}

#[test]
fn patch_count_text_scope_and_revision_bounds_fail_before_any_mutation() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    seed_tail(&mut aggregator, &store);
    let before = aggregator.segments("session");
    let too_many = (0..257)
        .map(|index| {
            provider(
                10_000 + index * 1_000,
                11_000 + index * 1_000,
                "row",
                TranscriptState::Partial,
            )
        })
        .collect();
    assert!(aggregator.prepare_patch(scope(), too_many).is_err());
    let text = "x".repeat(65_536);
    let too_large = (0..17)
        .map(|index| {
            provider(
                10_000 + index * 1_000,
                11_000 + index * 1_000,
                &text,
                TranscriptState::Partial,
            )
        })
        .collect();
    assert!(aggregator.prepare_patch(scope(), too_large).is_err());
    assert_eq!(aggregator.segments("session"), before);
    let mut maximum = aggregator
        .apply(hypothesis(
            20_000,
            21_000,
            "max",
            TranscriptState::Final,
            HypothesisKind::Provider,
        ))
        .unwrap()
        .unwrap();
    maximum.revision = i64::MAX as u64;
    aggregator.upsert(maximum.clone()).unwrap();
    assert!(aggregator
        .prepare_patch(
            scope(),
            vec![provider(20_000, 21_000, "overflow", TranscriptState::Final)]
        )
        .is_err());
    assert_eq!(aggregator.get_segment(&maximum.id), Some(&maximum));
}

#[test]
fn retired_scope_capacity_is_bounded_without_reopening_tombstones_and_session_delete_releases_it() {
    let mut aggregator = TranscriptAggregator::default();
    for index in 0..1_024 {
        let mut channel = scope();
        channel.source_id = format!("source-{index}");
        aggregator
            .prepare_patch(
                channel,
                vec![TranscriptMutation::RetireCarry { boundary_ms: 0 }],
            )
            .unwrap()
            .commit();
    }
    assert!(aggregator
        .prepare_patch(scope(), vec![carry(0, 1_000, "over capacity")])
        .is_err());
    let mut first = scope();
    first.source_id = "source-0".into();
    let mut old = hypothesis(
        0,
        1_000,
        "must not resurrect",
        TranscriptState::Partial,
        HypothesisKind::Carry,
    );
    old.source_id = first.source_id.clone();
    assert!(aggregator
        .prepare_patch(first, vec![TranscriptMutation::Upsert(old)])
        .unwrap()
        .commit()
        .is_none());
    aggregator.delete_session("session");
    assert!(aggregator
        .prepare_patch(scope(), vec![carry(0, 1_000, "new session capacity")])
        .unwrap()
        .commit()
        .is_some());
}

#[test]
fn carry_revision_cache_is_byte_bounded_and_retirement_keeps_latest_selected_revision() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let text = "x".repeat(65_530);
    let first = publish(
        &mut aggregator,
        &store,
        vec![carry(1_000, 2_000, &format!("{text}first"))],
    )
    .unwrap()
    .upserts
    .remove(0);
    let mut latest = first.clone();
    for index in 0..140 {
        latest = publish(
            &mut aggregator,
            &store,
            vec![carry(1_000, 2_000, &format!("{text}{index:03}"))],
        )
        .unwrap()
        .upserts
        .remove(0);
    }
    let ids = std::slice::from_ref(&first.id);
    assert!(matches!(
        aggregator.create_snapshot_at_revisions(
            "session",
            "selected",
            ids,
            &BTreeMap::from([(first.id.clone(), first.revision)]),
            0
        ),
        Err(CoreError::UnknownRevision { .. })
    ));
    publish(
        &mut aggregator,
        &store,
        vec![TranscriptMutation::RetireCarry { boundary_ms: 1_000 }],
    )
    .unwrap();
    let frozen = aggregator
        .create_snapshot_at_revisions(
            "session",
            "selected",
            ids,
            &BTreeMap::from([(latest.id, latest.revision)]),
            0,
        )
        .unwrap();
    assert!(frozen.provisional);
    assert!(aggregator.segments("session").is_empty());
    assert!(store.list_sessions().unwrap().is_empty());
}

#[test]
fn schema_four_and_existing_segment_snapshot_payloads_stay_exact_across_runtime_patches() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let original = publish(
        &mut aggregator,
        &store,
        vec![provider(0, 8_490, "original", TranscriptState::Final)],
    )
    .unwrap()
    .upserts
    .remove(0);
    let snapshot = aggregator
        .create_snapshot(
            "session",
            &original.text,
            std::slice::from_ref(&original.id),
            30,
        )
        .unwrap();
    store.save_snapshot(&snapshot).unwrap();
    let connection = fixture.connection();
    let original_json: String = connection
        .query_row(
            "SELECT payload FROM segments WHERE id=?1",
            [&original.id],
            |row| row.get(0),
        )
        .unwrap();
    let snapshot_json: String = connection
        .query_row(
            "SELECT payload FROM snapshots WHERE id=?1",
            [&snapshot.id],
            |row| row.get(0),
        )
        .unwrap();
    publish(
        &mut aggregator,
        &store,
        vec![carry(8_490, 9_100, "uncommitted")],
    )
    .unwrap();
    publish(
        &mut aggregator,
        &store,
        vec![
            TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
            provider(8_490, 9_100, "committed", TranscriptState::Final),
        ],
    )
    .unwrap();
    let version: u32 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 9);
    let final_json: String = connection
        .query_row(
            "SELECT payload FROM segments WHERE id=?1",
            [&original.id],
            |row| row.get(0),
        )
        .unwrap();
    let frozen_json: String = connection
        .query_row(
            "SELECT payload FROM snapshots WHERE id=?1",
            [&snapshot.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(final_json, original_json);
    assert_eq!(frozen_json, snapshot_json);
    assert!(!serde_json::to_value(&original)
        .unwrap()
        .as_object()
        .unwrap()
        .contains_key("kind"));
    let event = publish(
        &mut aggregator,
        &store,
        vec![carry(10_000, 11_000, "second tail")],
    )
    .unwrap();
    let serialized = serde_json::to_value(event).unwrap();
    assert_eq!(serialized["sessionId"], "session");
    assert!(serialized.get("sourceType").is_some());
    assert!(serialized.get("removals").is_some());
}

#[test]
fn memory_pressure_evicts_normal_rows_and_keeps_current_carry_with_bounded_live_growth() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let tail = publish(
        &mut aggregator,
        &store,
        vec![carry(0, 1_000, "retained tail")],
    )
    .unwrap()
    .upserts
    .remove(0);
    let text = "x".repeat(65_536);
    for batch in 0..38 {
        let rows = (0..16)
            .map(|index| {
                let time = 2_000 + (batch * 16 + index) * 1_000;
                provider(time, time + 900, &text, TranscriptState::Partial)
            })
            .collect();
        let patch = publish(&mut aggregator, &store, rows).unwrap();
        assert!(patch.upserts.iter().any(|row| row.id == tail.id));
    }
    let live = aggregator.segments("session");
    assert!(live.len() < 609);
    assert_eq!(aggregator.get_segment(&tail.id), Some(&tail));
    assert!(live.iter().map(|row| row.text.len()).sum::<usize>() <= 32 * 1_024 * 1_024);
}

#[test]
fn missing_final_baselines_are_staged_without_evicting_oldest_carry_on_invalid_or_failed_patch() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let tail = publish(
        &mut aggregator,
        &store,
        vec![carry(0, 1_000, "oldest live carry")],
    )
    .unwrap()
    .upserts
    .remove(0);
    for index in 1..10_000 {
        aggregator
            .apply(hypothesis(
                index * 1_000,
                index * 1_000 + 900,
                "resident partial",
                TranscriptState::Partial,
                HypothesisKind::Provider,
            ))
            .unwrap();
    }
    assert_eq!(aggregator.segments("session").len(), 10_000);
    let before = aggregator.segments("session");
    let mut persisted_builder = TranscriptAggregator::default();
    let baseline_input = hypothesis(
        11_000_000,
        11_001_000,
        "persisted raw",
        TranscriptState::Final,
        HypothesisKind::Provider,
    );
    let baseline = persisted_builder
        .apply(baseline_input.clone())
        .unwrap()
        .unwrap();
    store.save_final(&baseline).unwrap();
    let edited = store
        .edit_final_segment(
            "session",
            &baseline.id,
            baseline.revision,
            "persisted manual correction",
        )
        .unwrap();
    assert!(aggregator.get_segment(&edited.id).is_none());
    let mut invalid = baseline_input.clone();
    invalid.start_ms = 12_000_000;
    invalid.end_ms = Some(12_001_000);
    invalid.confidence = Some(f32::INFINITY);
    assert!(aggregator
        .prepare_patch_with_baselines(
            scope(),
            vec![
                TranscriptMutation::Upsert(baseline_input.clone()),
                TranscriptMutation::Upsert(invalid)
            ],
            vec![edited.clone()]
        )
        .is_err());
    assert_eq!(aggregator.segments("session"), before);
    fixture.connection().execute_batch("CREATE TRIGGER reject_new BEFORE INSERT ON segments WHEN NEW.start_ms=12000000 BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;").unwrap();
    let mutations = vec![
        TranscriptMutation::Upsert(baseline_input),
        provider(12_000_000, 12_001_000, "new final", TranscriptState::Final),
    ];
    let plan = aggregator
        .prepare_patch_with_baselines(scope(), mutations.clone(), vec![edited.clone()])
        .unwrap();
    assert_eq!(plan.final_upserts().len(), 2);
    assert!(store.save_finals(plan.final_upserts()).is_err());
    drop(plan);
    assert_eq!(aggregator.segments("session"), before);
    assert_eq!(aggregator.get_segment(&tail.id), Some(&tail));
    assert!(aggregator.get_segment(&edited.id).is_none());
    assert_eq!(
        store.list_segments("session", 100).unwrap(),
        vec![edited.clone()]
    );
    fixture
        .connection()
        .execute_batch("DROP TRIGGER reject_new;")
        .unwrap();
    let plan = aggregator
        .prepare_patch_with_baselines(scope(), mutations, vec![edited.clone()])
        .unwrap();
    store.save_finals(plan.final_upserts()).unwrap();
    let committed = plan.commit().unwrap();
    assert!(committed.upserts.contains(&edited));
    assert!(committed.upserts.contains(&tail));
    assert_eq!(aggregator.get_segment(&tail.id), Some(&tail));
    assert_eq!(aggregator.get_segment(&edited.id), Some(&edited));
    assert_eq!(aggregator.segments("session").len(), 10_000);
}

#[test]
fn staged_restored_baseline_resumes_provider_revision_and_edited_baseline_keeps_frozen_text() {
    let store = Store::in_memory().unwrap();
    let mut initial = TranscriptAggregator::default();
    let input = hypothesis(
        0,
        8_490,
        "raw",
        TranscriptState::Final,
        HypothesisKind::Provider,
    );
    let original = initial.apply(input.clone()).unwrap().unwrap();
    store.save_final(&original).unwrap();
    let edited = store
        .edit_final_segment(
            "session",
            &original.id,
            original.revision,
            "manual correction",
        )
        .unwrap();
    let mut missing = TranscriptAggregator::default();
    let mut late = input.clone();
    late.text = "late changed raw".into();
    let plan = missing
        .prepare_patch_with_baselines(
            scope(),
            vec![TranscriptMutation::Upsert(late.clone())],
            vec![edited.clone()],
        )
        .unwrap();
    assert_eq!(plan.final_upserts(), std::slice::from_ref(&edited));
    store.save_finals(plan.final_upserts()).unwrap();
    assert_eq!(plan.commit().unwrap().upserts, vec![edited.clone()]);
    assert_eq!(missing.get_segment(&edited.id), Some(&edited));
    let restored = store
        .restore_final_segment("session", &edited.id, edited.revision)
        .unwrap();
    let mut reopened = TranscriptAggregator::default();
    let plan = reopened
        .prepare_patch_with_baselines(
            scope(),
            vec![TranscriptMutation::Upsert(late)],
            vec![restored.clone()],
        )
        .unwrap();
    assert_eq!(plan.final_upserts()[0].revision, restored.revision + 1);
    assert_eq!(plan.final_upserts()[0].text, "late changed raw");
    assert_eq!(plan.final_upserts()[0].original_text, None);
    store.save_finals(plan.final_upserts()).unwrap();
    let patch = plan.commit().unwrap();
    assert_eq!(
        store.get_final_segment("session", &edited.id).unwrap(),
        Some(patch.upserts[0].clone())
    );
}

#[test]
fn invalid_or_unrelated_staged_baselines_never_modify_live_rows() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    seed_tail(&mut aggregator, &store);
    let before = aggregator.segments("session");
    let input = hypothesis(
        15_000,
        16_000,
        "missing baseline",
        TranscriptState::Final,
        HypothesisKind::Provider,
    );
    let mut builder = TranscriptAggregator::default();
    let baseline = builder.apply(input.clone()).unwrap().unwrap();
    let mut wrong_source = baseline.clone();
    wrong_source.source_id = "other-source".into();
    let mut wrong_state = baseline.clone();
    wrong_state.state = TranscriptState::Partial;
    let mut wrong_id = baseline.clone();
    wrong_id.id = "unrelated-baseline".into();
    for baselines in [
        vec![wrong_source],
        vec![wrong_state],
        vec![wrong_id],
        vec![baseline.clone(), baseline.clone()],
    ] {
        assert!(aggregator
            .prepare_patch_with_baselines(
                scope(),
                vec![TranscriptMutation::Upsert(input.clone())],
                baselines
            )
            .is_err());
        assert_eq!(aggregator.segments("session"), before);
    }
    let resident = before
        .iter()
        .find(|row| row.state == TranscriptState::Final)
        .unwrap();
    let mut newer = resident.clone();
    newer.text = "unequal persisted revision".into();
    newer.stable_prefix.clone_from(&newer.text);
    newer.revision += 1;
    assert!(aggregator
        .prepare_patch_with_baselines(
            scope(),
            vec![provider(0, 8_490, "provider", TranscriptState::Final)],
            vec![newer]
        )
        .is_err());
    assert_eq!(aggregator.segments("session"), before);
}

#[test]
fn baseline_text_and_stable_prefix_share_the_patch_budget_without_hidden_extra_megabytes() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    seed_tail(&mut aggregator, &store);
    let before = aggregator.segments("session");
    let mut builder = TranscriptAggregator::default();
    let text = "x".repeat(65_536);
    let mut mutations = Vec::new();
    let mut baselines = Vec::new();
    for index in 0..8 {
        let start = 10_000 + index * 1_000;
        let baseline = builder
            .apply(hypothesis(
                start,
                start + 900,
                &text,
                TranscriptState::Final,
                HypothesisKind::Provider,
            ))
            .unwrap()
            .unwrap();
        mutations.push(provider(
            start,
            start + 900,
            "new partial",
            TranscriptState::Partial,
        ));
        baselines.push(baseline);
    }
    assert!(aggregator
        .prepare_patch_with_baselines(scope(), mutations, baselines)
        .is_err());
    assert_eq!(aggregator.segments("session"), before);
}

#[test]
fn middle_final_splits_timed_tail_into_disjoint_rows_in_chronological_order() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    publish(
        &mut aggregator,
        &store,
        vec![provider(
            0,
            10_500,
            "A they will next",
            TranscriptState::Partial,
        )],
    )
    .unwrap();
    let short = publish(
        &mut aggregator,
        &store,
        vec![
            provider(0, 8_490, "A", TranscriptState::Final),
            carry(8_490, 10_300, "they will next"),
        ],
    )
    .unwrap();
    let original = short
        .upserts
        .iter()
        .find(|row| row.state == TranscriptState::Partial)
        .unwrap();
    let selected = aggregator
        .create_snapshot_at_revisions(
            "session",
            &original.text,
            std::slice::from_ref(&original.id),
            &BTreeMap::from([(original.id.clone(), original.revision)]),
            30,
        )
        .unwrap();
    store.save_snapshot(&selected).unwrap();
    let split = publish(
        &mut aggregator,
        &store,
        vec![
            provider(9_000, 9_300, "will", TranscriptState::Final),
            carry(8_490, 8_800, "they"),
            carry(9_300, 10_300, "next"),
        ],
    )
    .unwrap();
    assert_eq!(visible(&aggregator), ["A", "they", "will", "next"]);
    assert!(split.removals.is_empty());
    let earlier = aggregator.get_segment(&original.id).unwrap();
    assert_eq!(earlier.revision, original.revision + 1);
    assert_eq!(earlier.text, "they");
    assert!(split
        .upserts
        .iter()
        .filter(|row| row.state == TranscriptState::Partial)
        .all(|row| row.stable_prefix.is_empty()));
    assert_eq!(
        store
            .list_segments("session", 100)
            .unwrap()
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>(),
        ["A", "will"]
    );
    let finish = publish(
        &mut aggregator,
        &store,
        vec![
            provider(8_490, 8_800, "they", TranscriptState::Final),
            provider(9_300, 10_300, "next", TranscriptState::Final),
            TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
            TranscriptMutation::RetireCarry { boundary_ms: 9_300 },
        ],
    )
    .unwrap();
    assert_eq!(finish.removals.len(), 2);
    assert_eq!(visible(&aggregator), ["A", "they", "will", "next"]);
    assert!(aggregator
        .segments("session")
        .iter()
        .all(|row| row.state == TranscriptState::Final));
    assert_eq!(store.get_snapshot(&selected.id).unwrap(), Some(selected));
}

#[test]
fn later_retirement_preserves_earlier_revision_and_allows_new_boundary_below_retired_max() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let start = publish(
        &mut aggregator,
        &store,
        vec![
            carry(8_490, 9_200, "they will"),
            carry(10_300, 10_600, "later"),
        ],
    )
    .unwrap();
    let earlier = start
        .upserts
        .iter()
        .find(|row| row.start_ms == 8_490)
        .unwrap();
    let later = start
        .upserts
        .iter()
        .find(|row| row.start_ms == 10_300)
        .unwrap();
    let retired = publish(
        &mut aggregator,
        &store,
        vec![TranscriptMutation::RetireCarry {
            boundary_ms: 10_300,
        }],
    )
    .unwrap();
    assert_eq!(retired.removals[0].id, later.id);
    assert_eq!(retired.upserts, vec![earlier.clone()]);
    assert!(publish(
        &mut aggregator,
        &store,
        vec![TranscriptMutation::RetireCarry {
            boundary_ms: 10_300
        }]
    )
    .is_none());
    assert!(publish(
        &mut aggregator,
        &store,
        vec![carry(10_300, 10_600, "late resurrection")]
    )
    .is_none());
    let updated = publish(
        &mut aggregator,
        &store,
        vec![carry(8_490, 9_200, "they will corrected")],
    )
    .unwrap();
    assert_eq!(updated.upserts[0].id, earlier.id);
    assert_eq!(updated.upserts[0].revision, earlier.revision + 1);
    let moved = publish(
        &mut aggregator,
        &store,
        vec![
            TranscriptMutation::RetireCarry { boundary_ms: 8_490 },
            provider(8_490, 8_800, "they", TranscriptState::Final),
            carry(8_800, 9_200, "will"),
        ],
    )
    .unwrap();
    assert_eq!(moved.removals[0].id, earlier.id);
    assert_eq!(visible(&aggregator), ["they", "will"]);
    assert!(publish(
        &mut aggregator,
        &store,
        vec![
            carry(8_490, 9_200, "retired earlier"),
            carry(10_300, 10_600, "retired later")
        ]
    )
    .is_none());
    let snapshot = aggregator
        .create_snapshot_at_revisions(
            "session",
            "later",
            std::slice::from_ref(&later.id),
            &BTreeMap::from([(later.id.clone(), later.revision)]),
            30,
        )
        .unwrap();
    assert!(snapshot.provisional);
}

#[test]
fn every_changed_patch_includes_all_current_carries_without_changing_their_revisions() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let changes = vec![
        carry(1_000, 2_000, "yes"),
        carry(3_000, 4_000, "yes"),
        carry(5_000, 6_000, "yes"),
    ];
    let initial = publish(&mut aggregator, &store, changes.clone()).unwrap();
    assert!(publish(&mut aggregator, &store, changes).is_none());
    let patch = publish(
        &mut aggregator,
        &store,
        vec![provider(7_000, 8_000, "other", TranscriptState::Partial)],
    )
    .unwrap();
    assert_eq!(patch.sequence, initial.sequence + 1);
    for carry in &initial.upserts {
        assert!(patch.upserts.contains(carry));
        assert_eq!(carry.state, TranscriptState::Partial);
        assert_eq!(carry.stable_prefix, "");
    }
    let retired = publish(
        &mut aggregator,
        &store,
        vec![TranscriptMutation::RetireCarry { boundary_ms: 3_000 }],
    )
    .unwrap();
    assert_eq!(retired.upserts.len(), 2);
    assert_eq!(retired.removals.len(), 1);
    assert_eq!(visible(&aggregator), ["yes", "yes", "other"]);
    assert!(store.list_sessions().unwrap().is_empty());
}

#[test]
fn active_carry_capacity_and_invalid_intervals_fail_atomically_and_retirement_releases_capacity() {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let initial = (0..64)
        .map(|index| carry(index * 1_000, index * 1_000 + 500, "pending"))
        .collect();
    let original = publish(&mut aggregator, &store, initial).unwrap();
    let before = aggregator.segments("session");
    let invalid = vec![
        provider(70_000, 71_000, "must not persist", TranscriptState::Final),
        carry(64_000, 64_500, "overflow"),
    ];
    assert!(aggregator.prepare_patch(scope(), invalid).is_err());
    assert_eq!(aggregator.segments("session"), before);
    assert!(store.list_sessions().unwrap().is_empty());
    let mut missing_end = hypothesis(
        1_000,
        1_500,
        "pending",
        TranscriptState::Partial,
        HypothesisKind::Carry,
    );
    missing_end.end_ms = None;
    for invalid in [
        vec![carry(1_000, 2_100, "overlap")],
        vec![carry(1_000, 1_000, "empty range")],
        vec![TranscriptMutation::Upsert(missing_end)],
    ] {
        assert!(aggregator.prepare_patch(scope(), invalid).is_err());
        assert_eq!(aggregator.segments("session"), before);
    }
    let replaced = publish(
        &mut aggregator,
        &store,
        vec![
            TranscriptMutation::RetireCarry { boundary_ms: 0 },
            carry(64_000, 64_500, "replacement"),
        ],
    )
    .unwrap();
    assert_eq!(replaced.sequence, original.sequence + 1);
    assert_eq!(replaced.upserts.len(), 64);
    assert_eq!(aggregator.segments("session").len(), 64);
}

#[test]
fn exact_retirement_capacity_rejects_overflow_then_compacts_below_active_carries_without_losing_cache(
) {
    let store = Store::in_memory().unwrap();
    let mut aggregator = TranscriptAggregator::default();
    publish(
        &mut aggregator,
        &store,
        vec![carry(0, 500, "ancient unresolved")],
    )
    .unwrap();
    let mut selected = None;
    for index in 1..=256 {
        let start = index * 1_000;
        let created = publish(
            &mut aggregator,
            &store,
            vec![carry(start, start + 500, "later")],
        )
        .unwrap();
        selected = created
            .upserts
            .iter()
            .find(|row| row.start_ms == start)
            .cloned();
        publish(
            &mut aggregator,
            &store,
            vec![TranscriptMutation::RetireCarry { boundary_ms: start }],
        )
        .unwrap();
    }
    let selected = selected.unwrap();
    publish(
        &mut aggregator,
        &store,
        vec![carry(257_000, 257_500, "pending overflow")],
    )
    .unwrap();
    let before = aggregator.segments("session");
    let failed = vec![
        TranscriptMutation::RetireCarry {
            boundary_ms: 257_000,
        },
        provider(300_000, 301_000, "must not persist", TranscriptState::Final),
        carry(258_000, 258_500, "new tail"),
    ];
    assert!(aggregator.prepare_patch(scope(), failed.clone()).is_err());
    assert_eq!(aggregator.segments("session"), before);
    assert!(store.list_sessions().unwrap().is_empty());
    assert!(publish(
        &mut aggregator,
        &store,
        vec![TranscriptMutation::RetireCarry {
            boundary_ms: 256_000
        }]
    )
    .is_none());
    let mut retry = failed;
    retry.push(TranscriptMutation::RetireCarry { boundary_ms: 0 });
    let compacted = publish(&mut aggregator, &store, retry).unwrap();
    assert_eq!(compacted.removals.len(), 2);
    assert_eq!(visible(&aggregator), ["new tail", "must not persist"]);
    assert!(publish(
        &mut aggregator,
        &store,
        vec![
            carry(0, 500, "oldest retired"),
            carry(1_000, 1_500, "pruned retired"),
            carry(256_000, 256_500, "recent retired")
        ]
    )
    .is_none());
    let snapshot = aggregator
        .create_snapshot_at_revisions(
            "session",
            &selected.text,
            std::slice::from_ref(&selected.id),
            &BTreeMap::from([(selected.id.clone(), selected.revision)]),
            30,
        )
        .unwrap();
    assert!(snapshot.provisional);
    aggregator.delete_session("session");
    assert!(publish(
        &mut aggregator,
        &store,
        vec![carry(0, 500, "new runtime session")]
    )
    .is_some());
}

#[test]
fn sqlite_failure_keeps_both_carries_their_revisions_and_retirement_guards_until_retry() {
    let fixture = DatabaseFixture::new();
    let store = Store::open(&fixture.path).unwrap();
    let mut aggregator = TranscriptAggregator::default();
    publish(
        &mut aggregator,
        &store,
        vec![
            provider(0, 8_490, "A", TranscriptState::Final),
            carry(8_490, 8_800, "they"),
            carry(9_300, 10_300, "next"),
        ],
    )
    .unwrap();
    let before = aggregator.segments("session");
    let earlier = before.iter().find(|row| row.start_ms == 8_490).unwrap();
    let later = before.iter().find(|row| row.start_ms == 9_300).unwrap();
    fixture.connection().execute_batch("CREATE TRIGGER reject_multi BEFORE INSERT ON segments WHEN NEW.start_ms=13000 BEGIN SELECT RAISE(ABORT, 'fixture multi-carry failure'); END;").unwrap();
    let mutations = vec![
        TranscriptMutation::RetireCarry { boundary_ms: 9_300 },
        provider(9_300, 10_300, "next", TranscriptState::Final),
        provider(13_000, 14_000, "later final", TranscriptState::Final),
        carry(8_490, 8_800, "they corrected"),
        carry(14_000, 14_500, "new tail"),
    ];
    let plan = aggregator
        .prepare_patch(scope(), mutations.clone())
        .unwrap();
    assert!(store.save_finals(plan.final_upserts()).is_err());
    drop(plan);
    assert_eq!(aggregator.segments("session"), before);
    assert_eq!(store.list_segments("session", 100).unwrap().len(), 1);
    assert!(publish(&mut aggregator, &store, vec![carry(9_300, 10_300, "next")]).is_none());
    fixture
        .connection()
        .execute_batch("DROP TRIGGER reject_multi;")
        .unwrap();
    let committed = publish(&mut aggregator, &store, mutations).unwrap();
    assert_eq!(committed.removals[0].id, later.id);
    assert_eq!(
        aggregator.get_segment(&earlier.id).unwrap().revision,
        earlier.revision + 1
    );
    assert_eq!(
        visible(&aggregator),
        ["A", "they corrected", "next", "later final", "new tail"]
    );
    let snapshot = aggregator
        .create_snapshot_at_revisions(
            "session",
            &later.text,
            std::slice::from_ref(&later.id),
            &BTreeMap::from([(later.id.clone(), later.revision)]),
            30,
        )
        .unwrap();
    assert!(snapshot.provisional);
}
