use thiserror::Error;

/// Unified error type for all `openo1-storage` operations.
#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("not found: {entity} '{id}'")]
    NotFound { entity: &'static str, id: String },

    #[error("conflict on {entity} '{id}': {reason}")]
    Conflict {
        entity: &'static str,
        id: String,
        reason: String,
    },

    #[error("locked {entity} '{id}': {reason}")]
    Locked {
        entity: &'static str,
        id: String,
        reason: String,
    },

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("secret protection error: {0}")]
    Secret(String),

    #[error("integrity mismatch for '{id}': expected {expected}, actual {actual}")]
    IntegrityMismatch {
        id: String,
        expected: String,
        actual: String,
    },

    #[error("migration checksum mismatch at version {version} ({name})")]
    MigrationMismatch { version: i64, name: String },

    #[error("storage engine closed")]
    EngineClosed,
}

pub type StorageResult<T> = Result<T, StorageError>;
