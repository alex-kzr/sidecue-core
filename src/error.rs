use thiserror::Error;

/// Recoverable validation, serialization or storage failure.
#[derive(Debug, Error)]
pub enum CoreError {
    /// A dataset editor used an obsolete user revision.
    #[error("training item {item_id} changed from revision {expected} to {current}; reload before editing")]
    TrainingRevisionConflict {
        /// Training prompt UUID.
        item_id: String,
        /// User revision displayed by the editor.
        expected: u64,
        /// Current durable user revision.
        current: u64,
    },
    /// A manual rename targeted an obsolete independent meeting-name revision.
    #[error("meeting {session_id} title changed from revision {expected} to {current}; reload before editing")]
    MeetingTitleRevisionConflict {
        /// Capture session ID.
        session_id: String,
        /// Name revision displayed by the editor.
        expected: u64,
        /// Current persisted name revision.
        current: u64,
    },
    /// Input exceeds a bound or violates a domain invariant.
    #[error("invalid input: {0}")]
    Validation(String),
    /// A terminology editor or replacement import used an obsolete dictionary revision.
    #[error("dictionary {dictionary_id} changed from revision {expected} to {current}; reload before editing")]
    DictionaryRevisionConflict {
        /// Stable dictionary ID.
        dictionary_id: String,
        /// Revision previously shown to the editor.
        expected: u32,
        /// Revision currently persisted in SQLite.
        current: u32,
    },
    /// A manual edit targeted a segment revision that has already changed.
    #[error(
        "segment {segment_id} changed from revision {expected} to {current}; reload before editing"
    )]
    RevisionConflict {
        /// Stable segment ID.
        segment_id: String,
        /// Revision displayed by the editor.
        expected: u64,
        /// Current backend revision.
        current: u64,
    },
    /// A selected segment does not exist in the requested session.
    #[error("selected segment does not exist in this session: {0}")]
    UnknownSegment(String),
    /// The UI selected a revision that was never received or has been evicted.
    #[error(
        "selected revision is unavailable; select the text again: {segment_id} revision {revision}"
    )]
    UnknownRevision {
        /// Selected row ID.
        segment_id: String,
        /// Selected revision.
        revision: u64,
    },
    /// An immutable snapshot ID has already been persisted.
    #[error("snapshot already exists: {0}")]
    SnapshotExists(String),
    /// SQLite rejected the operation.
    #[error("storage error: {0}")]
    Storage(#[from] rusqlite::Error),
    /// Stored or incoming JSON could not be serialized.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Result returned by core operations.
pub type Result<T> = std::result::Result<T, CoreError>;

pub(crate) fn require(condition: bool, reason: &str) -> Result<()> {
    if condition {
        Ok(())
    } else {
        Err(CoreError::Validation(reason.to_owned()))
    }
}

pub(crate) fn identifier(value: &str, name: &str) -> Result<()> {
    require(
        !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control),
        &format!("{name} must contain 1..256 bytes without control characters"),
    )
}
