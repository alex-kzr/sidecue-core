use super::Store;
use crate::error::{identifier, require};
use crate::{
    CoreError, MediaState, MeetingEvidenceExport, MeetingMedia, MeetingSummary, Result,
    SegmentEvidence, TranscriptSegment, TranscriptVersion, TranscriptVersionKind,
};
use chrono::Utc;
use rusqlite::{params, OptionalExtension, Transaction};

const MAX_MEETINGS: usize = 100;
const MAX_VERSIONS: u64 = 256;
const MAX_SEGMENT_BYTES: usize = 262_144;
const MAX_MEETING_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 262_144;

pub(super) fn initialize_schema(transaction: &Transaction<'_>, bootstrap: bool) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS meetings (
            session_id TEXT PRIMARY KEY, created_at TEXT NOT NULL, created_ms INTEGER NOT NULL,
            meaningful INTEGER NOT NULL DEFAULT 0, evidence_pinned INTEGER NOT NULL DEFAULT 0,
            text_bytes INTEGER NOT NULL DEFAULT 0, segment_count INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS meeting_media (
            session_id TEXT NOT NULL REFERENCES meetings(session_id) ON DELETE CASCADE,
            source_id TEXT NOT NULL, payload TEXT NOT NULL, PRIMARY KEY(session_id,source_id)
        );
        CREATE TABLE IF NOT EXISTS meeting_segments (
            session_id TEXT NOT NULL REFERENCES meetings(session_id) ON DELETE CASCADE,
            segment_id TEXT NOT NULL, start_ms INTEGER NOT NULL, end_ms INTEGER,
            source_id TEXT NOT NULL, original TEXT NOT NULL, current TEXT NOT NULL,
            edited INTEGER NOT NULL, version_count INTEGER NOT NULL, text_bytes INTEGER NOT NULL,
            PRIMARY KEY(session_id,segment_id)
        );
        CREATE INDEX IF NOT EXISTS meeting_segments_time ON meeting_segments(session_id,start_ms,source_id,segment_id);
        CREATE TABLE IF NOT EXISTS transcript_versions (
            session_id TEXT NOT NULL, segment_id TEXT NOT NULL, revision INTEGER NOT NULL,
            payload TEXT NOT NULL, PRIMARY KEY(session_id,segment_id,revision),
            FOREIGN KEY(session_id,segment_id) REFERENCES meeting_segments(session_id,segment_id) ON DELETE CASCADE
        );"
    )?;
    if !bootstrap {
        return Ok(());
    }
    // Existing JSON remains byte-for-byte untouched. Legacy provenance never guesses an ASR/edit time.
    let mut statement = transaction.prepare("SELECT segments.payload,sessions.created_at,sessions.created_ms FROM segments JOIN sessions ON sessions.id=segments.session_id WHERE NOT EXISTS(SELECT 1 FROM meeting_segments e WHERE e.session_id=segments.session_id AND e.segment_id=segments.id)")?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    for row in rows {
        let (json, created_at, created_ms) = row?;
        let segment: TranscriptSegment = serde_json::from_str(&json)?;
        segment.validate()?;
        transaction.execute(
            "INSERT OR IGNORE INTO meetings(session_id,created_at,created_ms) VALUES(?1,?2,?3)",
            params![segment.session_id, created_at, created_ms],
        )?;
        bootstrap_legacy(transaction, &segment)?;
    }
    Ok(())
}

fn version(
    segment: &TranscriptSegment,
    kind: TranscriptVersionKind,
    time: Option<i64>,
) -> TranscriptVersion {
    TranscriptVersion {
        session_id: segment.session_id.clone(),
        segment_id: segment.id.clone(),
        revision: segment.revision,
        kind,
        text: segment.text.clone(),
        recorded_at_ms: time,
        start_ms: segment.start_ms,
        end_ms: segment.end_ms,
        source_type: segment.source_type,
        source_id: segment.source_id.clone(),
    }
}

fn insert_version(transaction: &Transaction<'_>, value: &TranscriptVersion) -> Result<()> {
    transaction.execute("INSERT INTO transcript_versions(session_id,segment_id,revision,payload) VALUES(?1,?2,?3,?4)", params![value.session_id,value.segment_id,value.revision as i64,serde_json::to_string(value)?])?;
    Ok(())
}

fn insert_evidence(
    transaction: &Transaction<'_>,
    original: &TranscriptVersion,
    current: &TranscriptVersion,
    edited: bool,
    count: u64,
    bytes: usize,
) -> Result<()> {
    transaction.execute("INSERT INTO meeting_segments(session_id,segment_id,start_ms,end_ms,source_id,original,current,edited,version_count,text_bytes) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",params![current.session_id,current.segment_id,current.start_ms as i64,current.end_ms.map(|n| n as i64),current.source_id,serde_json::to_string(original)?,serde_json::to_string(current)?,edited,count as i64,bytes as i64])?;
    insert_version(transaction, original)?;
    if original.revision != current.revision {
        insert_version(transaction, current)?;
    }
    transaction.execute("UPDATE meetings SET text_bytes=text_bytes+?1,segment_count=segment_count+1,meaningful=MAX(meaningful,?2) WHERE session_id=?3",params![bytes as i64,edited,current.session_id])?;
    Ok(())
}

fn bootstrap_legacy(transaction: &Transaction<'_>, segment: &TranscriptSegment) -> Result<()> {
    let current = version(segment, TranscriptVersionKind::LegacyCurrent, None);
    let mut original = version(segment, TranscriptVersionKind::LegacyOriginal, None);
    original.text = segment
        .original_text
        .clone()
        .unwrap_or_else(|| segment.text.clone());
    if segment.edited {
        original.revision = 0;
    }
    let distinct = original.revision != current.revision;
    insert_evidence(
        transaction,
        &original,
        if distinct { &current } else { &original },
        segment.edited,
        if distinct { 2 } else { 1 },
        original.text.len() + if distinct { current.text.len() } else { 0 },
    )?;
    if segment.original_text.is_some() {
        transaction.execute(
            "UPDATE meetings SET meaningful=1 WHERE session_id=?1",
            [&segment.session_id],
        )?;
    }
    Ok(())
}

fn ensure_meeting(transaction: &Transaction<'_>, session_id: &str) -> Result<()> {
    let exists: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM meetings WHERE session_id=?1)",
        [session_id],
        |row| row.get(0),
    )?;
    if !exists {
        let count: usize =
            transaction.query_row("SELECT COUNT(*) FROM meetings", [], |row| row.get(0))?;
        if count >= MAX_MEETINGS {
            let removed = transaction.execute("DELETE FROM meetings WHERE session_id IN (SELECT session_id FROM meetings WHERE meaningful=0 AND evidence_pinned=0 AND NOT EXISTS(SELECT 1 FROM meeting_media WHERE meeting_media.session_id=meetings.session_id) ORDER BY created_ms,session_id LIMIT 1)",[])?;
            require(removed == 1,"meeting archive is full of protected audio, corrections or proposal evidence; export and explicitly delete a meeting before recording")?;
        }
        let now = Utc::now();
        transaction.execute(
            "INSERT INTO meetings(session_id,created_at,created_ms) VALUES(?1,?2,?3)",
            params![session_id, now.to_rfc3339(), now.timestamp_millis()],
        )?;
    }
    Ok(())
}

fn read_evidence(
    connection: &rusqlite::Connection,
    session_id: &str,
    id: &str,
) -> Result<Option<SegmentEvidence>> {
    let values: Option<(String,String,bool,u64)> = connection.query_row("SELECT original,current,edited,version_count FROM meeting_segments WHERE session_id=?1 AND segment_id=?2", params![session_id,id], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?))).optional()?;
    values
        .map(|(original, current, edited, version_count)| {
            Ok(SegmentEvidence {
                session_id: session_id.to_owned(),
                segment_id: id.to_owned(),
                original: serde_json::from_str(&original)?,
                current: serde_json::from_str(&current)?,
                edited,
                version_count,
            })
        })
        .transpose()
}

pub(super) fn record_provider(
    transaction: &Transaction<'_>,
    segment: &TranscriptSegment,
    now_ms: i64,
) -> Result<()> {
    record_version(
        transaction,
        segment,
        TranscriptVersionKind::ProviderFinal,
        now_ms,
    )
}

pub(super) fn record_manual(
    transaction: &Transaction<'_>,
    old: &TranscriptSegment,
    segment: &TranscriptSegment,
    restore: bool,
    now_ms: i64,
) -> Result<()> {
    if read_evidence(transaction, &old.session_id, &old.id)?.is_none() {
        ensure_meeting(transaction, &old.session_id)?;
        bootstrap_legacy(transaction, old)?;
    }
    record_version(
        transaction,
        segment,
        if restore {
            TranscriptVersionKind::Restore
        } else {
            TranscriptVersionKind::ManualEdit
        },
        now_ms,
    )
}

fn record_version(
    transaction: &Transaction<'_>,
    segment: &TranscriptSegment,
    kind: TranscriptVersionKind,
    now_ms: i64,
) -> Result<()> {
    ensure_meeting(transaction, &segment.session_id)?;
    let value = version(segment, kind, Some(now_ms));
    let existing = read_evidence(transaction, &segment.session_id, &segment.id)?;
    let (meeting_bytes, count, protected): (usize,usize,bool) = transaction.query_row("SELECT text_bytes,segment_count,meaningful!=0 OR evidence_pinned!=0 OR EXISTS(SELECT 1 FROM meeting_media WHERE meeting_media.session_id=meetings.session_id) FROM meetings WHERE session_id=?1",[&segment.session_id],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)))?;
    if existing.is_none()
        && !protected
        && (count >= 10_000 || meeting_bytes.saturating_add(value.text.len()) > MAX_MEETING_BYTES)
    {
        prune_plain_segments(transaction, &segment.session_id, value.text.len())?;
    }
    let meeting_bytes: usize = transaction.query_row(
        "SELECT text_bytes FROM meetings WHERE session_id=?1",
        [&segment.session_id],
        |row| row.get(0),
    )?;
    require(
        meeting_bytes.saturating_add(value.text.len()) <= MAX_MEETING_BYTES,
        "meeting evidence exceeds 16 MiB; export or delete the archive",
    )?;
    if let Some(existing) = existing {
        require(
            existing.current.source_id == value.source_id
                && existing.current.source_type == value.source_type
                && existing.current.start_ms == value.start_ms,
            "archived segment identity cannot change",
        )?;
        require(
            !(kind == TranscriptVersionKind::ProviderFinal && existing.edited),
            "archived manual correction is protected from provider updates",
        )?;
        require(
            value.revision > existing.current.revision,
            "archived transcript revision must increase",
        )?;
        require(
            existing.version_count < MAX_VERSIONS,
            "segment version ledger is full (256 versions)",
        )?;
        let bytes: usize = transaction.query_row(
            "SELECT text_bytes FROM meeting_segments WHERE session_id=?1 AND segment_id=?2",
            params![segment.session_id, segment.id],
            |row| row.get(0),
        )?;
        require(
            bytes.saturating_add(value.text.len()) <= MAX_SEGMENT_BYTES,
            "segment version text exceeds 256 KiB",
        )?;
        insert_version(transaction, &value)?;
        transaction.execute("UPDATE meeting_segments SET current=?1,edited=?2,version_count=version_count+1,text_bytes=text_bytes+?3,end_ms=?4 WHERE session_id=?5 AND segment_id=?6",params![serde_json::to_string(&value)?,segment.edited,value.text.len() as i64,value.end_ms.map(|n|n as i64),segment.session_id,segment.id])?;
        transaction.execute("UPDATE meetings SET text_bytes=text_bytes+?1,meaningful=MAX(meaningful,?2) WHERE session_id=?3",params![value.text.len() as i64,kind == TranscriptVersionKind::ManualEdit || kind == TranscriptVersionKind::Restore,segment.session_id])?;
    } else {
        let count: usize = transaction.query_row(
            "SELECT segment_count FROM meetings WHERE session_id=?1",
            [&segment.session_id],
            |row| row.get(0),
        )?;
        require(count < 10_000, "meeting evidence exceeds 10000 segments")?;
        insert_evidence(
            transaction,
            &value,
            &value,
            segment.edited,
            1,
            value.text.len(),
        )?;
    }
    Ok(())
}

fn prune_plain_segments(
    transaction: &Transaction<'_>,
    session_id: &str,
    incoming_bytes: usize,
) -> Result<()> {
    loop {
        let (bytes, count): (usize, usize) = transaction.query_row(
            "SELECT text_bytes,segment_count FROM meetings WHERE session_id=?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if count < 10_000 && bytes.saturating_add(incoming_bytes) <= MAX_MEETING_BYTES {
            return Ok(());
        }
        let candidate: Option<(String,usize)> = transaction.query_row("SELECT segment_id,text_bytes FROM meeting_segments WHERE session_id=?1 AND edited=0 ORDER BY start_ms,source_id,segment_id LIMIT 1",[session_id],|row|Ok((row.get(0)?,row.get(1)?))).optional()?;
        let (id, removed_bytes) = candidate.ok_or_else(|| {
            CoreError::Validation("meeting evidence capacity is exhausted".into())
        })?;
        transaction.execute(
            "DELETE FROM meeting_segments WHERE session_id=?1 AND segment_id=?2",
            params![session_id, id],
        )?;
        transaction.execute("UPDATE meetings SET text_bytes=text_bytes-?1,segment_count=segment_count-1 WHERE session_id=?2",params![removed_bytes as i64,session_id])?;
    }
}

impl Store {
    /// Begins a durable archive; retries preserve the original creation time.
    /// At capacity, only the oldest archive without audio, edits, restores or pins is evicted.
    pub fn begin_meeting(&self, session_id: &str) -> Result<MeetingSummary> {
        identifier(session_id, "session id")?;
        let transaction = self.connection.unchecked_transaction()?;
        ensure_meeting(&transaction, session_id)?;
        transaction.commit()?;
        self.get_meeting(session_id)?
            .ok_or_else(|| CoreError::Validation("meeting disappeared after creation".into()))
    }

    /// Conservatively protects a meeting referenced by a pending or audited proposal.
    /// Pins survive failed proposal creation and ordinary history retention; deletion remains explicit.
    pub fn pin_meeting_evidence(&self, session_id: &str) -> Result<()> {
        identifier(session_id, "session id")?;
        let changed = self.connection.execute(
            "UPDATE meetings SET evidence_pinned=1 WHERE session_id=?1",
            [session_id],
        )?;
        require(changed == 1, "proposal evidence meeting is unavailable")
    }

    /// Saves a channel manifest atomically, retaining immutable paths and monotonic sample counts.
    pub fn set_meeting_media(&self, media: &MeetingMedia) -> Result<()> {
        media.validate()?;
        let transaction = self.connection.unchecked_transaction()?;
        ensure_meeting(&transaction, &media.session_id)?;
        let old: Option<String> = transaction
            .query_row(
                "SELECT payload FROM meeting_media WHERE session_id=?1 AND source_id=?2",
                params![media.session_id, media.source_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(json) = old {
            let old: MeetingMedia = serde_json::from_str(&json)?;
            require(
                old.relative_path == media.relative_path
                    && old.source_type == media.source_type
                    && old.start_ms == media.start_ms,
                "recording path, channel and start must remain immutable",
            )?;
            require(
                media.sample_count >= old.sample_count,
                "persisted sample count cannot decrease",
            )?;
            require(
                old.state == MediaState::Recording
                    || old == *media
                    || (old.state == MediaState::Interrupted
                        && matches!(media.state, MediaState::Interrupted | MediaState::Failed)),
                "closed recording manifest cannot be rewritten",
            )?;
            require(
                media.gaps.starts_with(&old.gaps),
                "recorded gaps cannot be removed or rewritten",
            )?;
        } else {
            let count: usize = transaction.query_row(
                "SELECT COUNT(*) FROM meeting_media WHERE session_id=?1",
                [&media.session_id],
                |row| row.get(0),
            )?;
            require(
                count < 2,
                "meeting supports at most two independent audio channels",
            )?;
            let duplicate: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM meeting_media WHERE session_id=?1 AND json_extract(payload,'$.sourceType')=?2)",params![media.session_id,serde_json::to_value(media.source_type)?.as_str()],|row|row.get(0))?;
            require(!duplicate, "meeting already has this audio channel type")?;
            let reused_path: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM meeting_media WHERE session_id=?1 AND json_extract(payload,'$.relativePath')=?2)",params![media.session_id,media.relative_path],|row|row.get(0))?;
            require(
                !reused_path,
                "independent audio channels must have distinct files",
            )?;
        }
        transaction.execute("INSERT INTO meeting_media(session_id,source_id,payload) VALUES(?1,?2,?3) ON CONFLICT(session_id,source_id) DO UPDATE SET payload=excluded.payload",params![media.session_id,media.source_id,serde_json::to_string(media)?])?;
        transaction.commit()?;
        Ok(())
    }

    /// Returns meeting metadata and at most two media manifests.
    pub fn get_meeting(&self, session_id: &str) -> Result<Option<MeetingSummary>> {
        identifier(session_id, "session id")?;
        let value: Option<(String, i64, u64)> = self
            .connection
            .query_row(
                "SELECT created_at,created_ms,segment_count FROM meetings WHERE session_id=?1",
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        value
            .map(|(created_at, created_at_ms, segment_count)| {
                let mut statement = self.connection.prepare(
                    "SELECT payload FROM meeting_media WHERE session_id=?1 ORDER BY source_id",
                )?;
                let rows = statement.query_map([session_id], |row| row.get::<_, String>(0))?;
                let mut media = Vec::new();
                for row in rows {
                    let value: MeetingMedia = serde_json::from_str(&row?)?;
                    value.validate()?;
                    require(
                        value.session_id == session_id,
                        "media manifest does not match its routed meeting",
                    )?;
                    media.push(value);
                }
                Ok(MeetingSummary {
                    session_id: session_id.to_owned(),
                    created_at,
                    created_at_ms,
                    segment_count,
                    media,
                    title: super::meeting_titles::read_title(&self.connection, session_id)?,
                })
            })
            .transpose()
    }

    /// Lists at most 100 archived meetings, using bounded offset pagination.
    pub fn list_meetings(&self, limit: usize, offset: usize) -> Result<Vec<MeetingSummary>> {
        require(
            (1..=100).contains(&limit) && offset <= 100,
            "meeting page exceeds bounds",
        )?;
        let mut statement = self.connection.prepare("SELECT session_id FROM meetings ORDER BY created_ms DESC,session_id LIMIT ?1 OFFSET ?2")?;
        let rows = statement.query_map(params![limit as i64, offset as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut meetings = Vec::new();
        for row in rows {
            if let Some(meeting) = self.get_meeting(&row?)? {
                meetings.push(meeting);
            }
        }
        Ok(meetings)
    }

    /// Retrieves original/current comparison by routed identity, including expired display history.
    pub fn get_segment_evidence(
        &self,
        session_id: &str,
        segment_id: &str,
    ) -> Result<Option<SegmentEvidence>> {
        identifier(session_id, "session id")?;
        identifier(segment_id, "segment id")?;
        read_evidence(&self.connection, session_id, segment_id)
    }

    /// Lists immutable versions strictly after the cursor, bounded to 64 rows and 256 KiB.
    /// Cursor zero includes a reconstructed original at revision zero on the first page.
    /// Such legacy first pages require at least two rows so the cursor can advance.
    pub fn list_transcript_versions(
        &self,
        session_id: &str,
        segment_id: &str,
        after_revision: u64,
        limit: usize,
    ) -> Result<Vec<TranscriptVersion>> {
        identifier(session_id, "session id")?;
        identifier(segment_id, "segment id")?;
        require(
            (1..=64).contains(&limit) && after_revision <= i64::MAX as u64,
            "version page exceeds bounds",
        )?;
        if after_revision == 0 && limit == 1 {
            let legacy_original: bool = self.connection.query_row("SELECT EXISTS(SELECT 1 FROM transcript_versions WHERE session_id=?1 AND segment_id=?2 AND revision=0)",params![session_id,segment_id],|row|row.get(0))?;
            require(
                !legacy_original,
                "legacy first version page must request at least two rows to advance its cursor",
            )?;
        }
        let mut statement = self.connection.prepare("SELECT payload FROM transcript_versions WHERE session_id=?1 AND segment_id=?2 AND (revision>?3 OR (?3=0 AND revision=0)) ORDER BY revision LIMIT ?4")?;
        let rows = statement.query_map(
            params![session_id, segment_id, after_revision as i64, limit as i64],
            |row| row.get::<_, String>(0),
        )?;
        let mut values = Vec::new();
        let mut bytes: usize = 2;
        for row in rows {
            let json = row?;
            let size = json.len() + usize::from(!values.is_empty());
            if bytes.saturating_add(size) > MAX_RESPONSE_BYTES {
                break;
            }
            bytes += size;
            values.push(serde_json::from_str(&json)?);
        }
        Ok(values)
    }

    /// Reads a bounded chronological audio fragment (up to 120 seconds and 128 rows).
    pub fn list_meeting_fragments(
        &self,
        session_id: &str,
        start_ms: u64,
        end_ms: u64,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<SegmentEvidence>> {
        identifier(session_id, "session id")?;
        require(
            end_ms >= start_ms
                && end_ms <= crate::model::MAX_TIME_MS
                && end_ms - start_ms <= 120_000,
            "evidence fragment must fit 120 seconds",
        )?;
        self.evidence_page(session_id, Some((start_ms, end_ms)), offset, limit)
    }

    fn evidence_page(
        &self,
        session_id: &str,
        window: Option<(u64, u64)>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<SegmentEvidence>> {
        require(
            (1..=128).contains(&limit) && offset <= 10_000,
            "evidence page exceeds bounds",
        )?;
        let (start, end) = window.unwrap_or((0, crate::model::MAX_TIME_MS));
        let mut statement = self.connection.prepare("SELECT segment_id FROM meeting_segments WHERE session_id=?1 AND start_ms<=?3 AND COALESCE(end_ms,start_ms)>=?2 ORDER BY start_ms,source_id,segment_id LIMIT ?4 OFFSET ?5")?;
        let rows = statement.query_map(
            params![
                session_id,
                start as i64,
                end as i64,
                limit as i64,
                offset as i64
            ],
            |row| row.get::<_, String>(0),
        )?;
        let mut values = Vec::new();
        let mut bytes: usize = 2;
        for row in rows {
            if let Some(value) = self.get_segment_evidence(session_id, &row?)? {
                let size = serde_json::to_vec(&value)?.len() + usize::from(!values.is_empty());
                if bytes.saturating_add(size) > MAX_RESPONSE_BYTES {
                    break;
                }
                bytes += size;
                values.push(value);
            }
        }
        Ok(values)
    }

    /// Exports one bounded page; callers use `next_offset` until the archive is exhausted.
    pub fn export_meeting_evidence(
        &self,
        session_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<MeetingEvidenceExport> {
        let meeting = self
            .get_meeting(session_id)?
            .ok_or_else(|| CoreError::Validation("unknown meeting".into()))?;
        let segments = self.evidence_page(session_id, None, offset, limit)?;
        let next = offset + segments.len();
        Ok(MeetingEvidenceExport {
            next_offset: if next < meeting.segment_count as usize {
                Some(next)
            } else {
                None
            },
            meeting,
            segments,
        })
    }

    /// Marks unfinished audio manifests interrupted without fabricating file completion.
    pub fn recover_interrupted_meetings(&self) -> Result<usize> {
        let transaction = self.connection.unchecked_transaction()?;
        let mut statement = transaction.prepare(
            "SELECT payload FROM meeting_media WHERE json_extract(payload,'$.state')='recording'",
        )?;
        let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
        let mut changed = 0;
        for row in rows {
            let mut media: MeetingMedia = serde_json::from_str(&row?)?;
            media.state = MediaState::Interrupted;
            media.error = Some("Recording interrupted before finalization".into());
            transaction.execute(
                "UPDATE meeting_media SET payload=?1 WHERE session_id=?2 AND source_id=?3",
                params![
                    serde_json::to_string(&media)?,
                    media.session_id,
                    media.source_id
                ],
            )?;
            changed += 1;
        }
        drop(statement);
        transaction.commit()?;
        Ok(changed)
    }

    /// Explicitly deletes archive evidence and returns media manifests for desktop file cleanup.
    /// Ordinary history retention does not delete this archive or its files.
    pub fn delete_meeting(&self, session_id: &str) -> Result<Vec<MeetingMedia>> {
        let media = self
            .get_meeting(session_id)?
            .map_or_else(Vec::new, |meeting| meeting.media);
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute("DELETE FROM meetings WHERE session_id=?1", [session_id])?;
        transaction.execute("DELETE FROM sessions WHERE id=?1", [session_id])?;
        transaction.execute(
            "DELETE FROM session_dictionary_configs WHERE session_id=?1",
            [session_id],
        )?;
        transaction.commit()?;
        Ok(media)
    }
}
