//! Durable single-flight meeting naming and bounded text-only request snapshots.
use super::Store;
use crate::error::{identifier, require};
use crate::{
    validate_meeting_title, validate_model_identifier, CoreError, MeetingSummary, MeetingTitleJob,
    MeetingTitleMetadata, MeetingTitleOrigin, MeetingTitleStatus, Result,
};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};

const MAX_CONTEXT_BYTES: usize = 16 * 1024;
const MAX_CONTEXT_SEGMENTS: usize = 96;

pub(super) fn initialize_schema(transaction: &Transaction<'_>) -> Result<()> {
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS meeting_titles (
            session_id TEXT PRIMARY KEY REFERENCES meetings(session_id) ON DELETE CASCADE,
            payload TEXT NOT NULL, job TEXT
        );",
    )?;
    Ok(())
}

pub(super) fn read_title(
    connection: &Connection,
    session_id: &str,
) -> Result<MeetingTitleMetadata> {
    let payload: Option<String> = connection
        .query_row(
            "SELECT payload FROM meeting_titles WHERE session_id=?1",
            [session_id],
            |row| row.get(0),
        )
        .optional()?;
    payload.map_or_else(
        || Ok(MeetingTitleMetadata::default()),
        |json| Ok(serde_json::from_str(&json)?),
    )
}

fn ensure_existing(connection: &Connection, session_id: &str) -> Result<()> {
    identifier(session_id, "session id")?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM meetings WHERE session_id=?1)",
        [session_id],
        |row| row.get(0),
    )?;
    require(exists, "unknown meeting")
}

fn write_title(
    transaction: &Transaction<'_>,
    session_id: &str,
    title: &MeetingTitleMetadata,
    job: Option<&MeetingTitleJob>,
) -> Result<()> {
    // The independent name revision intentionally stays stable while a job is
    // pending. A separate durable lifecycle clock orders late queued/running
    // acknowledgements against terminal events even after request_id is cleared.
    let current = read_title(transaction, session_id)?;
    let mut persisted = title.clone();
    persisted.state_revision = current
        .state_revision
        .checked_add(1)
        .ok_or_else(|| CoreError::Validation("meeting title state revision overflow".into()))?;
    // Foreign key ownership prevents late tasks from resurrecting deleted meetings.
    transaction.execute(
        "INSERT INTO meeting_titles(session_id,payload,job) VALUES(?1,?2,?3)
         ON CONFLICT(session_id) DO UPDATE SET payload=excluded.payload,job=excluded.job",
        params![
            session_id,
            serde_json::to_string(&persisted)?,
            job.map(serde_json::to_string).transpose()?
        ],
    )?;
    Ok(())
}

fn active(title: &MeetingTitleMetadata, request_id: &str) -> bool {
    title.origin != MeetingTitleOrigin::Manual
        && title.request_id.as_deref() == Some(request_id)
        && matches!(
            title.status,
            MeetingTitleStatus::Queued | MeetingTitleStatus::Running
        )
}

fn increment_revision(title: &mut MeetingTitleMetadata) -> Result<()> {
    require(
        title.revision < i64::MAX as u64,
        "meeting title revision exceeds SQLite bounds",
    )?;
    title.revision += 1;
    Ok(())
}

fn prefix_at_boundary(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn context_job(
    connection: &Connection,
    session_id: &str,
    revision: u64,
    model: Option<&str>,
) -> Result<Option<MeetingTitleJob>> {
    // Scan bounded archive text without keeping it in memory. Unicode whitespace
    // is filtered before sampling, so blank rows cannot hide a real closing remark.
    let mut eligible = Vec::new();
    let mut statement = connection.prepare(
        "SELECT segment_id,json_extract(current,'$.text') FROM meeting_segments WHERE session_id=?1
         ORDER BY start_ms,source_id,segment_id",
    )?;
    let rows = statement.query_map([session_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, text) = row?;
        if !text.trim().is_empty() {
            eligible.push(id);
        }
        require(
            eligible.len() <= 10_000,
            "meeting naming exceeds 10000 transcript rows",
        )?;
    }
    let count = eligible.len();
    if count == 0 {
        return Ok(None);
    }
    let selected_count = count.min(MAX_CONTEXT_SEGMENTS);
    // Equal quotas ensure a long opening cannot crowd out middle and closing evidence.
    let quota = MAX_CONTEXT_BYTES / selected_count - 1;
    let mut context = String::with_capacity(MAX_CONTEXT_BYTES);
    let mut included = 0;
    let mut truncated = count > selected_count;
    let mut statement = connection.prepare(
        "SELECT json_extract(current,'$.text') FROM meeting_segments WHERE session_id=?1 AND segment_id=?2",
    )?;
    for index in 0..selected_count {
        let offset = if selected_count == 1 {
            0
        } else {
            index * (count - 1) / (selected_count - 1)
        };
        let current: String =
            statement.query_row(params![session_id, eligible[offset]], |row| row.get(0))?;
        let text = current.trim();
        let excerpt = prefix_at_boundary(text, quota);
        truncated |= excerpt.len() < text.len();
        if included > 0 {
            context.push('\n');
        }
        context.push_str(excerpt);
        included += 1;
    }
    if context.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(MeetingTitleJob {
        session_id: session_id.to_owned(),
        request_id: uuid::Uuid::new_v4().to_string(),
        expected_title_revision: revision,
        model: model.map(str::to_owned),
        context,
        segment_count: count as u64,
        included_segment_count: included,
        truncated,
    }))
}

impl Store {
    /// Records successful meeting completion once, after capture and persistence finish.
    /// Does not queue a job, name historical meetings, or alter transcript/audio evidence.
    pub fn finish_meeting(&self, session_id: &str) -> Result<MeetingSummary> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        ensure_existing(&transaction, session_id)?;
        let recording: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM meeting_media WHERE session_id=?1 AND json_extract(payload,'$.state')='recording')", [session_id], |row| row.get(0))?;
        require(!recording, "meeting recording has not finished")?;
        let mut title = read_title(&transaction, session_id)?;
        if title.ended_at_ms.is_none() {
            title.ended_at_ms = Some(Utc::now().timestamp_millis());
            let job: Option<String> = transaction
                .query_row(
                    "SELECT job FROM meeting_titles WHERE session_id=?1",
                    [session_id],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            let job: Option<MeetingTitleJob> =
                job.map(|json| serde_json::from_str(&json)).transpose()?;
            write_title(&transaction, session_id, &title, job.as_ref())?;
        }
        transaction.commit()?;
        self.get_meeting(session_id)?
            .ok_or_else(|| CoreError::Validation("unknown meeting".into()))
    }

    /// Applies a manual one-line name with independent revision CAS and cancels any AI token.
    /// The named archive becomes protected from ordinary provider-only capacity rollover.
    pub fn rename_meeting(
        &self,
        session_id: &str,
        name: &str,
        expected_title_revision: u64,
    ) -> Result<MeetingSummary> {
        validate_meeting_title(name)?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        ensure_existing(&transaction, session_id)?;
        let mut title = read_title(&transaction, session_id)?;
        if title.revision != expected_title_revision {
            return Err(CoreError::MeetingTitleRevisionConflict {
                session_id: session_id.to_owned(),
                expected: expected_title_revision,
                current: title.revision,
            });
        }
        title.text = Some(name.trim().to_owned());
        title.origin = MeetingTitleOrigin::Manual;
        increment_revision(&mut title)?;
        title.status = MeetingTitleStatus::Completed;
        title.request_id = None;
        title.error = None;
        write_title(&transaction, session_id, &title, None)?;
        transaction.execute(
            "UPDATE meetings SET meaningful=1 WHERE session_id=?1",
            [session_id],
        )?;
        transaction.commit()?;
        self.get_meeting(session_id)?
            .ok_or_else(|| CoreError::Validation("unknown meeting".into()))
    }

    /// Queues one text-only request. Automatic requests require a newly finished, idle meeting.
    /// Explicit requests can name an inactive legacy meeting or retry terminal attempts.
    /// Manual names always win, and recording audio prevents explicit historical completion.
    pub fn request_meeting_title(
        &self,
        session_id: &str,
        model: Option<&str>,
        explicit: bool,
    ) -> Result<Option<MeetingTitleJob>> {
        if let Some(model) = model {
            validate_model_identifier(model)?;
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        ensure_existing(&transaction, session_id)?;
        let mut title = read_title(&transaction, session_id)?;
        if title.origin == MeetingTitleOrigin::Manual
            || matches!(
                title.status,
                MeetingTitleStatus::Queued | MeetingTitleStatus::Running
            )
            || (!explicit
                && (title.status != MeetingTitleStatus::Idle || title.ended_at_ms.is_none()))
        {
            return Ok(None);
        }
        let recording: bool = transaction.query_row("SELECT EXISTS(SELECT 1 FROM meeting_media WHERE session_id=?1 AND json_extract(payload,'$.state')='recording')", [session_id], |row| row.get(0))?;
        require(!recording, "meeting recording has not finished")?;
        if explicit && title.ended_at_ms.is_none() {
            title.ended_at_ms = Some(Utc::now().timestamp_millis());
        }
        let job = context_job(&transaction, session_id, title.revision, model)?;
        title.model = model.map(str::to_owned);
        title.error = None;
        title.request_id = job.as_ref().map(|job| job.request_id.clone());
        title.status = if job.is_some() {
            MeetingTitleStatus::Queued
        } else {
            MeetingTitleStatus::Skipped
        };
        write_title(&transaction, session_id, &title, job.as_ref())?;
        transaction.commit()?;
        Ok(job)
    }

    /// Atomically claims one queued job; repeated workers cannot claim the same request.
    pub fn claim_meeting_title(&self, session_id: &str, request_id: &str) -> Result<bool> {
        identifier(session_id, "session id")?;
        identifier(request_id, "request id")?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut title = read_title(&transaction, session_id)?;
        if !active(&title, request_id) || title.status != MeetingTitleStatus::Queued {
            return Ok(false);
        }
        let job: String = transaction.query_row(
            "SELECT job FROM meeting_titles WHERE session_id=?1",
            [session_id],
            |row| row.get(0),
        )?;
        let job: MeetingTitleJob = serde_json::from_str(&job)?;
        title.status = MeetingTitleStatus::Running;
        write_title(&transaction, session_id, &title, Some(&job))?;
        transaction.commit()?;
        Ok(true)
    }

    /// Checks whether a queued/running request still owns the meeting name.
    pub fn is_meeting_title_request_current(
        &self,
        session_id: &str,
        request_id: &str,
    ) -> Result<bool> {
        identifier(session_id, "session id")?;
        identifier(request_id, "request id")?;
        Ok(active(
            &read_title(&self.connection, session_id)?,
            request_id,
        ))
    }

    /// Accepts a claimed AI result only for the current token and unchanged name revision.
    /// Late responses after manual rename, deletion, retry or startup recovery are ignored.
    pub fn complete_meeting_title(
        &self,
        session_id: &str,
        request_id: &str,
        expected_revision: u64,
        name: &str,
    ) -> Result<Option<MeetingSummary>> {
        identifier(session_id, "session id")?;
        identifier(request_id, "request id")?;
        validate_meeting_title(name)?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut title = read_title(&transaction, session_id)?;
        if !active(&title, request_id)
            || title.status != MeetingTitleStatus::Running
            || title.revision != expected_revision
        {
            return Ok(None);
        }
        title.text = Some(name.trim().to_owned());
        title.origin = MeetingTitleOrigin::Ai;
        increment_revision(&mut title)?;
        title.status = MeetingTitleStatus::Completed;
        title.request_id = None;
        title.error = None;
        write_title(&transaction, session_id, &title, None)?;
        transaction.commit()?;
        self.get_meeting(session_id)
    }

    /// Records a bounded application-owned failure without blocking meeting evidence access.
    pub fn fail_meeting_title(
        &self,
        session_id: &str,
        request_id: &str,
        safe_error: &str,
    ) -> Result<Option<MeetingSummary>> {
        identifier(session_id, "session id")?;
        identifier(request_id, "request id")?;
        require(
            !safe_error.trim().is_empty()
                && safe_error.len() <= 512
                && !safe_error.chars().any(char::is_control),
            "meeting naming diagnostic must contain 1..512 bytes without controls",
        )?;
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut title = read_title(&transaction, session_id)?;
        if !active(&title, request_id) {
            return Ok(None);
        }
        title.status = MeetingTitleStatus::Failed;
        title.request_id = None;
        title.error = Some(safe_error.to_owned());
        write_title(&transaction, session_id, &title, None)?;
        transaction.commit()?;
        self.get_meeting(session_id)
    }

    pub(super) fn recover_meeting_title_jobs(&self) -> Result<usize> {
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let mut statement = transaction.prepare("SELECT session_id,payload FROM meeting_titles WHERE json_extract(payload,'$.status') IN ('queued','running')")?;
        let rows = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut changed = 0;
        for row in rows {
            let (session_id, json) = row?;
            let mut title: MeetingTitleMetadata = serde_json::from_str(&json)?;
            title.status = MeetingTitleStatus::Interrupted;
            title.request_id = None;
            title.error = Some("Naming interrupted; retry explicitly".into());
            write_title(&transaction, &session_id, &title, None)?;
            changed += 1;
        }
        drop(statement);
        transaction.commit()?;
        Ok(changed)
    }
}
