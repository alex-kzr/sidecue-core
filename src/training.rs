//! Independent dictionary-derived reading prompts and explicitly accepted speech takes.
use crate::error::{identifier, require};
use crate::Result;
use serde::{Deserialize, Serialize};

pub(crate) const MAX_TRAINING_ITEMS: usize = 500;
pub(crate) const MAX_TRAINING_TAKES: usize = 10;
pub(crate) const MAX_TRAINING_TEXT_BYTES: usize = 16_384;
pub(crate) const MAX_TRAINING_STORAGE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_TRAINING_SAMPLES: u64 = 20 * 16_000;

/// Frozen term provenance. Dictionary changes/deletion do not rewrite saved prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrainingDictionaryRef {
    /// Source dictionary identity.
    pub dictionary_id: String,
    /// Dictionary name when the prompt was prepared.
    pub name: String,
    /// Source content revision.
    pub revision: u32,
    /// Stable source term identity.
    pub term_id: String,
    /// Canonical spelling at preparation time.
    pub canonical: String,
    /// Every source pronunciation/spelling alias, frozen separately from the canonical.
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Particular alternative spelling covered by this prompt, when applicable.
    pub alias: Option<String>,
}

/// How a local draft was prepared; no model call is implied by this metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrainingItemSource {
    /// Human-authored contextual scenes curated for the selected dictionaries.
    DictionaryCurated,
    /// Explicit broad term coverage with a documented reusable sentence pattern.
    DictionaryTermTemplate,
    /// A manually prepared reading prompt.
    Manual,
}

/// Reading prompt length category, independent from transcript truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrainingItemKind {
    /// Short phrase or small group of sentences.
    Short,
    /// Longer contextual passage.
    Long,
}

/// Validated input for an atomic, idempotent prompt creation batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTrainingItem {
    /// Canonical UUID; deterministic generator IDs allow safe creation retries.
    pub id: String,
    /// Exact authored text for reading, not a confirmed speech transcript.
    pub text: String,
    /// Frozen dictionary provenance, materialized by the caller from the catalog.
    pub dictionary_refs: Vec<TrainingDictionaryRef>,
    /// Intended reading repetition, from 1 through 100.
    pub repetition: u32,
    /// Authorship/source classification.
    pub source: TrainingItemSource,
    /// Positive generation recipe version; absent for a manual draft.
    pub generator_version: Option<u32>,
    /// Short or long reading passage.
    pub kind: TrainingItemKind,
}

/// Dataset-only capture state; no meeting or conversation is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrainingTakeState {
    /// A dataset microphone capture owns this take.
    Recording,
    /// A complete, hashed mono PCM16 WAV has been persisted.
    Ready,
    /// Capture ended unsuccessfully.
    Failed,
    /// Startup found a take whose capture did not complete.
    Interrupted,
}

/// Measured audio diagnostics, not an automatic acceptance or linguistic-quality claim.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrainingQuality {
    /// Peak absolute amplitude normalized to 0..1.
    pub peak: f64,
    /// Root mean square amplitude normalized to 0..1.
    pub rms: f64,
    /// Persisted samples at the clipping threshold.
    pub clipped_samples: u64,
    /// Persisted samples below the measurement's silence threshold.
    pub silence_samples: u64,
    /// Input samples lost before persistence.
    pub dropped_samples: u64,
}

/// One independent WAV take and its explicit transcript confirmation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrainingTake {
    /// Canonical UUID identifying the take.
    pub id: String,
    /// Owning training item UUID.
    pub item_id: String,
    /// Microphone identity or explicitly synthetic fixture source.
    pub source_id: String,
    /// Exact reading script frozen when capture began.
    pub captured_text: String,
    /// Item's user revision at capture start.
    pub text_revision: u64,
    /// Candidate/confirmed transcript; initially the unconfirmed reading script.
    pub transcript: String,
    /// True only after the user explicitly accepts this take and transcript.
    pub transcript_confirmed: bool,
    /// Explicit acceptance order; absent on old rows, where only the selected pointer was accepted.
    #[serde(default)]
    pub accepted_at_revision: Option<u64>,
    /// Recoverable take trash. Older stored JSON defaults to an active take.
    #[serde(default)]
    pub trashed: bool,
    /// Dataset WAV rate, fixed at 16000 Hz.
    pub sample_rate: u32,
    /// Dataset WAV channels, fixed at one.
    pub channels: u16,
    /// Dataset PCM depth, fixed at sixteen.
    pub bits_per_sample: u16,
    /// Number of persisted mono samples.
    pub sample_count: u64,
    /// Duration derived from samples, in milliseconds.
    pub duration_ms: u64,
    /// Independent capture lifecycle.
    pub state: TrainingTakeState,
    /// Bounded application-owned error, without raw process output.
    pub error: Option<String>,
    /// Owned relative path `item-UUID/take-UUID.wav`, within the dataset audio root.
    pub relative_path: String,
    /// Lowercase SHA256 of the finalized complete WAV, absent before completion.
    pub sha256: Option<String>,
    /// Measured diagnostics, absent before completion.
    pub quality: Option<TrainingQuality>,
    /// RFC3339 capture creation time.
    pub created_at: String,
    /// RFC3339 last durable update time.
    pub updated_at: String,
}

/// A persistent reading draft with recoverable takes and a legacy last accepted pointer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrainingItem {
    /// Canonical UUID identifying the prompt.
    pub id: String,
    /// Current exact reading script.
    pub text: String,
    /// Initial immutable authored script, independent from any speech transcript.
    pub original_text: String,
    /// User-edit CAS revision; capture status changes do not increment it.
    pub revision: u64,
    /// Monotonic lifecycle clock for asynchronous UI snapshots.
    pub state_revision: u64,
    /// Immutable term origins frozen when the prompt was prepared.
    pub dictionary_refs: Vec<TrainingDictionaryRef>,
    /// Intended reading repetition number.
    pub repetition: u32,
    /// Authorship/source classification.
    pub source: TrainingItemSource,
    /// Frozen generation recipe version.
    pub generator_version: Option<u32>,
    /// Reading passage category.
    pub kind: TrainingItemKind,
    /// Soft deletion; audio/takes remain available for explicit restoration.
    pub trashed: bool,
    /// Independent captures, at most ten.
    pub takes: Vec<TrainingTake>,
    /// Last accepted take for old clients and acceptance fallback for legacy rows.
    pub accepted_take_id: Option<String>,
    /// RFC3339 creation time.
    pub created_at: String,
    /// RFC3339 last durable item mutation time.
    pub updated_at: String,
}

/// Snapshot of a removed reading card and every linked take, kept for restoration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuarantinedTrainingItem {
    /// Canonical UUID of this quarantine operation.
    pub quarantine_id: String,
    /// Exact original card with all linked takes and frozen dictionary references.
    pub item: TrainingItem,
    /// RFC3339 time when metadata was archived.
    pub created_at: String,
    /// Digest of exact card metadata and all WAV identities, sizes and hashes at removal.
    pub manifest_token: String,
    /// Number of WAVs physically present at removal, including unfinished takes.
    pub audio_file_count: usize,
    /// Total WAV bytes physically present at removal.
    pub total_bytes: u64,
}

pub(crate) fn training_uuid(value: &str) -> Result<()> {
    let parsed = uuid::Uuid::parse_str(value)
        .map_err(|_| crate::CoreError::Validation("training identity must be a UUID".into()))?;
    require(
        parsed.to_string() == value,
        "training identity must be a canonical UUID",
    )
}

pub(crate) fn training_text(text: &str) -> Result<()> {
    require(
        !text.trim().is_empty()
            && text.len() <= MAX_TRAINING_TEXT_BYTES
            && !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
        "training text must contain 1..16384 UTF-8 bytes without unsupported controls",
    )
}

impl CreateTrainingItem {
    /// Validates identity, exact reading text and bounded frozen source metadata.
    pub fn validate(&self) -> Result<()> {
        training_uuid(&self.id)?;
        training_text(&self.text)?;
        require(
            (1..=100).contains(&self.repetition),
            "training repetition must be 1..100",
        )?;
        require(
            (1..=64).contains(&self.dictionary_refs.len()),
            "training prompt must have 1..64 source references",
        )?;
        require(
            self.generator_version.is_none_or(|v| v > 0)
                && (self.source == TrainingItemSource::Manual || self.generator_version.is_some()),
            "generated training prompts require a positive recipe version",
        )?;
        for origin in &self.dictionary_refs {
            identifier(&origin.dictionary_id, "dictionary id")?;
            identifier(&origin.term_id, "term id")?;
            identifier(&origin.name, "dictionary name")?;
            identifier(&origin.canonical, "canonical term")?;
            require(
                origin.revision > 0,
                "training source revision must be positive",
            )?;
            require(
                origin.aliases.len() <= 32,
                "training term supports at most 32 aliases",
            )?;
            for alias in &origin.aliases {
                identifier(alias, "term pronunciation alias")?;
            }
            if let Some(alias) = &origin.alias {
                identifier(alias, "term alias")?;
                require(
                    origin.aliases.contains(alias),
                    "chosen training alias must match frozen source aliases",
                )?;
            }
        }
        Ok(())
    }
}

impl TrainingQuality {
    /// Validates finite normalized measurements and bounded sample accounting.
    pub fn validate(&self, sample_count: u64) -> Result<()> {
        require(
            self.peak.is_finite()
                && (0.0..=1.0).contains(&self.peak)
                && self.rms.is_finite()
                && (0.0..=1.0).contains(&self.rms)
                && self.rms <= self.peak
                && self.clipped_samples <= sample_count
                && self.silence_samples <= sample_count
                && self.dropped_samples <= MAX_TRAINING_SAMPLES,
            "invalid training audio measurements",
        )
    }
}
