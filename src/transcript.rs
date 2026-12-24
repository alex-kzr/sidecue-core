use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{identifier, require};
use crate::model::{MAX_CONTEXT_SECONDS, MAX_SEGMENTS, MAX_SELECTION_SEGMENTS, MAX_TEXT_BYTES};
use crate::{CoreError, Result, SelectionSnapshot, SourceType, TranscriptSegment, TranscriptState};

const MAX_RECENT_REVISIONS: usize = 2_048;
const MAX_RECENT_REVISION_BYTES: usize = 8 * 1_024 * 1_024;
const MAX_CURRENT_ROW_BYTES: usize = 32 * 1_024 * 1_024;
const MAX_SOURCE_WATERMARKS: usize = 1_024;

type SourceKey = (String, String, SourceType);

mod patch;
pub use patch::{
    PreparedTranscriptPatch, RemovedCarry, TranscriptMutation, TranscriptPatch, TranscriptScope,
};

/// Runtime provenance of a hypothesis; carries never become provider-final rows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HypothesisKind {
    /// Original provider result; retains the historical stable-ID algorithm.
    #[default]
    Provider,
    /// Timed uncommitted tail retained after a shorter provider final.
    Carry,
}

/// Provider hypothesis before stable IDs and revisions are assigned.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptHypothesis {
    /// Runtime provenance; legacy JSON defaults to the normal provider path.
    #[serde(default)]
    pub kind: HypothesisKind,
    /// Capture session ID.
    pub session_id: String,
    /// Independent audio channel ID.
    pub source_id: String,
    /// Microphone or system channel.
    pub source_type: SourceType,
    /// Recognition connection generation; increment on reconnect.
    pub epoch: u64,
    /// Session-relative provider segment start.
    pub start_ms: u64,
    /// Session-relative end when known.
    pub end_ms: Option<u64>,
    /// Complete replacement hypothesis for this segment.
    pub text: String,
    /// Provider certainty; partial may be promoted heuristically.
    pub state: TranscriptState,
    /// Optional provider confidence.
    pub confidence: Option<f32>,
    /// Optional provider language.
    pub language: Option<String>,
}

impl TranscriptHypothesis {
    /// Derives the stable row ID used by the aggregator without assigning a revision.
    /// Adapters may hydrate this exact persisted row before applying a new hypothesis.
    pub fn segment_id(&self) -> String {
        let mut identity = format!(
            "{}:{}{}:{}:{:?}:{}:{}",
            self.session_id.len(),
            self.session_id,
            self.source_id.len(),
            self.source_id,
            self.source_type,
            self.epoch,
            self.start_ms
        );
        if self.kind == HypothesisKind::Carry {
            identity.push_str(":carry");
        }
        Uuid::new_v5(&Uuid::NAMESPACE_OID, identity.as_bytes()).to_string()
    }
}

/// Bounded transcript state, independently keyed by session/source/epoch/start.
#[derive(Debug, Default)]
pub struct TranscriptAggregator {
    rows: BTreeMap<String, TranscriptSegment>,
    insertion_order: VecDeque<String>,
    recent_revisions: BTreeMap<(String, u64), TranscriptSegment>,
    revision_order: VecDeque<(String, u64)>,
    revision_bytes: usize,
    row_bytes: usize,
    evicted_before: BTreeMap<SourceKey, u64>,
    watermark_order: VecDeque<SourceKey>,
    patch_scopes: BTreeMap<TranscriptScope, patch::ScopeState>,
}

impl TranscriptAggregator {
    /// Assigns a stable ID, computes matching word prefixes and emits changed rows.
    ///
    /// Unchanged hypotheses and late non-final updates to final rows return `None`.
    /// Final provider corrections may produce a new revision. Manually edited rows
    /// ignore all provider events until their original text is explicitly restored.
    ///
    /// # Errors
    /// Returns validation errors for malformed metadata, oversized text or revision overflow.
    pub fn apply(&mut self, hypothesis: TranscriptHypothesis) -> Result<Option<TranscriptSegment>> {
        require(
            hypothesis.kind == HypothesisKind::Provider,
            "carry hypotheses require the atomic patch API",
        )?;
        let row = self.prepare_hypothesis(hypothesis)?;
        let Some(row) = row else { return Ok(None) };
        if self.upsert(row.clone())? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    fn prepare_hypothesis(
        &self,
        hypothesis: TranscriptHypothesis,
    ) -> Result<Option<TranscriptSegment>> {
        let id = hypothesis.segment_id();
        self.prepare_hypothesis_with_previous(hypothesis, self.rows.get(&id))
    }

    fn prepare_hypothesis_with_previous(
        &self,
        hypothesis: TranscriptHypothesis,
        previous: Option<&TranscriptSegment>,
    ) -> Result<Option<TranscriptSegment>> {
        let id = hypothesis.segment_id();
        let carry = hypothesis.kind == HypothesisKind::Carry;
        if carry {
            require(
                hypothesis.state == TranscriptState::Partial && !hypothesis.text.trim().is_empty(),
                "carry must contain nonempty partial text",
            )?;
        }
        let mut row = TranscriptSegment {
            id,
            session_id: hypothesis.session_id,
            source_id: hypothesis.source_id,
            source_type: hypothesis.source_type,
            start_ms: hypothesis.start_ms,
            end_ms: hypothesis.end_ms,
            text: hypothesis.text,
            original_text: None,
            edited: false,
            state: hypothesis.state,
            revision: 1,
            confidence: hypothesis.confidence,
            language: hypothesis.language,
            stable_prefix: String::new(),
        };
        row.validate()?;
        if previous.is_some_and(|old| old.edited) {
            return Ok(None);
        }
        if previous.is_some_and(|old| old.state == TranscriptState::Final)
            && row.state != TranscriptState::Final
        {
            return Ok(None);
        }
        if carry {
            row.stable_prefix.clear();
        } else if row.state == TranscriptState::Final || row.state == TranscriptState::Stable {
            row.stable_prefix.clone_from(&row.text);
        } else if let Some(old) = previous {
            row.stable_prefix = common_word_prefix(&old.text, &row.text);
            if !row.stable_prefix.is_empty()
                && row.stable_prefix.split_whitespace().count()
                    == row.text.split_whitespace().count()
            {
                row.state = TranscriptState::Stable;
            }
        }
        if let Some(old) = previous {
            if old.text == row.text {
                row.original_text.clone_from(&old.original_text);
            }
            row.revision = old.revision;
            if row == *old {
                return Ok(None);
            }
            row.revision = old
                .revision
                .checked_add(1)
                .ok_or_else(|| CoreError::Validation("segment revision overflow".to_owned()))?;
        }
        if self.accepts_upsert(&row, false)? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    /// Applies a validated row from an adapter without accepting stale revisions.
    ///
    /// Identity metadata cannot change; final rows cannot regress to stable/partial.
    /// Resident manual overrides can change only through `apply_manual_revision`.
    /// Returns whether the row was changed. Retains at most 10,000 rows / 32 MiB.
    /// Events older than a source's evicted audio range are ignored instead of
    /// recreating final IDs with revision one.
    pub fn upsert(&mut self, row: TranscriptSegment) -> Result<bool> {
        require(
            !self
                .patch_scopes
                .values()
                .any(|state| state.is_carry(&row.id)),
            "tracked carries require the atomic patch API",
        )?;
        self.upsert_internal(row, false)
    }

    /// Validates a resident final row before persisting a manual revision under the same lock.
    /// Nonresident history rows are allowed; the store validates their persisted revision.
    pub fn validate_manual_revision(
        &self,
        session_id: &str,
        segment_id: &str,
        expected_revision: u64,
    ) -> Result<()> {
        identifier(session_id, "session id")?;
        identifier(segment_id, "segment id")?;
        require(
            expected_revision > 0 && expected_revision <= i64::MAX as u64,
            "expected revision must be positive and fit SQLite",
        )?;
        if let Some(row) = self.rows.get(segment_id) {
            require(
                row.session_id == session_id,
                "segment does not belong to this session",
            )?;
            row.validate()?;
            require(
                row.state == TranscriptState::Final,
                "only final transcript segments can be manually corrected",
            )?;
            if row.revision != expected_revision {
                return Err(CoreError::RevisionConflict {
                    segment_id: row.id.clone(),
                    expected: expected_revision,
                    current: row.revision,
                });
            }
        }
        Ok(())
    }

    /// Mirrors a successfully persisted manual edit/restore into a resident row.
    /// Call `validate_manual_revision`, persist, then this method under one desktop lock.
    /// Nonresident historical rows return `false` and are never resurrected here.
    pub fn apply_manual_revision(
        &mut self,
        row: TranscriptSegment,
        expected_revision: u64,
    ) -> Result<bool> {
        row.validate()?;
        self.validate_manual_revision(&row.session_id, &row.id, expected_revision)?;
        let Some(previous) = self.rows.get(&row.id) else {
            return Ok(false);
        };
        let expected =
            previous.manual_revision(expected_revision, row.edited.then_some(row.text.as_str()))?;
        require(
            row == expected,
            "manual revision changed unrelated segment metadata",
        )?;
        self.upsert_internal(row, true)
    }

    fn upsert_internal(&mut self, row: TranscriptSegment, manual_authorized: bool) -> Result<bool> {
        if !self.accepts_upsert(&row, manual_authorized)? {
            return Ok(false);
        }
        self.insert_row(row);
        self.trim_rows();
        Ok(true)
    }

    fn accepts_upsert(&self, row: &TranscriptSegment, manual_authorized: bool) -> Result<bool> {
        row.validate()?;
        if let Some(old) = self.rows.get(&row.id) {
            require(
                old.session_id == row.session_id
                    && old.source_id == row.source_id
                    && old.source_type == row.source_type
                    && old.start_ms == row.start_ms,
                "segment identity metadata cannot change",
            )?;
            if row.revision <= old.revision
                || (old.state == TranscriptState::Final && row.state != TranscriptState::Final)
            {
                return Ok(false);
            }
            if !manual_authorized && (old.edited || row.edited) {
                return Ok(false);
            }
        } else if self
            .evicted_before
            .get(&source_key(row))
            .is_some_and(|start| row.start_ms <= *start)
        {
            return Ok(false);
        }
        Ok(true)
    }

    fn insert_row(&mut self, row: TranscriptSegment) {
        if let Some(old) = self.rows.get(&row.id).cloned() {
            self.row_bytes = self.row_bytes.saturating_sub(revision_size(&old));
            self.retain_revision(old);
        } else {
            self.insertion_order.push_back(row.id.clone());
        }
        self.row_bytes += revision_size(&row);
        self.rows.insert(row.id.clone(), row);
    }

    fn trim_rows(&mut self) {
        let mut skipped_carries = 0;
        while self.rows.len() > MAX_SEGMENTS || self.row_bytes > MAX_CURRENT_ROW_BYTES {
            let Some(id) = self.insertion_order.pop_front() else {
                break;
            };
            if self.patch_scopes.values().any(|state| state.is_carry(&id)) {
                self.insertion_order.push_back(id);
                skipped_carries += 1;
                if skipped_carries >= self.insertion_order.len() {
                    break;
                }
                continue;
            }
            skipped_carries = 0;
            if let Some(evicted) = self.rows.remove(&id) {
                self.row_bytes = self.row_bytes.saturating_sub(revision_size(&evicted));
                self.mark_evicted(&evicted);
                self.retain_revision(evicted);
            }
        }
    }

    /// Borrows a resident row by stable ID without cloning a complete session.
    pub fn get_segment(&self, id: &str) -> Option<&TranscriptSegment> {
        self.rows.get(id)
    }

    /// Returns one session ordered by audio time, source ID and stable row ID.
    pub fn segments(&self, session_id: &str) -> Vec<TranscriptSegment> {
        let mut rows: Vec<_> = self
            .rows
            .values()
            .filter(|row| row.session_id == session_id)
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            (a.start_ms, &a.source_id, &a.id).cmp(&(b.start_ms, &b.source_id, &b.id))
        });
        rows
    }

    /// Freezes exact selected text and verified IDs/revisions without trusting UI metadata.
    ///
    /// Selection text is deliberately not reconstructed from complete rows: browser selections
    /// may include a substring, multiple sources and arbitrary whitespace.
    ///
    /// # Errors
    /// Rejects unknown/cross-session/duplicate IDs and oversized selections/context windows.
    pub fn create_snapshot(
        &self,
        session_id: &str,
        text: &str,
        segment_ids: &[String],
        context_window_seconds: u32,
    ) -> Result<SelectionSnapshot> {
        validate_selection_request(session_id, text, segment_ids, context_window_seconds)?;
        let selected = segment_ids
            .iter()
            .map(|id| {
                self.rows
                    .get(id)
                    .filter(|row| row.session_id == session_id)
                    .ok_or_else(|| CoreError::UnknownSegment(id.clone()))
            })
            .collect::<Result<Vec<_>>>()?;
        self.snapshot_from_rows(
            session_id,
            text,
            segment_ids,
            selected,
            context_window_seconds,
        )
    }

    /// Freezes the exact revisions visible in the UI when the user selected text.
    ///
    /// Recent superseded rows are retained within 2,048 revisions / 8 MiB so a final
    /// event racing with IPC cannot falsely mark selected partial text as final.
    /// Context is captured from current rows at snapshot creation time.
    ///
    /// # Errors
    /// Returns [`CoreError::UnknownRevision`] for unavailable revisions. Callers must
    /// ask the user to select the text again rather than silently using newer rows.
    pub fn create_snapshot_at_revisions(
        &self,
        session_id: &str,
        text: &str,
        segment_ids: &[String],
        expected_revisions: &BTreeMap<String, u64>,
        context_window_seconds: u32,
    ) -> Result<SelectionSnapshot> {
        validate_selection_request(session_id, text, segment_ids, context_window_seconds)?;
        require(
            expected_revisions.len() == segment_ids.len(),
            "selected revision keys must match selected segment IDs",
        )?;
        let selected = segment_ids
            .iter()
            .map(|id| {
                let revision = expected_revisions.get(id).copied().ok_or_else(|| {
                    CoreError::Validation("selected revision is missing".to_owned())
                })?;
                let row = self
                    .rows
                    .get(id)
                    .filter(|row| row.revision == revision)
                    .or_else(|| self.recent_revisions.get(&(id.clone(), revision)));
                row.filter(|row| row.session_id == session_id)
                    .ok_or_else(|| CoreError::UnknownRevision {
                        segment_id: id.clone(),
                        revision,
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        self.snapshot_from_rows(
            session_id,
            text,
            segment_ids,
            selected,
            context_window_seconds,
        )
    }

    fn snapshot_from_rows(
        &self,
        session_id: &str,
        text: &str,
        segment_ids: &[String],
        selected: Vec<&TranscriptSegment>,
        context_window_seconds: u32,
    ) -> Result<SelectionSnapshot> {
        let unique: BTreeSet<_> = segment_ids.iter().collect();
        let start_ms = selected
            .iter()
            .map(|row| row.start_ms)
            .min()
            .ok_or_else(|| CoreError::Validation("empty selection".to_owned()))?;
        let end_ms = selected
            .iter()
            .map(|row| row.end_ms.unwrap_or(row.start_ms))
            .max()
            .ok_or_else(|| CoreError::Validation("empty selection".to_owned()))?;
        let window_ms = u64::from(context_window_seconds) * 1_000;
        let mut context_segments = self
            .rows
            .values()
            .filter(|row| {
                row.session_id == session_id
                    && !unique.contains(&row.id)
                    && row.end_ms.unwrap_or(row.start_ms) >= start_ms.saturating_sub(window_ms)
                    && row.start_ms <= end_ms.saturating_add(window_ms)
            })
            .collect::<Vec<_>>();
        // Keep the nearest context when a busy/overlapping transcript exceeds the prompt budget.
        context_segments.sort_by_key(|row| row.start_ms.abs_diff(start_ms));
        let mut context_bytes = 0;
        context_segments.retain(|row| {
            context_bytes += row.text.len() + row.original_text.as_ref().map_or(0, String::len) + 1;
            context_bytes <= MAX_TEXT_BYTES
        });
        context_segments.sort_by(|a, b| {
            (a.start_ms, &a.source_id, &a.id).cmp(&(b.start_ms, &b.source_id, &b.id))
        });
        let context_segments: Vec<_> = context_segments.into_iter().cloned().collect();
        let context_before = context_text(
            context_segments
                .iter()
                .filter(|row| row.start_ms <= start_ms),
        );
        let context_after = context_text(
            context_segments
                .iter()
                .filter(|row| row.start_ms > start_ms),
        );
        let snapshot = SelectionSnapshot {
            id: Uuid::new_v4().to_string(),
            text: text.to_owned(),
            segment_ids: segment_ids.to_vec(),
            segment_revisions: selected
                .iter()
                .map(|row| (row.id.clone(), row.revision))
                .collect(),
            context_before,
            context_after,
            provisional: selected
                .iter()
                .any(|row| row.state != TranscriptState::Final),
            created_at: Utc::now().to_rfc3339(),
            session_id: session_id.to_owned(),
            start_ms,
            end_ms,
            context_window_seconds,
            context_segments,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Clears volatile rows for a session; persisted snapshots remain independently frozen.
    pub fn delete_session(&mut self, session_id: &str) {
        self.rows.retain(|_, row| row.session_id != session_id);
        self.insertion_order.retain(|id| self.rows.contains_key(id));
        self.row_bytes = self.rows.values().map(revision_size).sum();
        self.recent_revisions
            .retain(|_, row| row.session_id != session_id);
        self.revision_order
            .retain(|key| self.recent_revisions.contains_key(key));
        self.revision_bytes = self.recent_revisions.values().map(revision_size).sum();
        self.evicted_before
            .retain(|(session, _, _), _| session != session_id);
        self.watermark_order
            .retain(|key| self.evicted_before.contains_key(key));
        self.patch_scopes
            .retain(|scope, _| scope.session_id != session_id);
    }

    fn retain_revision(&mut self, row: TranscriptSegment) {
        let key = (row.id.clone(), row.revision);
        self.revision_bytes += revision_size(&row);
        if let Some(old) = self.recent_revisions.insert(key.clone(), row) {
            self.revision_bytes = self.revision_bytes.saturating_sub(revision_size(&old));
            self.revision_order.retain(|existing| existing != &key);
        }
        self.revision_order.push_back(key);
        while self.recent_revisions.len() > MAX_RECENT_REVISIONS
            || self.revision_bytes > MAX_RECENT_REVISION_BYTES
        {
            let Some(key) = self.revision_order.pop_front() else {
                break;
            };
            if let Some(old) = self.recent_revisions.remove(&key) {
                self.revision_bytes = self.revision_bytes.saturating_sub(revision_size(&old));
            }
        }
    }

    fn mark_evicted(&mut self, row: &TranscriptSegment) {
        let key = source_key(row);
        let entry = self
            .evicted_before
            .entry(key.clone())
            .or_insert(row.start_ms);
        *entry = (*entry).max(row.start_ms);
        self.watermark_order.retain(|existing| existing != &key);
        self.watermark_order.push_back(key);
        while self.evicted_before.len() > MAX_SOURCE_WATERMARKS {
            let Some(oldest) = self.watermark_order.pop_front() else {
                break;
            };
            self.evicted_before.remove(&oldest);
        }
    }
}

fn source_key(row: &TranscriptSegment) -> SourceKey {
    (
        row.session_id.clone(),
        row.source_id.clone(),
        row.source_type,
    )
}

fn revision_size(row: &TranscriptSegment) -> usize {
    row.text.capacity()
        + row.original_text.as_ref().map_or(0, String::capacity)
        + row.stable_prefix.capacity()
        + row.id.capacity()
        + row.session_id.capacity()
        + row.source_id.capacity()
        + row.language.as_ref().map_or(0, String::capacity)
        + std::mem::size_of::<TranscriptSegment>()
        + 256
}

fn validate_selection_request(
    session_id: &str,
    text: &str,
    segment_ids: &[String],
    context_window_seconds: u32,
) -> Result<()> {
    identifier(session_id, "session id")?;
    require(
        !text.trim().is_empty() && text.len() <= MAX_TEXT_BYTES,
        "selection must contain text within 64 KiB",
    )?;
    require(
        !segment_ids.is_empty() && segment_ids.len() <= MAX_SELECTION_SEGMENTS,
        "selection must reference 1..256 segments",
    )?;
    require(
        context_window_seconds <= MAX_CONTEXT_SECONDS,
        "context window exceeds 120 seconds",
    )?;
    let unique: BTreeSet<_> = segment_ids.iter().collect();
    require(
        unique.len() == segment_ids.len(),
        "selection contains duplicate segment IDs",
    )?;
    Ok(())
}

fn normalized_word(word: &str) -> String {
    // Sentence punctuation can vary; technical suffixes such as C++ and C# cannot.
    word.trim_matches(|character: char| {
        matches!(
            character,
            '.' | ','
                | '!'
                | '?'
                | ':'
                | ';'
                | '"'
                | '\''
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '«'
                | '»'
                | '“'
                | '”'
        )
    })
    .to_lowercase()
}

fn common_word_prefix(previous: &str, current: &str) -> String {
    previous
        .split_whitespace()
        .zip(current.split_whitespace())
        .take_while(|(old, new)| {
            let normalized = normalized_word(old);
            !normalized.is_empty() && normalized == normalized_word(new)
        })
        .map(|(_, word)| word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn context_text<'a>(rows: impl Iterator<Item = &'a TranscriptSegment>) -> Option<String> {
    let text = rows
        .map(|row| row.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}
