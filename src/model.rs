use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{identifier, require};
use crate::{CoreError, Result};

pub(crate) const MAX_TEXT_BYTES: usize = 65_536;
pub(crate) const MAX_CONTEXT_SECONDS: u32 = 120;
pub(crate) const MAX_SEGMENTS: usize = 10_000;
pub(crate) const MAX_SNAPSHOTS: usize = 500;
pub(crate) const MAX_SELECTION_SEGMENTS: usize = 256;
pub(crate) const MAX_TIME_MS: u64 = 30 * 24 * 60 * 60 * 1_000;

/// Independent capture channel; never merged before recognition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceType {
    /// Microphone capture.
    Microphone,
    /// System loopback capture.
    System,
}

/// Recognition certainty; heuristic stability is distinct from provider finality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TranscriptState {
    /// Current revisable hypothesis.
    Partial,
    /// Entire current hypothesis repeated across consecutive updates.
    Stable,
    /// Provider committed this segment.
    Final,
}

/// Transcript row serialized over the desktop IPC boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptSegment {
    /// Stable row ID.
    pub id: String,
    /// Capture session ID.
    pub session_id: String,
    /// Device/channel ID.
    pub source_id: String,
    /// Microphone or system channel.
    pub source_type: SourceType,
    /// Session-relative audio start time.
    pub start_ms: u64,
    /// Session-relative audio end time when known.
    pub end_ms: Option<u64>,
    /// Effective text: current provider text or the user's manual correction.
    pub text: String,
    /// Raw provider text captured when first manually corrected; legacy `None` means `text`.
    #[serde(default)]
    pub original_text: Option<String>,
    /// Whether effective `text` is a manual override protected from provider updates.
    #[serde(default)]
    pub edited: bool,
    /// Current certainty.
    pub state: TranscriptState,
    /// Increasing revision, starting at one.
    pub revision: u64,
    /// Provider confidence when supplied.
    pub confidence: Option<f32>,
    /// Provider language when supplied.
    pub language: Option<String>,
    /// Matching words from consecutive hypotheses; the remainder may change.
    #[serde(default)]
    pub stable_prefix: String,
}

impl TranscriptSegment {
    /// Checks IPC bounds and timestamp/confidence invariants.
    pub fn validate(&self) -> Result<()> {
        identifier(&self.id, "segment id")?;
        identifier(&self.session_id, "session id")?;
        identifier(&self.source_id, "source id")?;
        require(
            self.revision > 0 && self.revision <= i64::MAX as u64,
            "revision must be positive and fit SQLite",
        )?;
        require(
            self.text.len() <= MAX_TEXT_BYTES,
            "segment text exceeds 64 KiB",
        )?;
        if let Some(original) = &self.original_text {
            require(
                original.len() <= MAX_TEXT_BYTES,
                "original transcript text exceeds 64 KiB",
            )?;
            require(
                self.edited || self.text == *original,
                "restored transcript must match its original text",
            )?;
        }
        if self.edited {
            require(
                self.state == TranscriptState::Final
                    && self.original_text.is_some()
                    && !self.text.trim().is_empty(),
                "manual overrides require final rows, original text and nonempty corrected text",
            )?;
        }
        require(
            self.stable_prefix.len() <= MAX_TEXT_BYTES,
            "stable prefix exceeds 64 KiB",
        )?;
        require(self.start_ms <= MAX_TIME_MS, "segment time exceeds 30 days")?;
        if let Some(end) = self.end_ms {
            require(
                end >= self.start_ms && end <= MAX_TIME_MS,
                "segment end must follow start within 30 days",
            )?;
        }
        if let Some(confidence) = self.confidence {
            require(
                confidence.is_finite() && (0.0..=1.0).contains(&confidence),
                "confidence must be between 0 and 1",
            )?;
        }
        if let Some(language) = &self.language {
            require(
                language.len() <= 32 && !language.chars().any(char::is_control),
                "language is invalid",
            )?;
        }
        Ok(())
    }

    pub(crate) fn manual_revision(
        &self,
        expected_revision: u64,
        text: Option<&str>,
    ) -> Result<Self> {
        self.validate()?;
        require(
            self.state == TranscriptState::Final,
            "only final transcript segments can be manually corrected",
        )?;
        if self.revision != expected_revision {
            return Err(CoreError::RevisionConflict {
                segment_id: self.id.clone(),
                expected: expected_revision,
                current: self.revision,
            });
        }
        if let Some(text) = text {
            require(
                !text.trim().is_empty() && text.len() <= MAX_TEXT_BYTES,
                "corrected transcript must contain 1..65536 bytes of nonempty text",
            )?;
        }
        if (text.is_none() && !self.edited)
            || text.is_some_and(|text| self.edited && self.text == text)
        {
            return Ok(self.clone());
        }
        let original = self.original_text.as_deref().unwrap_or(&self.text);
        let mut row = self.clone();
        row.original_text = Some(original.to_owned());
        row.edited = text.is_some();
        row.text = text.unwrap_or(original).to_owned();
        row.stable_prefix.clone_from(&row.text);
        row.revision = self
            .revision
            .checked_add(1)
            .filter(|revision| *revision <= i64::MAX as u64)
            .ok_or_else(|| CoreError::Validation("segment revision overflow".to_owned()))?;
        row.validate()?;
        Ok(row)
    }
}

/// Frozen selected text and backend-verified transcript/context metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionSnapshot {
    /// Immutable snapshot ID.
    pub id: String,
    /// Exact user selection, including whitespace and punctuation.
    pub text: String,
    /// Backend-verified selected row IDs.
    pub segment_ids: Vec<String>,
    /// Revisions frozen at selection time.
    pub segment_revisions: BTreeMap<String, u64>,
    /// Frozen preceding context for display.
    pub context_before: Option<String>,
    /// Frozen following context for display.
    pub context_after: Option<String>,
    /// At least one selected row has not been provider-finalized.
    pub provisional: bool,
    /// UTC RFC3339 creation time.
    pub created_at: String,
    /// Backend-verified session.
    pub session_id: String,
    /// Earliest selected audio timestamp.
    pub start_ms: u64,
    /// Latest selected audio timestamp.
    pub end_ms: u64,
    /// Maximum captured context distance before/after selection.
    pub context_window_seconds: u32,
    /// Frozen context rows permit action-specific time-window filtering.
    #[serde(default)]
    pub context_segments: Vec<TranscriptSegment>,
}

impl SelectionSnapshot {
    /// Checks snapshot metadata and sizes without replacing its exact text.
    pub fn validate(&self) -> Result<()> {
        identifier(&self.id, "snapshot id")?;
        identifier(&self.session_id, "session id")?;
        require(
            !self.text.trim().is_empty() && self.text.len() <= MAX_TEXT_BYTES,
            "selection must contain text within 64 KiB",
        )?;
        require(
            !self.segment_ids.is_empty() && self.segment_ids.len() <= MAX_SELECTION_SEGMENTS,
            "selection must reference 1..256 segments",
        )?;
        require(
            self.segment_revisions.len() == self.segment_ids.len(),
            "selection revisions must match unique segment IDs",
        )?;
        for id in &self.segment_ids {
            identifier(id, "selected segment id")?;
            require(
                self.segment_revisions
                    .get(id)
                    .is_some_and(|revision| *revision > 0),
                "selection is missing a positive revision",
            )?;
        }
        require(
            self.end_ms >= self.start_ms && self.end_ms <= MAX_TIME_MS,
            "snapshot timestamps are invalid",
        )?;
        require(
            self.context_window_seconds <= MAX_CONTEXT_SECONDS,
            "context window exceeds 120 seconds",
        )?;
        require(
            chrono::DateTime::parse_from_rfc3339(&self.created_at).is_ok(),
            "snapshot createdAt must be RFC3339",
        )?;
        require(
            self.context_segments.len() <= MAX_SEGMENTS,
            "context contains too many segments",
        )?;
        let window = u64::from(self.context_window_seconds) * 1_000;
        let mut context_bytes = 0_usize;
        for segment in &self.context_segments {
            segment.validate()?;
            require(
                segment.session_id == self.session_id && !self.segment_ids.contains(&segment.id),
                "context must belong to the selected session and exclude selection",
            )?;
            require(
                segment.end_ms.unwrap_or(segment.start_ms) >= self.start_ms.saturating_sub(window)
                    && segment.start_ms <= self.end_ms.saturating_add(window),
                "context exceeds snapshot time window",
            )?;
            context_bytes = context_bytes
                .saturating_add(segment.text.len())
                .saturating_add(segment.original_text.as_ref().map_or(0, String::len));
        }
        require(
            context_bytes <= MAX_TEXT_BYTES,
            "context effective and original text exceeds 64 KiB",
        )?;
        for text in [&self.context_before, &self.context_after]
            .into_iter()
            .flatten()
        {
            require(
                text.len() <= MAX_TEXT_BYTES,
                "display context exceeds 64 KiB",
            )?;
        }
        Ok(())
    }
}

/// User-configurable agent action; agent selection is constrained to Codex.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAction {
    /// Stable action ID.
    pub id: String,
    /// Visible button title.
    pub title: String,
    /// Supported adapter: `codex`.
    pub agent_id: String,
    /// Optional Codex model identifier; absent legacy data uses the Codex default.
    #[serde(default)]
    pub model: Option<String>,
    /// Template using `{{selection}}` and optionally `{{context}}`.
    pub prompt_template: String,
    /// Whether frozen transcript context is sent.
    pub include_context: bool,
    /// Distance in seconds before/after selected audio.
    pub context_window_seconds: u32,
    /// Execution timeout, bounded at 300 seconds by the desktop adapter.
    pub timeout_seconds: u32,
}

impl AgentAction {
    /// Validates bounds and prevents unknown placeholder substitutions.
    pub fn validate(&self) -> Result<()> {
        identifier(&self.id, "action id")?;
        require(
            !self.title.trim().is_empty() && self.title.len() <= 256,
            "action title must contain 1..256 bytes",
        )?;
        require(
            self.agent_id == "codex",
            "only the codex agent is supported",
        )?;
        if let Some(model) = &self.model {
            validate_model_identifier(model)?;
        }
        require(
            !self.prompt_template.trim().is_empty() && self.prompt_template.len() <= 32_768,
            "prompt template must contain 1..32768 bytes",
        )?;
        require(
            self.prompt_template.contains("{{selection}}"),
            "prompt template must include {{selection}}",
        )?;
        let remainder = self
            .prompt_template
            .replace("{{selection}}", "")
            .replace("{{context}}", "");
        require(
            !remainder.contains("{{") && !remainder.contains("}}"),
            "unknown or malformed prompt placeholder",
        )?;
        require(
            self.context_window_seconds <= MAX_CONTEXT_SECONDS,
            "context window exceeds 120 seconds",
        )?;
        require(
            (1..=300).contains(&self.timeout_seconds),
            "timeout must be between 1 and 300 seconds",
        )?;
        Ok(())
    }
}

/// Validates a bounded model name safe to pass as one explicit command argument.
/// Names start with an ASCII letter/digit and otherwise contain letters, digits, `.`, `_`, `/` or `-`.
pub fn validate_model_identifier(model: &str) -> Result<()> {
    require(
        !model.is_empty()
            && model.len() <= 128
            && model.as_bytes()[0].is_ascii_alphanumeric()
            && model.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-')
            }),
        "model must contain 1..128 safe ASCII identifier bytes",
    )
}

/// Persisted application color scheme, independent from transcript/chat fonts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Theme {
    /// Light application surfaces; default for legacy settings.
    #[default]
    Light,
    /// Dark application surfaces.
    Dark,
}

/// Fixed transcript font identifiers, independent from platform CSS font names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TranscriptFontFamily {
    /// Segoe UI / system UI sans-serif family.
    Sans,
    /// Consolas / monospace family.
    Mono,
    /// Georgia / Times serif family; also the fallback for unknown identifiers.
    #[default]
    #[serde(other)]
    Serif,
}

/// Persisted transcript typography and row spacing, with safe legacy defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TranscriptAppearance {
    /// Fixed font identifier; unknown identifiers deserialize to serif.
    pub font_family: TranscriptFontFamily,
    /// Transcript font size in pixels, 12 through 28.
    pub font_size_px: u32,
    /// Line height as a percentage of font size, 120 through 220.
    pub line_height_percent: u32,
    /// Row padding at the top and bottom in pixels, 0 through 24.
    pub padding_vertical_px: u32,
    /// Row padding on the left and right in pixels, 0 through 32.
    pub padding_horizontal_px: u32,
}

impl Default for TranscriptAppearance {
    fn default() -> Self {
        Self {
            font_family: TranscriptFontFamily::Serif,
            font_size_px: 16,
            line_height_percent: 152,
            padding_vertical_px: 8,
            padding_horizontal_px: 6,
        }
    }
}

impl TranscriptAppearance {
    /// Rejects unsupported typed sizes before saving or rendering settings.
    pub fn validate(&self) -> Result<()> {
        require(
            (12..=28).contains(&self.font_size_px),
            "transcript font size must be between 12 and 28 pixels",
        )?;
        require(
            (120..=220).contains(&self.line_height_percent),
            "transcript line height must be between 120 and 220 percent",
        )?;
        require(
            self.padding_vertical_px <= 24,
            "transcript vertical padding must be between 0 and 24 pixels",
        )?;
        require(
            self.padding_horizontal_px <= 32,
            "transcript horizontal padding must be between 0 and 32 pixels",
        )?;
        Ok(())
    }

    pub(crate) fn from_stored_value(value: Option<&serde_json::Value>) -> Self {
        let defaults = Self::default();
        let fields = value.and_then(serde_json::Value::as_object);
        let font_family = match fields
            .and_then(|fields| fields.get("fontFamily"))
            .and_then(serde_json::Value::as_str)
        {
            Some("sans") => TranscriptFontFamily::Sans,
            Some("mono") => TranscriptFontFamily::Mono,
            _ => TranscriptFontFamily::Serif,
        };
        Self {
            font_family,
            font_size_px: stored_appearance_u32(
                fields,
                "fontSizePx",
                12..=28,
                defaults.font_size_px,
            ),
            line_height_percent: stored_appearance_u32(
                fields,
                "lineHeightPercent",
                120..=220,
                defaults.line_height_percent,
            ),
            padding_vertical_px: stored_appearance_u32(
                fields,
                "paddingVerticalPx",
                0..=24,
                defaults.padding_vertical_px,
            ),
            padding_horizontal_px: stored_appearance_u32(
                fields,
                "paddingHorizontalPx",
                0..=32,
                defaults.padding_horizontal_px,
            ),
        }
    }
}

fn stored_appearance_u32(
    fields: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
    range: std::ops::RangeInclusive<u32>,
    default: u32,
) -> u32 {
    fields
        .and_then(|fields| fields.get(key))
        .and_then(serde_json::Value::as_u64)
        .and_then(|number| u32::try_from(number).ok())
        .filter(|number| range.contains(number))
        .unwrap_or(default)
}

/// Non-secret settings; API credentials belong to the operating system vault.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// Application color scheme; missing legacy values use light.
    #[serde(default)]
    pub theme: Theme,
    /// Main window scale as an integer percentage, 75 through 200.
    #[serde(default = "default_zoom_percent")]
    pub main_zoom_percent: u32,
    /// Recognition language: `ru`, `en` or `multi`.
    pub language: String,
    /// Recognition engine. Legacy settings use the existing Deepgram path.
    #[serde(default = "default_asr_backend")]
    pub asr_backend: String,
    /// Engine-specific model choice; empty selects the documented default.
    #[serde(default)]
    pub asr_model: String,
    /// Optional Python executable for local recognition; never sent to a provider.
    #[serde(default)]
    pub asr_python_path: Option<String>,
    /// Local checkpoint directory (.nemo file for Parakeet).
    #[serde(default)]
    pub asr_model_path: Option<String>,
    /// Provider endpointing delay in milliseconds.
    pub endpointing_ms: u32,
    /// Audio capture frame duration: 20 or 40 milliseconds.
    #[serde(default = "default_capture_frame_ms")]
    pub capture_frame_ms: u32,
    /// Streaming transport packet duration: 100 or 200 milliseconds.
    #[serde(default = "default_transport_packet_ms")]
    pub transport_packet_ms: u32,
    /// Transcript-only typography and row padding; absent legacy data uses defaults.
    #[serde(default)]
    pub transcript_appearance: TranscriptAppearance,
    /// Retention age in days.
    pub retention_days: u32,
    /// Optional user-selected executable path.
    pub codex_path: Option<String>,
    /// App default for agent requests without a more specific model.
    #[serde(default)]
    pub default_agent_model: Option<String>,
    /// Independent naming model; absent values use the configured agent default.
    #[serde(default)]
    pub meeting_title_model: Option<String>,
    /// Explicit authorization to transmit audio to cloud STT.
    pub cloud_consent: bool,
    /// Explicit authorization to transmit selection/context to an agent.
    pub agent_consent: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::Light,
            main_zoom_percent: default_zoom_percent(),
            language: "ru".to_owned(),
            asr_backend: default_asr_backend(),
            asr_model: String::new(),
            asr_python_path: None,
            asr_model_path: None,
            endpointing_ms: 500,
            capture_frame_ms: default_capture_frame_ms(),
            transport_packet_ms: default_transport_packet_ms(),
            transcript_appearance: TranscriptAppearance::default(),
            retention_days: 7,
            codex_path: None,
            default_agent_model: None,
            meeting_title_model: None,
            cloud_consent: false,
            agent_consent: false,
        }
    }
}

impl Settings {
    /// Checks language, time bounds and executable path shape.
    pub fn validate(&self) -> Result<()> {
        self.transcript_appearance.validate()?;
        if let Some(model) = &self.default_agent_model {
            validate_model_identifier(model)?;
        }
        if let Some(model) = &self.meeting_title_model {
            validate_model_identifier(model)?;
        }
        validate_zoom(self.main_zoom_percent)?;
        require(
            matches!(self.language.as_str(), "ru" | "en" | "multi"),
            "language must be ru, en or multi",
        )?;
        require(
            matches!(
                self.asr_backend.as_str(),
                "deepgram" | "gigaam" | "parakeet"
            ),
            "ASR backend must be deepgram, gigaam or parakeet",
        )?;
        require(
            match self.asr_backend.as_str() {
                "deepgram" => self.asr_model.is_empty() || self.asr_model == "nova-3",
                "gigaam" => matches!(self.asr_model.as_str(), "" | "v3_e2e_rnnt" | "v3_e2e_ctc"),
                "parakeet" => self.asr_model.is_empty() || self.asr_model == "parakeet-tdt-0.6b-v3",
                _ => false,
            },
            "ASR model does not match the selected backend",
        )?;
        require(
            self.asr_backend != "gigaam" || self.language == "ru",
            "GigaAM v3 recognizes Russian only; select Russian",
        )?;
        for path in [&self.asr_python_path, &self.asr_model_path]
            .into_iter()
            .flatten()
        {
            require(
                !path.trim().is_empty()
                    && path.len() <= 4_096
                    && !path.chars().any(char::is_control),
                "ASR path is empty or invalid",
            )?;
        }
        require(
            (100..=2_000).contains(&self.endpointing_ms),
            "endpointing must be between 100 and 2000 milliseconds",
        )?;
        require(
            matches!(self.capture_frame_ms, 20 | 40),
            "capture frame must be 20 or 40 milliseconds",
        )?;
        require(
            matches!(self.transport_packet_ms, 100 | 200),
            "transport packet must be 100 or 200 milliseconds",
        )?;
        require(
            (1..=365).contains(&self.retention_days),
            "retention must be between 1 and 365 days",
        )?;
        if let Some(path) = &self.codex_path {
            require(
                !path.trim().is_empty()
                    && path.len() <= 4_096
                    && !path.chars().any(char::is_control),
                "Codex path is empty or invalid",
            )?;
        }
        Ok(())
    }
}

fn default_asr_backend() -> String {
    "deepgram".to_owned()
}

pub(crate) fn default_zoom_percent() -> u32 {
    100
}

pub(crate) fn validate_zoom(percent: u32) -> Result<()> {
    require(
        (75..=200).contains(&percent),
        "zoom must be between 75 and 200 percent",
    )
}

pub(crate) fn stored_zoom(value: Option<&serde_json::Value>) -> u32 {
    value
        .and_then(serde_json::Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| (75..=200).contains(value))
        .unwrap_or_else(default_zoom_percent)
}

fn default_capture_frame_ms() -> u32 {
    20
}

fn default_transport_packet_ms() -> u32 {
    100
}

/// Persisted session summary for the history selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    /// Capture session ID.
    pub id: String,
    /// UTC RFC3339 creation time.
    pub created_at: String,
    /// Number of retained final transcript rows.
    pub segment_count: usize,
    /// Recognition engine and model fixed when this capture began, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asr: Option<SessionAsrConfig>,
}

/// Non-secret recognition selection fixed for one capture session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAsrConfig {
    /// Provider/engine identifier.
    pub backend: String,
    /// Effective model identifier, with the provider default resolved.
    pub model: String,
    /// Effective recognition language configured when capture began.
    pub language: String,
}

impl SessionAsrConfig {
    /// Resolves the selected engine's default model without storing runtime paths.
    pub fn from_settings(settings: &Settings) -> Result<Self> {
        settings.validate()?;
        let model = if settings.asr_model.is_empty() {
            match settings.asr_backend.as_str() {
                "deepgram" => "nova-3",
                "gigaam" => "v3_e2e_rnnt",
                "parakeet" => "parakeet-tdt-0.6b-v3",
                _ => unreachable!("validated ASR backend"),
            }
        } else {
            settings.asr_model.as_str()
        };
        Ok(Self {
            backend: settings.asr_backend.clone(),
            model: model.to_owned(),
            language: settings.language.clone(),
        })
    }
}
