use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{
    revision_size, HypothesisKind, TranscriptAggregator, TranscriptHypothesis,
    MAX_CURRENT_ROW_BYTES,
};
use crate::error::{identifier, require};
use crate::model::{MAX_SEGMENTS, MAX_TIME_MS};
use crate::{Result, SourceType, TranscriptSegment, TranscriptState};

const MAX_MUTATIONS: usize = 256;
const MAX_PATCH_TEXT_BYTES: usize = 1_024 * 1_024;
const MAX_PATCH_SCOPES: usize = 1_024;
const MAX_ACTIVE_CARRIES: usize = 64;
const MAX_RETIRED_BOUNDARIES: usize = 256;
const MAX_WIRE_INTEGER: u64 = 9_007_199_254_740_991;

/// Exact runtime recognition channel and connection generation for an atomic patch.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptScope {
    /// Capture session ID.
    pub session_id: String,
    /// Independent device/channel ID.
    pub source_id: String,
    /// Microphone or system channel.
    pub source_type: SourceType,
    /// Recognition connection generation.
    pub epoch: u64,
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::unwrap_used,
        reason = "Fixture setup and assertions fail immediately"
    )]

    use super::*;

    #[test]
    fn last_exact_javascript_sequence_commits_and_further_changes_fail_without_mutation() {
        let scope = TranscriptScope {
            session_id: "sequence-test".into(),
            source_id: "mic".into(),
            source_type: SourceType::Microphone,
            epoch: 0,
        };
        let hypothesis = |text: &str| TranscriptHypothesis {
            kind: HypothesisKind::Carry,
            session_id: scope.session_id.clone(),
            source_id: scope.source_id.clone(),
            source_type: scope.source_type,
            epoch: scope.epoch,
            start_ms: 0,
            end_ms: Some(1_000),
            text: text.into(),
            state: TranscriptState::Partial,
            confidence: None,
            language: None,
        };
        let mut aggregator = TranscriptAggregator::default();
        aggregator
            .prepare_patch(
                scope.clone(),
                vec![TranscriptMutation::Upsert(hypothesis("first"))],
            )
            .unwrap()
            .commit();
        aggregator.patch_scopes.get_mut(&scope).unwrap().sequence = MAX_WIRE_INTEGER - 1;
        let last = aggregator
            .prepare_patch(
                scope.clone(),
                vec![TranscriptMutation::Upsert(hypothesis("last"))],
            )
            .unwrap()
            .commit()
            .unwrap();
        assert_eq!(last.sequence, MAX_WIRE_INTEGER);
        assert!(aggregator
            .prepare_patch(
                scope.clone(),
                vec![TranscriptMutation::Upsert(hypothesis("overflow"))]
            )
            .is_err());
        assert_eq!(
            aggregator.get_segment(&last.upserts[0].id),
            Some(&last.upserts[0])
        );
        assert!(aggregator
            .prepare_patch(
                scope.clone(),
                vec![TranscriptMutation::Upsert(hypothesis("last"))]
            )
            .unwrap()
            .commit()
            .is_none());
    }
}

impl TranscriptScope {
    fn validate(&self) -> Result<()> {
        identifier(&self.session_id, "session id")?;
        identifier(&self.source_id, "source id")?;
        require(
            self.epoch <= MAX_WIRE_INTEGER,
            "patch epoch exceeds the exact JavaScript integer range",
        )
    }

    fn matches(&self, hypothesis: &TranscriptHypothesis) -> bool {
        self.session_id == hypothesis.session_id
            && self.source_id == hypothesis.source_id
            && self.source_type == hypothesis.source_type
            && self.epoch == hypothesis.epoch
    }

    fn carry_id(&self, boundary_ms: u64) -> String {
        TranscriptHypothesis {
            kind: HypothesisKind::Carry,
            session_id: self.session_id.clone(),
            source_id: self.source_id.clone(),
            source_type: self.source_type,
            epoch: self.epoch,
            start_ms: boundary_ms,
            end_ms: None,
            text: String::new(),
            state: TranscriptState::Partial,
            confidence: None,
            language: None,
        }
        .segment_id()
    }
}

/// One provider-independent change in a bounded atomic recognition batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TranscriptMutation {
    /// Adds/replaces an ordinary provider row or a timed provisional carry.
    Upsert(TranscriptHypothesis),
    /// Retires only the tracked carry at this channel's session-relative boundary.
    RetireCarry {
        /// Current provisional boundary after the desktop's source offset is applied once.
        #[serde(rename = "boundaryMs")]
        boundary_ms: u64,
    },
}

/// Backend-validated removal of a provisional carry; never a provider or final row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovedCarry {
    /// Stable carry row ID.
    pub id: String,
    /// Last visible revision, guarding reordered frontend updates.
    pub revision: u64,
}

/// One atomic live event. Persisted segment/snapshot JSON remains unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptPatch {
    /// Capture session ID.
    pub session_id: String,
    /// Independent device/channel ID.
    pub source_id: String,
    /// Microphone or system channel.
    pub source_type: SourceType,
    /// Recognition connection generation.
    pub epoch: u64,
    /// Increasing channel/epoch sequence within the exact JavaScript integer range.
    pub sequence: u64,
    /// Changed rows plus all current carries, even when their revisions were unchanged.
    pub upserts: Vec<TranscriptSegment>,
    /// Guarded carry tombstones applied in the same frontend state update.
    pub removals: Vec<RemovedCarry>,
}

#[derive(Debug, Default, Clone)]
pub(super) struct ScopeState {
    sequence: u64,
    retired_floor: Option<u64>,
    retired_boundaries: BTreeSet<u64>,
    carries: BTreeMap<u64, String>,
}

impl ScopeState {
    pub(super) fn is_carry(&self, id: &str) -> bool {
        self.carries.values().any(|carry_id| carry_id == id)
    }

    fn is_retired(&self, boundary: u64) -> bool {
        self.retired_floor.is_some_and(|floor| boundary <= floor)
            || self.retired_boundaries.contains(&boundary)
    }

    fn compact_retired_boundaries(&mut self) -> Result<()> {
        let first_active = self
            .carries
            .first_key_value()
            .map(|(boundary, _)| *boundary);
        // A later tombstone cannot become a floor while an earlier carry may still split.
        while let Some(boundary) = self.retired_boundaries.first().copied() {
            if first_active.is_some_and(|active| boundary >= active) {
                break;
            }
            self.retired_boundaries.remove(&boundary);
            self.retired_floor = Some(self.retired_floor.map_or(boundary, |old| old.max(boundary)));
        }
        require(
            self.retired_boundaries.len() <= MAX_RETIRED_BOUNDARIES,
            "carry retirement limit is 256; unresolved earlier carry prevents safe compaction",
        )
    }
}

/// Borrow-bound prepared changes, not yet applied to the aggregator.
///
/// Persist `final_upserts()` with `Store::save_finals`, then call `commit()` under
/// the same desktop domain lock. Dropping a plan after storage failure changes nothing.
/// The mutable borrow prevents manual edits or other hypotheses from invalidating it.
pub struct PreparedTranscriptPatch<'a> {
    aggregator: &'a mut TranscriptAggregator,
    scope: TranscriptScope,
    next_scope: ScopeState,
    rows: Vec<TranscriptSegment>,
    final_count: usize,
    removals: Vec<RemovedCarry>,
    evictions: BTreeSet<String>,
    unchanged_carries: Vec<TranscriptSegment>,
    changed: bool,
}

impl PreparedTranscriptPatch<'_> {
    /// Canonical changed final rows to persist in one SQLite transaction before commit.
    /// Carries are always partial and are excluded from this slice.
    pub fn final_upserts(&self) -> &[TranscriptSegment] {
        &self.rows[..self.final_count]
    }

    /// Applies the validated plan without a fallible state-validation step.
    /// Returns `None` for a completely unchanged batch, without advancing its sequence.
    pub fn commit(self) -> Option<TranscriptPatch> {
        if !self.changed {
            return None;
        }
        let mut upserts = Vec::with_capacity(self.rows.len() + self.unchanged_carries.len());
        for removed in &self.removals {
            if let Some(row) = self.aggregator.rows.remove(&removed.id) {
                self.aggregator.row_bytes = self
                    .aggregator
                    .row_bytes
                    .saturating_sub(revision_size(&row));
                self.aggregator.retain_revision(row);
            }
        }
        self.aggregator
            .insertion_order
            .retain(|id| self.aggregator.rows.contains_key(id));
        for row in self.rows {
            upserts.push(row.clone());
            self.aggregator.insert_row(row);
        }
        upserts.extend(self.unchanged_carries);
        for id in &self.evictions {
            if let Some(row) = self.aggregator.rows.remove(id) {
                self.aggregator.row_bytes = self
                    .aggregator
                    .row_bytes
                    .saturating_sub(revision_size(&row));
                self.aggregator.mark_evicted(&row);
                self.aggregator.retain_revision(row);
            }
        }
        self.aggregator
            .insertion_order
            .retain(|id| !self.evictions.contains(id));
        let sequence = self.next_scope.sequence;
        self.aggregator
            .patch_scopes
            .insert(self.scope.clone(), self.next_scope);
        Some(TranscriptPatch {
            session_id: self.scope.session_id,
            source_id: self.scope.source_id,
            source_type: self.scope.source_type,
            epoch: self.scope.epoch,
            sequence,
            upserts,
            removals: self.removals,
        })
    }
}

impl TranscriptAggregator {
    /// Prepares upserts and guarded carry removals without modifying live state.
    ///
    /// At most 256 mutations / 1 MiB of new text and 1,024 live channel/epoch scopes
    /// are allowed. Delete an old session to release its scope/watermark capacity.
    /// At most 64 disjoint carries and 256 exact retirement guards are retained per scope.
    /// Guards compact into a monotonic floor only below every active carry boundary.
    /// Retired boundaries never reopen; carries remain partial with an empty stable prefix.
    /// Every hypothesis must match the complete supplied scope. Duplicate upsert IDs,
    /// carry reuse, invalid metadata and revision/sequence overflow fail atomically.
    pub fn prepare_patch(
        &mut self,
        scope: TranscriptScope,
        mutations: Vec<TranscriptMutation>,
    ) -> Result<PreparedTranscriptPatch<'_>> {
        self.prepare_patch_with_baselines(scope, mutations, Vec::new())
    }

    /// Stages persisted provider-final baselines inside the same atomic plan.
    ///
    /// Baselines must match a provider hypothesis's stable ID and complete scope.
    /// They are never inserted/evicted before successful persistence and commit.
    /// Missing edited baselines remain canonical when late provider text is ignored.
    /// All input text, original text and baseline stable prefixes share the 1 MiB bound.
    /// An unequal resident baseline is rejected rather than overwriting newer live state.
    pub fn prepare_patch_with_baselines(
        &mut self,
        scope: TranscriptScope,
        mutations: Vec<TranscriptMutation>,
        baselines: Vec<TranscriptSegment>,
    ) -> Result<PreparedTranscriptPatch<'_>> {
        scope.validate()?;
        require(
            mutations.len() <= MAX_MUTATIONS,
            "transcript patch exceeds 256 mutations",
        )?;
        require(
            self.patch_scopes.contains_key(&scope) || self.patch_scopes.len() < MAX_PATCH_SCOPES,
            "live transcript scope limit is 1024; delete an old session",
        )?;
        let old_scope = self.patch_scopes.get(&scope).cloned().unwrap_or_default();
        let mut next_scope = old_scope.clone();
        let mut hypotheses = Vec::new();
        let mut retiring = BTreeSet::new();
        let mut ids = BTreeSet::new();
        let mut text_bytes = 0_usize;
        for mutation in mutations {
            match mutation {
                TranscriptMutation::Upsert(hypothesis) => {
                    require(
                        scope.matches(&hypothesis),
                        "hypothesis does not match the complete patch scope",
                    )?;
                    require(
                        ids.insert(hypothesis.segment_id()),
                        "patch contains duplicate upsert IDs",
                    )?;
                    text_bytes = text_bytes.saturating_add(hypothesis.text.len());
                    require(
                        text_bytes <= MAX_PATCH_TEXT_BYTES,
                        "patch text exceeds 1 MiB",
                    )?;
                    hypotheses.push(hypothesis);
                }
                TranscriptMutation::RetireCarry { boundary_ms } => {
                    require(boundary_ms <= MAX_TIME_MS, "carry boundary exceeds 30 days")?;
                    retiring.insert(boundary_ms);
                }
            }
        }
        require(
            baselines.len() <= MAX_MUTATIONS,
            "transcript patch exceeds 256 baselines",
        )?;
        let mut staged = BTreeMap::new();
        let mut row_order = Vec::new();
        let mut baseline_ids = BTreeSet::new();
        for baseline in baselines {
            baseline.validate()?;
            require(
                baseline.state == TranscriptState::Final,
                "patch baselines must be provider-final rows",
            )?;
            require(
                baseline_ids.insert(baseline.id.clone()),
                "patch contains duplicate baseline IDs",
            )?;
            let input = hypotheses
                .iter()
                .find(|input| {
                    input.kind == HypothesisKind::Provider && input.segment_id() == baseline.id
                })
                .ok_or_else(|| {
                    crate::CoreError::Validation(
                        "baseline does not match a provider hypothesis ID".into(),
                    )
                })?;
            require(
                baseline.session_id == scope.session_id
                    && baseline.source_id == scope.source_id
                    && baseline.source_type == scope.source_type
                    && baseline.start_ms == input.start_ms,
                "baseline identity metadata does not match the patch scope",
            )?;
            text_bytes = text_bytes
                .saturating_add(baseline.text.len())
                .saturating_add(baseline.stable_prefix.len())
                .saturating_add(baseline.original_text.as_ref().map_or(0, String::len));
            require(
                text_bytes <= MAX_PATCH_TEXT_BYTES,
                "patch and baseline text exceeds 1 MiB",
            )?;
            if let Some(resident) = self.rows.get(&baseline.id) {
                require(
                    *resident == baseline,
                    "persisted baseline differs from the resident row",
                )?;
            } else {
                row_order.push(baseline.id.clone());
                staged.insert(baseline.id.clone(), baseline);
            }
        }
        let mut removals = Vec::new();
        for boundary in &retiring {
            let id = scope.carry_id(*boundary);
            if let Some(row) = self.rows.get(&id) {
                require(
                    next_scope.carries.get(boundary) == Some(&id),
                    "retirement does not target a tracked carry in this scope",
                )?;
                require(
                    row.session_id == scope.session_id
                        && row.source_id == scope.source_id
                        && row.source_type == scope.source_type
                        && row.start_ms == *boundary
                        && row.state == TranscriptState::Partial
                        && !row.edited
                        && row.original_text.is_none(),
                    "only unedited tracked partial carry rows may be retired",
                )?;
                require(
                    row.revision <= MAX_WIRE_INTEGER,
                    "carry revision exceeds the exact JavaScript integer range",
                )?;
                removals.push(RemovedCarry {
                    id,
                    revision: row.revision,
                });
                next_scope.carries.remove(boundary);
            } else {
                require(
                    !next_scope.carries.contains_key(boundary),
                    "tracked carry row is missing from live state",
                )?;
                if !next_scope.is_retired(*boundary) {
                    require(
                        next_scope
                            .carries
                            .first_key_value()
                            .is_none_or(|(active_boundary, _)| boundary < active_boundary),
                        "retirement must target an active carry or an already retired boundary",
                    )?;
                }
            }
            if next_scope
                .retired_floor
                .is_none_or(|floor| *boundary > floor)
            {
                next_scope.retired_boundaries.insert(*boundary);
            }
        }
        for hypothesis in hypotheses {
            let carry = hypothesis.kind == HypothesisKind::Carry;
            if carry {
                require(
                    !retiring.contains(&hypothesis.start_ms),
                    "a retired carry cannot be reused in the same patch",
                )?;
                // Validate malformed late carries too, rather than letting a tombstone bypass bounds.
                require(
                    hypothesis.state == TranscriptState::Partial
                        && !hypothesis.text.trim().is_empty()
                        && hypothesis
                            .end_ms
                            .is_none_or(|end| end > hypothesis.start_ms),
                    "carry must contain nonempty partial text",
                )?;
                let id = hypothesis.segment_id();
                if self.rows.contains_key(&id) {
                    require(
                        old_scope.carries.get(&hypothesis.start_ms) == Some(&id),
                        "carry ID is occupied by a non-carry row",
                    )?;
                }
                if next_scope.is_retired(hypothesis.start_ms) {
                    // Validation occurs without accepting a retired row back into live state.
                    self.prepare_hypothesis(hypothesis)?;
                    continue;
                }
                if let Some(row) = self.prepare_hypothesis(hypothesis)? {
                    next_scope.carries.insert(row.start_ms, row.id.clone());
                    row_order.push(row.id.clone());
                    staged.insert(row.id.clone(), row);
                }
            } else {
                let id = hypothesis.segment_id();
                let previous = staged.get(&id).or_else(|| self.rows.get(&id));
                if let Some(row) = self.prepare_hypothesis_with_previous(hypothesis, previous)? {
                    if !staged.contains_key(&row.id) {
                        row_order.push(row.id.clone());
                    }
                    staged.insert(row.id.clone(), row);
                }
            }
        }
        let mut rows: Vec<_> = row_order
            .into_iter()
            .filter_map(|id| staged.remove(&id))
            .collect();
        for row in &rows {
            require(
                row.revision <= MAX_WIRE_INTEGER,
                "patch revision exceeds the exact JavaScript integer range",
            )?;
        }
        self.validate_carries(&next_scope, &rows)?;
        next_scope.compact_retired_boundaries()?;
        let evictions = self.patch_evictions(&rows, &removals, &next_scope)?;
        let changed = !rows.is_empty()
            || !removals.is_empty()
            || next_scope.retired_floor != old_scope.retired_floor
            || next_scope.retired_boundaries != old_scope.retired_boundaries;
        if changed {
            next_scope.sequence = next_scope
                .sequence
                .checked_add(1)
                .filter(|sequence| *sequence <= MAX_WIRE_INTEGER)
                .ok_or_else(|| crate::CoreError::Validation("patch sequence overflow".into()))?;
        }
        let unchanged_carries = if changed {
            next_scope
                .carries
                .values()
                .filter(|id| !rows.iter().any(|row| row.id == **id))
                .filter_map(|id| self.rows.get(id).cloned())
                .collect()
        } else {
            Vec::new()
        };
        rows.sort_by_key(|row| row.state != TranscriptState::Final);
        let final_count = rows
            .iter()
            .take_while(|row| row.state == TranscriptState::Final)
            .count();
        Ok(PreparedTranscriptPatch {
            aggregator: self,
            scope,
            next_scope,
            rows,
            final_count,
            removals,
            evictions,
            unchanged_carries,
            changed,
        })
    }

    fn validate_carries(&self, scope: &ScopeState, rows: &[TranscriptSegment]) -> Result<()> {
        require(
            scope.carries.len() <= MAX_ACTIVE_CARRIES,
            "active carry limit is 64 per transcript scope",
        )?;
        let mut previous: Option<&TranscriptSegment> = None;
        for (boundary, id) in &scope.carries {
            let row = rows
                .iter()
                .find(|row| &row.id == id)
                .or_else(|| self.rows.get(id))
                .ok_or_else(|| {
                    crate::CoreError::Validation("tracked carry row is missing".into())
                })?;
            require(
                row.start_ms == *boundary
                    && row.state == TranscriptState::Partial
                    && !row.edited
                    && row.original_text.is_none()
                    && row.stable_prefix.is_empty(),
                "tracked carry must remain an unedited partial row",
            )?;
            require(
                row.end_ms.is_none_or(|end| end > row.start_ms),
                "carry time interval must be nonempty",
            )?;
            if scope.carries.len() > 1 {
                require(
                    row.end_ms.is_some(),
                    "multiple carries require known end times",
                )?;
            }
            if let Some(earlier) = previous {
                require(
                    earlier.end_ms.is_some_and(|end| end <= row.start_ms),
                    "active carry time intervals must be disjoint",
                )?;
            }
            previous = Some(row);
        }
        Ok(())
    }

    fn patch_evictions(
        &self,
        rows: &[TranscriptSegment],
        removals: &[RemovedCarry],
        next_scope: &ScopeState,
    ) -> Result<BTreeSet<String>> {
        let removed: BTreeSet<_> = removals.iter().map(|row| row.id.as_str()).collect();
        let changed: BTreeMap<_, _> = rows.iter().map(|row| (row.id.as_str(), row)).collect();
        let mut count = self.rows.len().saturating_sub(removed.len());
        let mut bytes = self.row_bytes;
        for id in &removed {
            if let Some(row) = self.rows.get(*id) {
                bytes = bytes.saturating_sub(revision_size(row));
            }
        }
        for row in rows {
            if let Some(previous) = self.rows.get(&row.id) {
                bytes = bytes.saturating_sub(revision_size(previous));
            } else {
                count += 1;
            }
            bytes += revision_size(row);
        }
        let active: BTreeSet<_> = self
            .patch_scopes
            .values()
            .flat_map(|state| state.carries.values().map(String::as_str))
            .chain(next_scope.carries.values().map(String::as_str))
            .collect();
        let mut evictions = BTreeSet::new();
        for id in self.insertion_order.iter().chain(
            rows.iter()
                .filter(|row| !self.rows.contains_key(&row.id))
                .map(|row| &row.id),
        ) {
            if count <= MAX_SEGMENTS && bytes <= MAX_CURRENT_ROW_BYTES {
                break;
            }
            if removed.contains(id.as_str()) || active.contains(id.as_str()) {
                continue;
            }
            if let Some(row) = changed
                .get(id.as_str())
                .copied()
                .or_else(|| self.rows.get(id))
            {
                count = count.saturating_sub(1);
                bytes = bytes.saturating_sub(revision_size(row));
                evictions.insert(id.clone());
            }
        }
        require(
            count <= MAX_SEGMENTS && bytes <= MAX_CURRENT_ROW_BYTES,
            "live carries exceed transcript memory capacity; delete an old session",
        )?;
        Ok(evictions)
    }
}
