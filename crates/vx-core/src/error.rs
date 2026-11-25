use thiserror::Error;

/// Fail-closed error type shared across every crate in Universal VXScribe.
#[derive(Debug, Error)]
pub enum VxError {
    #[error("configuration error: {0}")]
    Config(String),

    #[error("missing credential for {provider}: {detail}")]
    MissingCredential { provider: String, detail: String },

    #[error("authentication failed for {provider}: {detail}")]
    Auth { provider: String, detail: String },

    #[error("audio capture error: {0}")]
    Audio(String),

    #[error("audio encoding error: {0}")]
    Encode(String),

    #[error("meeting detection error: {0}")]
    Detection(String),

    #[error("provider {provider} request failed: {detail}")]
    Provider { provider: String, detail: String },

    #[error("cloud sync error ({service}): {detail}")]
    Cloud { service: String, detail: String },

    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("filesystem I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("invalid state or input: {0}")]
    InvalidInput(String),

    /// Refused for a reason the user can act on; the text is shown as is.
    #[error("{0}")]
    Refused(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("not yet implemented in subsystem {subsystem}: {feature}")]
    NotImplemented {
        subsystem: &'static str,
        feature: &'static str,
    },
}

pub type VxResult<T> = Result<T, VxError>;
