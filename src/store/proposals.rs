//! Proposal rows and approvals live in the same catalog as dictionary CAS and audit.
use super::{dictionaries, Store};
use crate::dictionaries::stable_identifier;
use crate::error::{identifier, require};
use crate::proposals::{hash_bytes, hash_json};
use crate::{
    AppliedDictionaryProposal, CoreError, Dictionary, DictionaryProposal, DictionaryProposalAudit,
    DictionaryProposalStatus, DictionaryReviewApproval, MaterializedProposalEvidence,
    PrepareDictionaryProposal, ProposalEvidence, ProposalEvidenceRef, Result,
};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::BTreeSet;
use uuid::Uuid;

pub(super) fn initialize_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch("CREATE TABLE IF NOT EXISTS dictionary_proposals (
        id TEXT PRIMARY KEY, owner_profile_id TEXT NOT NULL, created_ms INTEGER NOT NULL,
        payload TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS dictionary_proposals_owner ON dictionary_proposals(owner_profile_id,created_ms);
        CREATE TABLE IF NOT EXISTS dictionary_proposal_approvals (
        proposal_id TEXT PRIMARY KEY REFERENCES dictionary_proposals(id) ON DELETE CASCADE,
        nonce_hash TEXT NOT NULL, expires_ms INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS dictionary_proposal_audit (
        proposal_id TEXT PRIMARY KEY REFERENCES dictionary_proposals(id) ON DELETE RESTRICT,
        owner_profile_id TEXT NOT NULL, payload TEXT NOT NULL);")?;
    Ok(())
}

fn read_proposal(connection: &Connection, owner: &str, id: &str) -> Result<DictionaryProposal> {
    stable_identifier(owner, "owner profile id")?;
    stable_identifier(id, "proposal id")?;
    let payload: Option<String> = connection
        .query_row(
            "SELECT payload FROM dictionary_proposals WHERE id=?1 AND owner_profile_id=?2",
            params![id, owner],
            |row| row.get(0),
        )
        .optional()?;
    serde_json::from_str(
        &payload.ok_or_else(|| {
            CoreError::Validation("proposal is unavailable in this profile".into())
        })?,
    )
    .map_err(Into::into)
}

fn write_proposal(connection: &Connection, proposal: &DictionaryProposal) -> Result<()> {
    connection.execute(
        "UPDATE dictionary_proposals SET payload=?1 WHERE id=?2 AND owner_profile_id=?3",
        params![
            serde_json::to_string(proposal)?,
            proposal.id,
            proposal.owner_profile_id
        ],
    )?;
    Ok(())
}

fn candidate(connection: &Connection, proposal: &DictionaryProposal) -> Result<Dictionary> {
    dictionaries::known_project(connection, &proposal.owner_profile_id)?;
    let mut dictionary =
        dictionaries::read_dictionary(connection, &proposal.selected_dictionary_id)?
            .ok_or_else(|| CoreError::Validation("selected dictionary no longer exists".into()))?;
    dictionaries::accessible_dictionary(&proposal.owner_profile_id, &dictionary)?;
    if dictionary.revision != proposal.expected_revision {
        return Err(CoreError::DictionaryRevisionConflict {
            dictionary_id: dictionary.id,
            expected: proposal.expected_revision,
            current: dictionary.revision,
        });
    }
    let mut ids = BTreeSet::new();
    for term in &proposal.terms {
        term.validate()?;
        require(ids.insert(&term.id), "proposal contains repeated term IDs")?;
        if let Some(existing) = dictionary.terms.iter_mut().find(|item| item.id == term.id) {
            let mut allowed = existing.clone();
            allowed.aliases = term.aliases.clone();
            require(allowed == *term, "existing terms may only gain aliases; canonical, metadata and priority are immutable")?;
            require(
                existing
                    .aliases
                    .iter()
                    .all(|alias| term.aliases.contains(alias)),
                "alias update must preserve every existing alias",
            )?;
            require(
                term.aliases.len() > existing.aliases.len(),
                "alias update must add at least one new alias",
            )?;
            *existing = term.clone();
        } else {
            dictionary.terms.push(term.clone());
        }
    }
    dictionary.validate()?;
    let preview = dictionaries::preview_import(
        connection,
        &proposal.owner_profile_id,
        &serde_json::to_string(&dictionary)?,
    )?;
    require(
        preview.can_import,
        &preview
            .errors
            .into_iter()
            .chain(preview.conflicts)
            .collect::<Vec<_>>()
            .join("; "),
    )?;
    Ok(dictionary)
}

fn validate_materialized(
    proposal: &DictionaryProposal,
    evidence: &MaterializedProposalEvidence,
) -> Result<()> {
    require(
        proposal.owner_profile_id == evidence.owner_profile_id
            && proposal.session_id == evidence.session_id
            && proposal.evidence == evidence.evidence,
        "proposal evidence is stale or belongs to another source profile",
    )?;
    for item in &proposal.evidence {
        require(
            hash_json(&(&item.pair, &item.media_refs))? == item.sha256,
            "immutable evidence hash does not match",
        )?;
    }
    Ok(())
}

impl Store {
    /// Holds the source database write reservation while validated evidence is used
    /// by a different target catalog, preventing concurrent source edits during apply.
    /// The callback must not start another transaction on this source store.
    pub fn with_validated_proposal_evidence<T>(
        &self,
        owner: &str,
        session: &str,
        references: &[ProposalEvidenceRef],
        action: impl FnOnce(&MaterializedProposalEvidence) -> Result<T>,
    ) -> Result<T> {
        let tx =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let evidence = self.materialize_proposal_evidence(owner, session, references)?;
        let result = action(&evidence)?;
        tx.commit()?;
        Ok(result)
    }
    /// Resolves actual original/current versions in the source store before crossing catalogs.
    /// Evidence remains full text and source/time/media references, without reading audio files.
    pub fn materialize_proposal_evidence(
        &self,
        owner_profile_id: &str,
        session_id: &str,
        references: &[ProposalEvidenceRef],
    ) -> Result<MaterializedProposalEvidence> {
        dictionaries::known_project(&self.connection, owner_profile_id)?;
        let local: Option<String> = self
            .connection
            .query_row(
                "SELECT id FROM dictionary_local_profile WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        require(
            local.as_deref() == Some(owner_profile_id),
            "evidence owner must be this source profile",
        )?;
        identifier(session_id, "session id")?;
        require(
            !references.is_empty() && references.len() <= 16,
            "select one to sixteen evidence pairs",
        )?;
        let meeting = self
            .get_meeting(session_id)?
            .ok_or_else(|| CoreError::Validation("source meeting does not exist".into()))?;
        let mut ids = BTreeSet::new();
        let mut evidence = Vec::new();
        let mut bytes = 0;
        for reference in references {
            identifier(&reference.segment_id, "segment id")?;
            require(
                ids.insert(&reference.segment_id),
                "evidence contains repeated segment IDs",
            )?;
            let pair = self
                .get_segment_evidence(session_id, &reference.segment_id)?
                .ok_or_else(|| {
                    CoreError::Validation(
                        "source segment does not exist in selected meeting".into(),
                    )
                })?;
            require(
                pair.original.revision == reference.original_revision
                    && pair.current.revision == reference.current_revision,
                "selected evidence versions are stale; reload comparison",
            )?;
            let media_refs = meeting
                .media
                .iter()
                .filter(|media| {
                    media.source_id == pair.current.source_id
                        && media.source_type == pair.current.source_type
                })
                .cloned()
                .collect::<Vec<_>>();
            bytes += serde_json::to_vec(&(&pair, &media_refs))?.len();
            require(bytes <= 262_144, "proposal evidence exceeds 256 KiB")?;
            let sha256 = hash_json(&(&pair, &media_refs))?;
            evidence.push(ProposalEvidence {
                pair,
                sha256,
                media_refs,
            });
        }
        self.pin_meeting_evidence(session_id)?;
        Ok(MaterializedProposalEvidence {
            owner_profile_id: owner_profile_id.into(),
            session_id: session_id.into(),
            evidence,
        })
    }

    /// Prepares a draft in the target catalog; this never mutates its dictionary.
    pub fn prepare_dictionary_proposal(
        &self,
        request: &PrepareDictionaryProposal,
        evidence: &MaterializedProposalEvidence,
    ) -> Result<DictionaryProposal> {
        stable_identifier(&request.selected_dictionary_id, "selected dictionary id")?;
        require(
            request.expected_revision > 0 && !request.terms.is_empty() && request.terms.len() <= 64,
            "proposal needs a positive expected revision and one to sixty-four terms",
        )?;
        require(
            request.session_id == evidence.session_id,
            "evidence session differs from request",
        )?;
        let refs = evidence
            .evidence
            .iter()
            .map(|item| ProposalEvidenceRef {
                segment_id: item.pair.segment_id.clone(),
                original_revision: item.pair.original.revision,
                current_revision: item.pair.current.revision,
            })
            .collect::<Vec<_>>();
        require(
            request.evidence_refs == refs,
            "request references differ from validated source versions",
        )?;
        let proposal = DictionaryProposal {
            id: format!("proposal:{}", Uuid::new_v4()),
            owner_profile_id: evidence.owner_profile_id.clone(),
            selected_dictionary_id: request.selected_dictionary_id.clone(),
            expected_revision: request.expected_revision,
            session_id: request.session_id.clone(),
            evidence: evidence.evidence.clone(),
            terms: request.terms.clone(),
            status: DictionaryProposalStatus::Draft,
            created_at_ms: Utc::now().timestamp_millis(),
            reviewed_at_ms: None,
            applied_revision: None,
        };
        let tx =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let count: usize =
            tx.query_row("SELECT COUNT(*) FROM dictionary_proposals", [], |row| {
                row.get(0)
            })?;
        require(
            count < 1024,
            "catalog proposal history reached 1024 entries",
        )?;
        candidate(&tx, &proposal)?;
        validate_materialized(&proposal, evidence)?;
        tx.execute("INSERT INTO dictionary_proposals(id,owner_profile_id,created_ms,payload) VALUES(?1,?2,?3,?4)", params![proposal.id, proposal.owner_profile_id, proposal.created_at_ms, serde_json::to_string(&proposal)?])?;
        tx.commit()?;
        Ok(proposal)
    }

    /// Loads one proposal only for its source profile.
    pub fn get_dictionary_proposal(&self, owner: &str, id: &str) -> Result<DictionaryProposal> {
        read_proposal(&self.connection, owner, id)
    }

    /// Lists a bounded recent page only for its source profile.
    pub fn list_dictionary_proposals(
        &self,
        owner: &str,
        limit: usize,
    ) -> Result<Vec<DictionaryProposal>> {
        stable_identifier(owner, "owner profile id")?;
        require(
            (1..=64).contains(&limit),
            "proposal list limit must be 1..64",
        )?;
        let mut statement = self.connection.prepare("SELECT payload FROM dictionary_proposals WHERE owner_profile_id=?1 ORDER BY created_ms DESC,id DESC LIMIT ?2")?;
        let rows =
            statement.query_map(params![owner, limit as i64], |row| row.get::<_, String>(0))?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    /// Mints a five-minute one-use approval after an explicit review action.
    /// Desktop exposes this only through its review button, never through the CLI.
    pub fn review_dictionary_proposal(
        &self,
        owner: &str,
        id: &str,
    ) -> Result<DictionaryReviewApproval> {
        let tx =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut proposal = read_proposal(&tx, owner, id)?;
        require(
            matches!(
                proposal.status,
                DictionaryProposalStatus::Draft | DictionaryProposalStatus::Reviewed
            ),
            "only a draft/reviewed proposal can be reviewed",
        )?;
        candidate(&tx, &proposal)?;
        let now = Utc::now().timestamp_millis();
        let approval = DictionaryReviewApproval {
            proposal_id: id.into(),
            nonce: Uuid::new_v4().to_string(),
            expires_at_ms: now + 300_000,
        };
        tx.execute("INSERT INTO dictionary_proposal_approvals(proposal_id,nonce_hash,expires_ms) VALUES(?1,?2,?3) ON CONFLICT(proposal_id) DO UPDATE SET nonce_hash=excluded.nonce_hash,expires_ms=excluded.expires_ms", params![id, hash_bytes(approval.nonce.as_bytes()), approval.expires_at_ms])?;
        proposal.status = DictionaryProposalStatus::Reviewed;
        proposal.reviewed_at_ms = Some(now);
        write_proposal(&tx, &proposal)?;
        tx.commit()?;
        Ok(approval)
    }

    /// Explicitly rejects a draft/reviewed proposal and invalidates every approval.
    pub fn reject_dictionary_proposal(&self, owner: &str, id: &str) -> Result<DictionaryProposal> {
        let tx =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut proposal = read_proposal(&tx, owner, id)?;
        require(
            matches!(
                proposal.status,
                DictionaryProposalStatus::Draft | DictionaryProposalStatus::Reviewed
            ),
            "terminal proposals cannot be rejected",
        )?;
        proposal.status = DictionaryProposalStatus::Rejected;
        tx.execute(
            "DELETE FROM dictionary_proposal_approvals WHERE proposal_id=?1",
            [id],
        )?;
        write_proposal(&tx, &proposal)?;
        tx.commit()?;
        Ok(proposal)
    }

    /// Applies exactly one reviewed proposal with fresh source evidence and target CAS.
    /// Approval consumption, dictionary CAS, terminal status and audit commit atomically.
    pub fn apply_dictionary_proposal(
        &self,
        owner: &str,
        id: &str,
        nonce: &str,
        fresh_evidence: &MaterializedProposalEvidence,
    ) -> Result<AppliedDictionaryProposal> {
        require(
            nonce.len() == 36 && Uuid::parse_str(nonce).is_ok(),
            "review approval is invalid",
        )?;
        let tx =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut proposal = read_proposal(&tx, owner, id)?;
        require(
            proposal.status == DictionaryProposalStatus::Reviewed,
            "proposal must be explicitly reviewed before apply",
        )?;
        validate_materialized(&proposal, fresh_evidence)?;
        let local: Option<String> = tx
            .query_row(
                "SELECT id FROM dictionary_local_profile WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if local.as_deref() == Some(owner) {
            let references = proposal
                .evidence
                .iter()
                .map(|item| ProposalEvidenceRef {
                    segment_id: item.pair.segment_id.clone(),
                    original_revision: item.pair.original.revision,
                    current_revision: item.pair.current.revision,
                })
                .collect::<Vec<_>>();
            let actual =
                self.materialize_proposal_evidence(owner, &proposal.session_id, &references)?;
            validate_materialized(&proposal, &actual)?;
        }
        let approval: Option<(String, i64)> = tx.query_row("SELECT nonce_hash,expires_ms FROM dictionary_proposal_approvals WHERE proposal_id=?1", [id], |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        let now = Utc::now().timestamp_millis();
        require(
            approval.is_some_and(|(hash, expires)| {
                hash == hash_bytes(nonce.as_bytes()) && expires > now
            }),
            "review approval expired, was consumed or does not match",
        )?;
        let before = dictionaries::read_dictionary(&tx, &proposal.selected_dictionary_id)?
            .ok_or_else(|| CoreError::Validation("selected dictionary no longer exists".into()))?;
        let prepared = candidate(&tx, &proposal)?;
        let dictionary = dictionaries::write_dictionary(
            &tx,
            &prepared,
            Some(proposal.expected_revision),
            false,
        )?;
        let audit = DictionaryProposalAudit {
            proposal_id: id.into(),
            owner_profile_id: owner.into(),
            dictionary_id: dictionary.id.clone(),
            before_revision: before.revision,
            after_revision: dictionary.revision,
            before_sha256: hash_json(&before)?,
            after_sha256: hash_json(&dictionary)?,
            evidence: proposal.evidence.clone(),
            applied_at_ms: now,
        };
        tx.execute("INSERT INTO dictionary_proposal_audit(proposal_id,owner_profile_id,payload) VALUES(?1,?2,?3)", params![id, owner, serde_json::to_string(&audit)?])?;
        tx.execute(
            "DELETE FROM dictionary_proposal_approvals WHERE proposal_id=?1",
            [id],
        )?;
        proposal.status = DictionaryProposalStatus::Applied;
        proposal.applied_revision = Some(dictionary.revision);
        write_proposal(&tx, &proposal)?;
        tx.commit()?;
        Ok(AppliedDictionaryProposal {
            proposal,
            dictionary,
            audit,
        })
    }

    /// Reads the committed before/after audit only for its source profile.
    pub fn get_dictionary_proposal_audit(
        &self,
        owner: &str,
        id: &str,
    ) -> Result<Option<DictionaryProposalAudit>> {
        stable_identifier(owner, "owner profile id")?;
        stable_identifier(id, "proposal id")?;
        let payload: Option<String> = self.connection.query_row("SELECT payload FROM dictionary_proposal_audit WHERE proposal_id=?1 AND owner_profile_id=?2", params![id, owner], |row| row.get(0)).optional()?;
        payload
            .map(|payload| serde_json::from_str(&payload).map_err(Into::into))
            .transpose()
    }
}
