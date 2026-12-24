//! Explicit, evidence-bound dictionary proposals. No automatic learning or apply.
use crate::{Dictionary, DictionaryTerm, MeetingMedia, SegmentEvidence};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A caller-selected immutable original/current comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProposalEvidenceRef {
    /// Actual transcript row identity in the selected session.
    pub segment_id: String,
    /// Original revision displayed during selection.
    pub original_revision: u64,
    /// Current revision displayed during selection.
    pub current_revision: u64,
}

/// Bounded additions or complete alias-update terms for exactly one dictionary.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PrepareDictionaryProposal {
    /// Explicit existing dictionary target.
    pub selected_dictionary_id: String,
    /// Exact revision displayed to the caller.
    pub expected_revision: u32,
    /// Source profile meeting containing every reference.
    pub session_id: String,
    /// One to sixteen actual version pairs.
    pub evidence_refs: Vec<ProposalEvidenceRef>,
    /// One to sixty-four additions or alias updates; never a replacement dictionary.
    pub terms: Vec<DictionaryTerm>,
}

/// Full immutable evidence copied from the source profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProposalEvidence {
    /// Exact original and current text with source, timing and version identities.
    pub pair: SegmentEvidence,
    /// SHA-256 of the canonical serialized comparison and media references.
    pub sha256: String,
    /// Matching channel manifests; no audio bytes are automatically accessed.
    pub media_refs: Vec<MeetingMedia>,
}

/// Source-validated evidence capability; callers cannot deserialize or construct it.
#[derive(Debug, Clone)]
pub struct MaterializedProposalEvidence {
    pub(crate) owner_profile_id: String,
    pub(crate) session_id: String,
    pub(crate) evidence: Vec<ProposalEvidence>,
}

/// Explicit proposal lifecycle; review itself never changes a dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DictionaryProposalStatus {
    /// Prepared candidate awaiting explicit UI review.
    Draft,
    /// Reviewed candidate with a short-lived approval.
    Reviewed,
    /// Applied in an atomic catalog transaction.
    Applied,
    /// Explicitly discarded candidate.
    Rejected,
}

/// Persisted evidence and candidate scoped to its source profile and target catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryProposal {
    /// Generated safe proposal identity.
    pub id: String,
    /// Source profile; shared-catalog listing/apply is restricted to this identity.
    pub owner_profile_id: String,
    /// Single explicit target dictionary.
    pub selected_dictionary_id: String,
    /// Expected target revision frozen at creation.
    pub expected_revision: u32,
    /// Source meeting identity.
    pub session_id: String,
    /// Immutable, cryptographically hashed full evidence.
    pub evidence: Vec<ProposalEvidence>,
    /// Proposed additions or complete alias-update terms.
    pub terms: Vec<DictionaryTerm>,
    /// Current explicit lifecycle state.
    pub status: DictionaryProposalStatus,
    /// Creation Unix milliseconds.
    pub created_at_ms: i64,
    /// Last explicit review Unix milliseconds.
    pub reviewed_at_ms: Option<i64>,
    /// Resulting target revision, populated only after commit.
    pub applied_revision: Option<u32>,
}

/// One-use UI review approval; not a persistent authentication secret.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryReviewApproval {
    /// Proposal whose exact content was reviewed.
    pub proposal_id: String,
    /// Random token shown only to the explicit reviewing UI.
    pub nonce: String,
    /// Five-minute expiration Unix milliseconds.
    pub expires_at_ms: i64,
}

/// Auditable atomic dictionary change and immutable evidence provenance.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DictionaryProposalAudit {
    /// Applied proposal identity.
    pub proposal_id: String,
    /// Source profile authorizing this change.
    pub owner_profile_id: String,
    /// Explicit dictionary identity.
    pub dictionary_id: String,
    /// Revision before apply.
    pub before_revision: u32,
    /// Revision after apply.
    pub after_revision: u32,
    /// SHA-256 of full dictionary JSON before apply.
    pub before_sha256: String,
    /// SHA-256 of full dictionary JSON after apply.
    pub after_sha256: String,
    /// Immutable full evidence including source version/media references and hashes.
    pub evidence: Vec<ProposalEvidence>,
    /// Commit Unix milliseconds.
    pub applied_at_ms: i64,
}

/// Successful atomic dictionary-and-audit transaction.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedDictionaryProposal {
    /// Terminal applied proposal.
    pub proposal: DictionaryProposal,
    /// Newly versioned dictionary.
    pub dictionary: Dictionary,
    /// Evidence-bound before/after audit record.
    pub audit: DictionaryProposalAudit,
}

pub(crate) fn hash_json(value: &impl Serialize) -> crate::Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(value)?)))
}

pub(crate) fn hash_bytes(value: &[u8]) -> String {
    format!("{:x}", Sha256::digest(value))
}
