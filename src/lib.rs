//! Independent, device-free core for SideCue.
//!
//! Hypotheses retain stable identities, snapshots copy selected data, and only
//! final transcript segments are written to SQLite. Meeting evidence and safe audio
//! manifests are archived separately; audio files and credentials are desktop-owned.
//!
//! ```
//! use sidecue_core::{Settings, Store};
//! # fn main() -> sidecue_core::Result<()> {
//! let store = Store::in_memory()?;
//! let settings = Settings::default();
//! store.save_settings(&settings)?;
//! assert_eq!(store.get_settings()?, settings);
//! # Ok(())
//! # }
//! ```
#![deny(missing_docs)]

mod actions;
mod chats;
mod dictionaries;
mod error;
mod meetings;
mod model;
mod proposals;
mod store;
mod training;
mod training_prompts;
mod transcript;

pub use actions::{default_actions, render_prompt};
pub use chats::{
    derive_chat_title, render_chat_prompt, ChatAppearance, ChatMessage, ChatMessageStatus,
    ChatRole, ChatSummary, ChatThread,
};
pub use dictionaries::{
    assemble_dictionary_config, default_dictionaries, Dictionary, DictionaryImportPreview,
    DictionaryProject, DictionaryRevision, DictionaryScope, DictionaryTerm,
    EffectiveDictionaryConfig, EffectiveDictionaryTerm, OmittedDictionaryTerm, TermOrigin,
};
pub use error::{CoreError, Result};
pub use meetings::{
    validate_meeting_title, MediaGap, MediaState, MeetingEvidenceExport, MeetingMedia,
    MeetingSummary, MeetingTitleJob, MeetingTitleMetadata, MeetingTitleOrigin, MeetingTitleStatus,
    SegmentEvidence, TranscriptVersion, TranscriptVersionKind,
};
pub use model::{
    validate_model_identifier, AgentAction, SelectionSnapshot, SessionAsrConfig, SessionInfo,
    Settings, SourceType, Theme, TranscriptAppearance, TranscriptFontFamily, TranscriptSegment,
    TranscriptState,
};
pub use proposals::{
    AppliedDictionaryProposal, DictionaryProposal, DictionaryProposalAudit,
    DictionaryProposalStatus, DictionaryReviewApproval, MaterializedProposalEvidence,
    PrepareDictionaryProposal, ProposalEvidence, ProposalEvidenceRef,
};
pub use store::Store;
pub use training::{
    CreateTrainingItem, QuarantinedTrainingItem, TrainingDictionaryRef, TrainingItem,
    TrainingItemKind, TrainingItemSource, TrainingQuality, TrainingTake, TrainingTakeState,
};
pub use training_prompts::{
    generate_training_alias_prompts, generate_training_prompts, generate_training_term_prompts,
    GeneratedTrainingPrompt, TRAINING_PROMPT_GENERATOR_VERSION,
};
pub use transcript::{
    HypothesisKind, PreparedTranscriptPatch, RemovedCarry, TranscriptAggregator,
    TranscriptHypothesis, TranscriptMutation, TranscriptPatch, TranscriptScope,
};
