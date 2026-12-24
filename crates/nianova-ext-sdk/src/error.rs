//! Error types shared across the Nianova extension contract.

use thiserror::Error;

/// Unified error type returned by extension contracts and host services.
#[derive(Debug, Error)]
pub enum NianovaError {
    /// Caller supplied an invalid argument or violated a domain invariant.
    #[error("invalid input: {0}")]
    InvalidInput(String),

    /// A logical identifier, namespace, or storage key failed validation.
    #[error("invalid key: {0}")]
    InvalidKey(String),

    /// Extension attempted an operation without the required permission.
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// Requested resource, command, or extension was not found.
    #[error("not found: {0}")]
    NotFound(String),

    /// Registration or state transition conflicted with an existing entry.
    #[error("conflict: {0}")]
    Conflict(String),

    /// Extension targets an unsupported SDK API version.
    #[error("incompatible extension API version: expected {expected}, got {actual}")]
    IncompatibleApiVersion { expected: u32, actual: u32 },

    /// An entry with the same identifier is already registered.
    #[error("already registered: {0}")]
    AlreadyRegistered(String),

    /// Underlying filesystem or I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Persistence or storage backend failure.
    #[error("storage error: {0}")]
    Storage(String),

    /// Platform integration failure.
    #[error("platform error: {0}")]
    Platform(String),

    /// Uncategorized error.
    #[error("{0}")]
    Other(String),
}

/// Convenience result alias using [`NianovaError`].
pub type Result<T> = std::result::Result<T, NianovaError>;
