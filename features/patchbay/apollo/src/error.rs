//! Adapter error type.

use patchbay::device::DeviceError;
use thiserror::Error;

/// Everything that can go wrong talking to a UA Mixer Engine.
#[derive(Debug, Error)]
pub enum ApolloError {
    /// Socket-level failure.
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    /// JSON that didn't parse.
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    /// A message of the wrong shape.
    #[error("protocol: {0}")]
    Protocol(String),
    /// No reply within the request timeout.
    #[error("`{command}` timed out")]
    Timeout {
        /// The command that timed out.
        command: String,
    },
    /// The engine answered `{"path":…,"error":…}`.
    #[error("engine refused `{path}`: {reason}")]
    Refused {
        /// The path it refused.
        path: String,
        /// Its reason.
        reason: String,
    },
    /// The connection is closed.
    #[error("connection closed")]
    Closed,
    /// Nothing found: no engine answered, or none has the unit asked for.
    #[error("no Apollo found: {0}")]
    NotFound(String),
    /// A caller-supplied value is out of range or malformed.
    #[error("invalid argument: {0}")]
    Invalid(String),
    /// A write was sent but the read-back disagrees.
    #[error("write not confirmed by read-back: {0}")]
    NotConfirmed(String),
}

/// Crate-wide result alias.
pub type Result<T, E = ApolloError> = std::result::Result<T, E>;

impl From<ApolloError> for DeviceError {
    fn from(e: ApolloError) -> Self {
        match e {
            ApolloError::Io(e) => Self::Transport(e.to_string()),
            ApolloError::Closed => Self::Offline,
            ApolloError::Timeout { command } => Self::Timeout(command),
            ApolloError::Invalid(reason) => Self::InvalidValue {
                target: String::new(),
                reason,
            },
            ApolloError::NotFound(what) => Self::Transport(format!("no Apollo found: {what}")),
            e @ (ApolloError::Json(_)
            | ApolloError::Protocol(_)
            | ApolloError::Refused { .. }
            | ApolloError::NotConfirmed(_)) => Self::Protocol(e.to_string()),
        }
    }
}
