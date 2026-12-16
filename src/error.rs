//! Common error type for the tsql-util tool crate.

/// Errors returned by all public functions of this crate.
#[derive(thiserror::Error, Debug)]
pub enum ToolError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("toml error: {0}")]
    Toml(String),

    #[error("unsupported description schema version: {found}")]
    UnsupportedVersion { found: String },

    #[error("engine mismatch: {0}")]
    EngineMismatch(String),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("path escape rejected: {0}")]
    PathEscape(String),

    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("database error: {0}")]
    Db(String),

    #[error("formatter error: {0}")]
    Formatter(String),

    #[error("other error: {0}")]
    Other(String),
}
