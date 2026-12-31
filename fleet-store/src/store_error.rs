use core::fmt;
use fleet_core::{ClientStoreErrorKind, RuntimeStoreErrorKind};

/// An error returned by the store.
#[derive(Debug)]
pub enum StoreError {
    /// A referenced blob does not exist.
    BlobNotFound,
    /// The caller cannot access the blob.
    BlobDenied,
    /// A blob or upload exceeds a resource limit.
    BlobTooLarge,
    /// The blob is invalid or corrupt.
    InvalidBlob,
    /// The operating system could not generate an ID.
    Random(getrandom::Error),
    /// The upload is absent or expired.
    UploadNotFound,
    /// The upload offset or state does not match the request.
    UploadConflict,
    /// The resource changed since the caller read it.
    PreconditionFailed,
    /// The operation conflicts with the stored state.
    Conflict(&'static str),
    /// An idempotency key was reused for a different request.
    IdempotencyConflict,
    /// A skill file breaks a rule of skills.
    InvalidSkill(String),
    /// The agent does not exist.
    AgentNotFound,
    /// The caller cannot access the agent.
    AgentDenied,
    /// The driving tool call is absent or closing.
    ScopeClosed,
    /// The receipts and state of a driving call exceed their budget.
    BudgetExceeded,
    /// Another unresolved tool call holds the task handle.
    TaskHandleInUse,
    /// The message does not exist.
    MessageNotFound,
    /// The message was consumed or withdrawn or does not exist.
    MessageNotPending,
    /// The message is no longer stashed or does not exist.
    MessageNotStashed,
    /// The caller cannot access the message.
    MessageDenied,
    /// The requested revision is ahead of the agent.
    InvalidRevision,
    /// The database format is not supported.
    UnsupportedFormat,
    /// The store worker stopped.
    Closed,
    /// A database operation failed.
    Database(redb::Error),
    /// A stored record could not be encoded or decoded.
    Encoding(serde_json::Error),
    /// A host SQLite operation failed.
    #[cfg(feature = "databases")]
    Sqlite(rusqlite::Error),
    /// A store directory or worker operation failed.
    Io(std::io::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlobNotFound => f.write_str("blob not found"),
            Self::BlobDenied => f.write_str("blob access denied"),
            Self::BlobTooLarge => f.write_str("blob or upload limit exceeded"),
            Self::InvalidBlob => f.write_str("invalid or corrupt blob"),
            Self::Random(_) => f.write_str("could not generate random ID"),
            Self::UploadNotFound => f.write_str("upload not found or expired"),
            Self::UploadConflict => f.write_str("upload offset or state changed"),
            Self::PreconditionFailed => f.write_str("resource changed"),
            Self::Conflict(message) => f.write_str(message),
            Self::IdempotencyConflict => f.write_str("idempotency conflict"),
            Self::InvalidSkill(message) => f.write_str(message),
            Self::AgentNotFound => f.write_str("agent not found"),
            Self::AgentDenied => f.write_str("agent access denied"),
            Self::ScopeClosed => f.write_str("agent scope closed"),
            Self::BudgetExceeded => f.write_str("tool access budget exceeded"),
            Self::TaskHandleInUse => f.write_str("task handle in use by another tool call"),
            Self::MessageNotFound => f.write_str("message not found"),
            Self::MessageNotPending => f.write_str("message not pending"),
            Self::MessageNotStashed => f.write_str("message not stashed"),
            Self::MessageDenied => f.write_str("message access denied"),
            Self::InvalidRevision => f.write_str("invalid revision"),
            Self::UnsupportedFormat => f.write_str("unsupported database format"),
            Self::Closed => f.write_str("store worker stopped"),
            Self::Database(_) => f.write_str("database operation failed"),
            Self::Encoding(_) => f.write_str("record encoding failed"),
            #[cfg(feature = "databases")]
            Self::Sqlite(_) => f.write_str("database file operation failed"),
            Self::Io(_) => f.write_str("store I/O failed"),
        }
    }
}

impl core::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Encoding(error) => Some(error),
            #[cfg(feature = "databases")]
            Self::Sqlite(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Random(error) => Some(error),
            _ => None,
        }
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(error: serde_json::Error) -> Self {
        Self::Encoding(error)
    }
}

impl From<redb::Error> for StoreError {
    fn from(error: redb::Error) -> Self {
        Self::Database(error)
    }
}

impl fleet_core::Error<RuntimeStoreErrorKind> for StoreError {
    fn kind(&self) -> RuntimeStoreErrorKind {
        match self {
            Self::Conflict(_) | Self::AgentNotFound => RuntimeStoreErrorKind::Conflict,
            _ => RuntimeStoreErrorKind::Other,
        }
    }
}

impl fleet_core::Error<ClientStoreErrorKind> for StoreError {
    fn kind(&self) -> ClientStoreErrorKind {
        match self {
            Self::Conflict(_)
            | Self::PreconditionFailed
            | Self::MessageNotPending
            | Self::MessageNotStashed
            | Self::BlobNotFound
            | Self::InvalidBlob
            | Self::BlobTooLarge
            | Self::BlobDenied => ClientStoreErrorKind::Conflict,
            Self::IdempotencyConflict => ClientStoreErrorKind::IdempotencyConflict,
            Self::AgentNotFound => ClientStoreErrorKind::AgentNotFound,
            _ => ClientStoreErrorKind::Other,
        }
    }
}

impl From<redb::DatabaseError> for StoreError {
    fn from(error: redb::DatabaseError) -> Self {
        Self::Database(error.into())
    }
}

impl From<redb::TransactionError> for StoreError {
    fn from(error: redb::TransactionError) -> Self {
        Self::Database(error.into())
    }
}

impl From<redb::TableError> for StoreError {
    fn from(error: redb::TableError) -> Self {
        Self::Database(error.into())
    }
}

impl From<redb::StorageError> for StoreError {
    fn from(error: redb::StorageError) -> Self {
        Self::Database(error.into())
    }
}

impl From<redb::CommitError> for StoreError {
    fn from(error: redb::CommitError) -> Self {
        Self::Database(error.into())
    }
}
