#![expect(
    clippy::unwrap_used,
    reason = "Local synthetic fixture assertions fail immediately"
)]
use sidecue_core::{
    Dictionary, DictionaryProposalStatus, DictionaryScope, DictionaryTerm,
    PrepareDictionaryProposal, ProposalEvidenceRef, SourceType, Store, TranscriptAggregator,
    TranscriptHypothesis, TranscriptSegment, TranscriptState,
};

fn term(id: &str, canonical: &str) -> DictionaryTerm {
    DictionaryTerm {
        id: id.into(),
        canonical: canonical.into(),
        aliases: vec![],
        description: None,
        enabled: true,
        priority: 0,
    }
}
fn dictionary(id: &str) -> Dictionary {
    Dictionary {
        schema_version: "1".into(),
        id: id.into(),
        name: "Fixture dictionary".into(),
        description: None,
        scope: DictionaryScope::Common,
        project_id: None,
        revision: 1,
        terms: vec![term("fixture:existing", "Existing")],
    }
}
fn source() -> (Store, String, TranscriptSegment) {
    let store = Store::in_memory().unwrap();
    let profile = store.dictionary_profile("Synthetic source").unwrap();
    let mut aggregator = TranscriptAggregator::default();
    let row = aggregator
        .apply(TranscriptHypothesis {
            kind: sidecue_core::HypothesisKind::Provider,
            session_id: "fixture-meeting".into(),
            source_id: "fixture-mic".into(),
            source_type: SourceType::Microphone,
            epoch: 0,
            start_ms: 1000,
            end_ms: Some(2000),
            text: "raw recognition".into(),
            state: TranscriptState::Final,
            confidence: None,
            language: Some("ru".into()),
        })
        .unwrap()
        .unwrap();
    store.save_final(&row).unwrap();
    store
        .edit_final_segment(
            &row.session_id,
            &row.id,
            row.revision,
            "corrected terminology",
        )
        .unwrap();
    (store, profile.id, row)
}
fn build_request(source: &Store, row: &TranscriptSegment) -> PrepareDictionaryProposal {
    let pair = source
        .get_segment_evidence(&row.session_id, &row.id)
        .unwrap()
        .unwrap();
    PrepareDictionaryProposal {
        selected_dictionary_id: "fixture:target".into(),
        expected_revision: 1,
        session_id: row.session_id.clone(),
        evidence_refs: vec![ProposalEvidenceRef {
            segment_id: row.id.clone(),
            original_revision: pair.original.revision,
            current_revision: pair.current.revision,
        }],
        terms: vec![term("fixture:new", "Terminology")],
    }
}
fn setup() -> (Store, String, TranscriptSegment, PrepareDictionaryProposal) {
    let (store, owner, row) = source();
    store
        .save_dictionary(&owner, &dictionary("fixture:target"), None)
        .unwrap();
    let request = build_request(&store, &row);
    (store, owner, row, request)
}

#[test]
fn draft_review_and_apply_are_separate_and_nonce_is_one_use() {
    let (store, owner, _, request) = setup();
    let evidence = store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    let proposal = store
        .prepare_dictionary_proposal(&request, &evidence)
        .unwrap();
    assert_eq!(proposal.status, DictionaryProposalStatus::Draft);
    assert_eq!(
        store
            .get_dictionary(&owner, &request.selected_dictionary_id)
            .unwrap()
            .unwrap()
            .terms
            .len(),
        1
    );
    assert!(store
        .apply_dictionary_proposal(
            &owner,
            &proposal.id,
            &uuid::Uuid::new_v4().to_string(),
            &evidence
        )
        .is_err());
    let approval = store
        .review_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    assert_eq!(
        store
            .get_dictionary(&owner, &request.selected_dictionary_id)
            .unwrap()
            .unwrap()
            .revision,
        1
    );
    let applied = store
        .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
        .unwrap();
    assert_eq!(applied.dictionary.revision, 2);
    assert_eq!(applied.dictionary.terms.len(), 2);
    assert_ne!(applied.audit.before_sha256, applied.audit.after_sha256);
    assert_eq!(
        applied.audit.evidence[0].pair.original.text,
        "raw recognition"
    );
    assert_eq!(
        applied.audit.evidence[0].pair.current.text,
        "corrected terminology"
    );
    assert_eq!(applied.audit.evidence[0].sha256.len(), 64);
    assert!(applied.audit.evidence[0].media_refs.is_empty());
    assert!(store
        .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
        .is_err());
    assert!(store
        .get_dictionary_proposal_audit(&owner, &proposal.id)
        .unwrap()
        .is_some());
}

#[test]
fn stale_cas_does_not_consume_approval_or_create_audit() {
    let (store, owner, _, request) = setup();
    let evidence = store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    let proposal = store
        .prepare_dictionary_proposal(&request, &evidence)
        .unwrap();
    let approval = store
        .review_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    let mut changed = store
        .get_dictionary(&owner, &request.selected_dictionary_id)
        .unwrap()
        .unwrap();
    changed.name = "Concurrent edit".into();
    store.save_dictionary(&owner, &changed, Some(1)).unwrap();
    assert!(store
        .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
        .is_err());
    assert!(store
        .get_dictionary_proposal_audit(&owner, &proposal.id)
        .unwrap()
        .is_none());
    assert_eq!(
        store
            .get_dictionary_proposal(&owner, &proposal.id)
            .unwrap()
            .status,
        DictionaryProposalStatus::Reviewed
    );
    assert_eq!(
        store
            .get_dictionary(&owner, &request.selected_dictionary_id)
            .unwrap()
            .unwrap()
            .terms
            .len(),
        1
    );
}

#[test]
fn rejection_and_re_review_invalidate_previous_nonces() {
    let (store, owner, _, request) = setup();
    let evidence = store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    let proposal = store
        .prepare_dictionary_proposal(&request, &evidence)
        .unwrap();
    let previous = store
        .review_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    let replacement = store
        .review_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    assert!(store
        .apply_dictionary_proposal(&owner, &proposal.id, &previous.nonce, &evidence)
        .is_err());
    store
        .reject_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    assert!(store
        .apply_dictionary_proposal(&owner, &proposal.id, &replacement.nonce, &evidence)
        .is_err());
    assert!(store
        .review_dictionary_proposal(&owner, &proposal.id)
        .is_err());
}

#[test]
fn actual_session_and_version_binding_rejects_stale_or_invented_evidence() {
    let (store, owner, row, request) = setup();
    let mut invented = request.evidence_refs.clone();
    invented[0].original_revision += 99;
    assert!(store
        .materialize_proposal_evidence(&owner, &request.session_id, &invented)
        .is_err());
    assert!(store
        .materialize_proposal_evidence(&owner, "another-session", &request.evidence_refs)
        .is_err());
    let evidence = store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    let proposal = store
        .prepare_dictionary_proposal(&request, &evidence)
        .unwrap();
    let approval = store
        .review_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    let pair = store
        .get_segment_evidence(&row.session_id, &row.id)
        .unwrap()
        .unwrap();
    store
        .edit_final_segment(
            &row.session_id,
            &row.id,
            pair.current.revision,
            "another correction",
        )
        .unwrap();
    assert!(store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .is_err());
    assert!(store
        .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
        .is_err());
    let fresh = build_request(&store, &row);
    let changed = store
        .materialize_proposal_evidence(&owner, &fresh.session_id, &fresh.evidence_refs)
        .unwrap();
    assert!(store
        .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &changed)
        .is_err());
}

#[test]
fn conflicting_cross_dictionary_definitions_are_rejected() {
    let (store, owner, _, request) = setup();
    let mut other = dictionary("fixture:connected");
    other.terms = vec![term("fixture:new", "Different definition")];
    store.save_dictionary(&owner, &other, None).unwrap();
    store.set_dictionary_bindings(&owner, &[other.id]).unwrap();
    let evidence = store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    assert!(store
        .prepare_dictionary_proposal(&request, &evidence)
        .is_err());
}

#[test]
fn audit_failure_rolls_back_dictionary_cas_and_nonce_consumption_and_expiration_is_enforced() {
    let (source, owner, row) = source();
    let directory =
        std::env::temp_dir().join(format!("sidecue-proposal-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("fixture.sqlite");
    {
        let target = Store::open(&path).unwrap();
        target
            .register_dictionary_project(&owner, "Synthetic source")
            .unwrap();
        target
            .save_dictionary(&owner, &dictionary("fixture:target"), None)
            .unwrap();
        let request = build_request(&source, &row);
        let evidence = source
            .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
            .unwrap();
        let proposal = target
            .prepare_dictionary_proposal(&request, &evidence)
            .unwrap();
        let approval = target
            .review_dictionary_proposal(&owner, &proposal.id)
            .unwrap();
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TRIGGER fixture_fail_audit BEFORE INSERT ON dictionary_proposal_audit BEGIN SELECT RAISE(ABORT,'fixture audit failure'); END;").unwrap();
        assert!(target
            .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
            .is_err());
        assert_eq!(
            target
                .get_dictionary(&owner, "fixture:target")
                .unwrap()
                .unwrap()
                .revision,
            1
        );
        assert!(target
            .get_dictionary_proposal_audit(&owner, &proposal.id)
            .unwrap()
            .is_none());
        assert_eq!(
            connection
                .query_row(
                    "SELECT COUNT(*) FROM dictionary_proposal_approvals WHERE proposal_id=?1",
                    [&proposal.id],
                    |row| row.get::<_, usize>(0)
                )
                .unwrap(),
            1
        );
        connection
            .execute_batch("DROP TRIGGER fixture_fail_audit;")
            .unwrap();
        connection
            .execute(
                "UPDATE dictionary_proposal_approvals SET expires_ms=0 WHERE proposal_id=?1",
                [&proposal.id],
            )
            .unwrap();
        assert!(target
            .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
            .is_err());
        let approval = target
            .review_dictionary_proposal(&owner, &proposal.id)
            .unwrap();
        let applied = source
            .with_validated_proposal_evidence(
                &owner,
                &request.session_id,
                &request.evidence_refs,
                |evidence| {
                    target.apply_dictionary_proposal(
                        &owner,
                        &proposal.id,
                        &approval.nonce,
                        evidence,
                    )
                },
            )
            .unwrap();
        assert_eq!(applied.dictionary.revision, 2);
    }
    // Only task-created files in the resolved temporary directory are removed.
    for name in ["fixture.sqlite", "fixture.sqlite-wal", "fixture.sqlite-shm"] {
        let path = directory.join(name);
        if path.is_file() {
            std::fs::remove_file(path).unwrap();
        }
    }
    std::fs::remove_dir(directory).unwrap();
}

#[test]
fn explicit_targets_scope_ids_and_additive_terms_are_validated() {
    let (store, owner, _, request) = setup();
    let evidence = store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    for invalid_id in ["../escape", "unknown:target"] {
        let mut invalid = request.clone();
        invalid.selected_dictionary_id = invalid_id.into();
        assert!(store
            .prepare_dictionary_proposal(&invalid, &evidence)
            .is_err());
    }
    let other = store.dictionary_profile("Synthetic source").unwrap();
    let mut private = dictionary("fixture:private");
    let foreign = "profile:11111111-1111-4111-8111-111111111111";
    store
        .register_dictionary_project(foreign, "Foreign profile")
        .unwrap();
    private.scope = DictionaryScope::Project;
    private.project_id = Some(foreign.into());
    store.save_dictionary(foreign, &private, None).unwrap();
    let mut invalid = request.clone();
    invalid.selected_dictionary_id = private.id;
    assert!(store
        .prepare_dictionary_proposal(&invalid, &evidence)
        .is_err());
    invalid = request.clone();
    invalid.terms = vec![term("fixture:existing", "Replaced canonical")];
    assert!(store
        .prepare_dictionary_proposal(&invalid, &evidence)
        .is_err());
    invalid = request.clone();
    invalid.terms.push(invalid.terms[0].clone());
    assert!(store
        .prepare_dictionary_proposal(&invalid, &evidence)
        .is_err());
    assert_eq!(owner, other.id);
}

#[test]
fn whole_alias_update_preserves_existing_aliases_and_dictionary_order() {
    let (store, owner, _, mut request) = setup();
    let mut target = store
        .get_dictionary(&owner, "fixture:target")
        .unwrap()
        .unwrap();
    target.terms[0].aliases = vec!["Old alias".into()];
    let target = store.save_dictionary(&owner, &target, Some(1)).unwrap();
    request.expected_revision = 2;
    request.terms = vec![target.terms[0].clone()];
    request.terms[0].aliases = vec!["New alias".into()];
    let evidence = store
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    assert!(store
        .prepare_dictionary_proposal(&request, &evidence)
        .is_err());
    request.terms[0].aliases.insert(0, "Old alias".into());
    let proposal = store
        .prepare_dictionary_proposal(&request, &evidence)
        .unwrap();
    let approval = store
        .review_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    let applied = store
        .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
        .unwrap();
    assert_eq!(applied.dictionary.terms.len(), 1);
    assert_eq!(
        applied.dictionary.terms[0].aliases,
        vec!["Old alias", "New alias"]
    );
}

#[test]
fn shared_catalog_keeps_atomic_proposal_audit_and_restricts_source_owner() {
    let (source, owner, row) = source();
    let target = Store::in_memory().unwrap();
    let other = target.dictionary_profile("Other profile").unwrap();
    target
        .register_dictionary_project(&owner, "Synthetic source")
        .unwrap();
    target
        .save_dictionary(&owner, &dictionary("fixture:target"), None)
        .unwrap();
    let request = build_request(&source, &row);
    let evidence = source
        .materialize_proposal_evidence(&owner, &request.session_id, &request.evidence_refs)
        .unwrap();
    let proposal = target
        .prepare_dictionary_proposal(&request, &evidence)
        .unwrap();
    assert!(source
        .get_dictionary_proposal(&owner, &proposal.id)
        .is_err());
    assert!(target
        .list_dictionary_proposals(&other.id, 64)
        .unwrap()
        .is_empty());
    assert!(target
        .get_dictionary_proposal(&other.id, &proposal.id)
        .is_err());
    assert!(target
        .review_dictionary_proposal(&other.id, &proposal.id)
        .is_err());
    let approval = target
        .review_dictionary_proposal(&owner, &proposal.id)
        .unwrap();
    assert!(target
        .apply_dictionary_proposal(&other.id, &proposal.id, &approval.nonce, &evidence)
        .is_err());
    let applied = target
        .apply_dictionary_proposal(&owner, &proposal.id, &approval.nonce, &evidence)
        .unwrap();
    assert_eq!(applied.dictionary.revision, 2);
    assert!(target
        .get_dictionary_proposal_audit(&owner, &proposal.id)
        .unwrap()
        .is_some());
    assert!(source
        .get_dictionary_proposal_audit(&owner, &proposal.id)
        .unwrap()
        .is_none());
}
