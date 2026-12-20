use thiserror::Error;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("invalid url: {0}")]
    Url(#[from] url::ParseError),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("download not found: {0}")]
    NotFound(String),

    #[error("queue not found: {0}")]
    QueueNotFound(String),

    #[error("server returned unexpected status {status}: {message}")]
    HttpStatus { status: u16, message: String },

    #[error("rate limited by host (retry after {retry_after_secs:?}s)")]
    RateLimited { retry_after_secs: Option<u64> },

    #[error("remote resource changed during download")]
    RemoteChanged,

    #[error("download paused")]
    Paused,

    #[error("duplicate url (already exists as {existing_id})")]
    DuplicateUrl { existing_id: String },

    #[error("insufficient disk space (need {required} bytes, {available} bytes free)")]
    InsufficientDiskSpace { required: u64, available: u64 },

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;
