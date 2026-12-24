//! Bounded meeting evidence and audio manifest types.
//!
//! The archive retains 100 meetings, 10,000 segments per meeting, 256 versions and
//! 256 KiB of version text per segment, and 16 MiB of version text per meeting.
//! Ordinary capacity rollover can evict only provider/legacy-only evidence without
//! audio, corrections, restorations or a proposal pin. Protected archives require
//! explicit deletion. Audio manifests are capped at two six-hour PCM channels.
use crate::error::{identifier, require};
use crate::{Result, SourceType};
use serde::{Deserialize, Serialize};

/// Provenance of an immutable transcript version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TranscriptVersionKind {
    /// Final text received from the recognition provider.
    ProviderFinal,
    /// Accepted user correction.
    ManualEdit,
    /// Accepted restoration to the immutable original.
    Restore,
    /// Original reconstructed from a legacy payload, with unknown receipt time.
    LegacyOriginal,
    /// Current legacy text whose edit time is unknown.
    LegacyCurrent,
}

/// Immutable text with its exact session, channel and temporal provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptVersion {
    /// Capture session ID.
    pub session_id: String,
    /// Stable transcript row ID.
    pub segment_id: String,
    /// Effective transcript revision; zero is reserved for reconstructed originals.
    pub revision: u64,
    /// Provider, user, restoration or explicit legacy provenance.
    pub kind: TranscriptVersionKind,
    /// Exact text at this revision.
    pub text: String,
    /// Receipt/edit Unix milliseconds; absent when legacy precision is unknown.
    pub recorded_at_ms: Option<i64>,
    /// Session-relative audio start.
    pub start_ms: u64,
    /// Session-relative audio end, when supplied.
    pub end_ms: Option<u64>,
    /// Independent audio channel type.
    pub source_type: SourceType,
    /// Device/channel identity.
    pub source_id: String,
}

/// Comparison between immutable original and current text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SegmentEvidence {
    /// Capture session ID.
    pub session_id: String,
    /// Stable transcript row ID.
    pub segment_id: String,
    /// First final ASR text, or explicitly reconstructed legacy original.
    pub original: TranscriptVersion,
    /// Latest accepted text version.
    pub current: TranscriptVersion,
    /// Whether the current text is a manual override.
    pub edited: bool,
    /// Number of retained immutable versions.
    pub version_count: u64,
}

/// Durable recording lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MediaState {
    /// Audio is being captured.
    Recording,
    /// The file was closed successfully.
    Finalized,
    /// Recovery detected an unfinished recording.
    Interrupted,
    /// Capture or persistence failed.
    Failed,
}

/// Known unavailable interval in the session audio timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaGap {
    /// Start of the unavailable interval.
    pub start_ms: u64,
    /// Exclusive end of the unavailable interval.
    pub end_ms: u64,
}

/// Safe relative audio file manifest; actual audio is owned by the desktop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingMedia {
    /// Capture session ID.
    pub session_id: String,
    /// Independent device/channel identity.
    pub source_id: String,
    /// Microphone or system audio.
    pub source_type: SourceType,
    /// UUID session directory and UUID WAV basename, separated by `/`.
    pub relative_path: String,
    /// Session-relative channel start time.
    pub start_ms: u64,
    /// PCM sample rate; fixed to 16000.
    pub sample_rate: u32,
    /// PCM channels; fixed to one.
    pub channels: u16,
    /// PCM bit depth; fixed to sixteen.
    pub bits_per_sample: u16,
    /// Number of persisted mono samples.
    pub sample_count: u64,
    /// Persisted sample duration in milliseconds.
    pub duration_ms: u64,
    /// Ordered, nonoverlapping missing intervals.
    pub gaps: Vec<MediaGap>,
    /// Capture lifecycle state.
    pub state: MediaState,
    /// Bounded diagnostic when capture fails or is interrupted.
    pub error: Option<String>,
}

impl MeetingMedia {
    /// Validates format, safe relative UUID paths and six-hour recording limits.
    pub fn validate(&self) -> Result<()> {
        identifier(&self.session_id, "session id")?;
        identifier(&self.source_id, "source id")?;
        let parts: Vec<_> = self.relative_path.split('/').collect();
        require(
            parts.len() == 2,
            "audio path must contain a UUID directory and WAV basename",
        )?;
        let session = uuid::Uuid::parse_str(parts[0])
            .map_err(|_| crate::CoreError::Validation("audio directory must be a UUID".into()))?;
        let name = parts[1].strip_suffix(".wav").ok_or_else(|| {
            crate::CoreError::Validation("audio basename must end in .wav".into())
        })?;
        let file = uuid::Uuid::parse_str(name)
            .map_err(|_| crate::CoreError::Validation("audio basename must be a UUID".into()))?;
        require(
            parts[0] == session.to_string()
                && name == file.to_string()
                && parts[0] == self.session_id,
            "audio UUID path must be canonical and match the session",
        )?;
        require(
            self.sample_rate == 16000 && self.channels == 1 && self.bits_per_sample == 16,
            "audio must be mono PCM16 at 16000 Hz",
        )?;
        require(
            self.start_ms <= 21_600_000
                && self.sample_count <= 345_600_000
                && self.duration_ms == self.sample_count / 16
                && self.start_ms.checked_add(self.duration_ms).is_some(),
            "audio duration must match samples within six hours",
        )?;
        require(self.gaps.len() <= 1024, "audio gap count exceeds 1024")?;
        let timeline_end = self
            .start_ms
            .checked_add(21_600_000)
            .ok_or_else(|| crate::CoreError::Validation("audio timeline end overflows".into()))?;
        let mut previous = self.start_ms;
        for gap in &self.gaps {
            require(
                gap.start_ms >= previous && gap.end_ms > gap.start_ms && gap.end_ms <= timeline_end,
                "audio gaps must be ordered within six hours",
            )?;
            previous = gap.end_ms;
        }
        require(
            self.error.as_ref().is_none_or(|value| value.len() <= 2048),
            "audio diagnostic exceeds 2048 bytes",
        )?;
        Ok(())
    }
}

/// Retained meeting metadata and its independent audio channels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingSummary {
    /// Capture session ID.
    pub session_id: String,
    /// UTC RFC3339 creation time.
    pub created_at: String,
    /// UTC Unix creation milliseconds.
    pub created_at_ms: i64,
    /// Number of retained transcript evidence rows.
    pub segment_count: u64,
    /// At most two independent audio channel manifests.
    pub media: Vec<MeetingMedia>,
    /// Independent name and durable naming lifecycle; absent legacy values remain idle.
    #[serde(default)]
    pub title: MeetingTitleMetadata,
}

/// Provenance of a meeting name, independent from its transcript revisions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MeetingTitleOrigin {
    /// No name has been accepted.
    #[default]
    None,
    /// A user supplied this name; automated responses cannot replace it.
    Manual,
    /// A configured agent supplied this name.
    Ai,
}

/// Durable naming state. Startup interruption never initiates another request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MeetingTitleStatus {
    /// No naming attempt has been made.
    #[default]
    Idle,
    /// One request is durably queued.
    Queued,
    /// The queued request was claimed by a worker.
    Running,
    /// A manual or agent name has been accepted.
    Completed,
    /// Naming failed; explicit user retry is required.
    Failed,
    /// Application shutdown interrupted a request; explicit retry is required.
    Interrupted,
    /// The meeting had no nonempty current transcript text.
    Skipped,
}

/// Persisted meeting name and its single current request token.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MeetingTitleMetadata {
    /// Accepted plain single-line title, at most 120 characters and 512 UTF-8 bytes.
    pub text: Option<String>,
    /// Origin of the accepted title.
    pub origin: MeetingTitleOrigin,
    /// Compare-and-swap name revision; queue and status changes do not increment it.
    pub revision: u64,
    /// Monotonic lifecycle revision; rejects out-of-order status snapshots in the UI.
    /// Every persisted metadata mutation increments it, independently from the name CAS.
    pub state_revision: u64,
    /// Durable naming lifecycle.
    pub status: MeetingTitleStatus,
    /// Bounded application-owned diagnostic; never raw model/process output.
    pub error: Option<String>,
    /// Frozen independent model selection for the latest naming attempt.
    pub model: Option<String>,
    /// Unique token for the one queued/running request, absent after completion.
    pub request_id: Option<String>,
    /// Successful recording completion time; legacy meetings remain unset until explicit naming.
    pub ended_at_ms: Option<i64>,
}

/// Frozen, text-only job context; contains no audio or snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingTitleJob {
    /// Capture session ID.
    pub session_id: String,
    /// Unique request token.
    pub request_id: String,
    /// Name revision expected when the result is committed.
    pub expected_title_revision: u64,
    /// Independent selected model, or configured agent default.
    pub model: Option<String>,
    /// At most 16 KiB of chronological representative current transcript text.
    pub context: String,
    /// Number of nonempty current transcript rows available at queue time.
    pub segment_count: u64,
    /// Number of representative rows included, at most 96.
    pub included_segment_count: u64,
    /// True when row sampling or text truncation omitted part of the meeting.
    pub truncated: bool,
}

/// Validates plain one-line meeting titles before any persistence.
pub fn validate_meeting_title(title: &str) -> Result<()> {
    require(
        !title.trim().is_empty()
            && title.len() <= 512
            && title.chars().count() <= 120
            && !title.chars().any(|character| {
                character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
            }),
        "meeting title must contain 1..120 characters and at most 512 bytes on one line",
    )
}

/// Bounded export containing metadata and one page of comparisons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingEvidenceExport {
    /// Meeting and media metadata.
    pub meeting: MeetingSummary,
    /// Comparison page in temporal/channel order.
    pub segments: Vec<SegmentEvidence>,
    /// Offset for the next page, if more evidence exists.
    pub next_offset: Option<usize>,
}
