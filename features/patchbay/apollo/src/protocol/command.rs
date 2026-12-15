//! Commands, client → engine.

use serde_json::Value;

use crate::error::{ApolloError, Result};

/// One command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `get <path>` (`?recursive=1` when `recursive`).
    Get {
        /// Tree path, e.g. `/devices/0/inputs/0/FaderLevel/value`.
        path: String,
        /// Whether to ask for the whole subtree.
        recursive: bool,
    },
    /// `set <path> <value>`; `path` ends in `/value`.
    Set {
        /// Tree path of the value.
        path: String,
        /// The value, written as JSON (strings quoted).
        value: Value,
    },
    /// `subscribe <path>`.
    Subscribe {
        /// Tree path.
        path: String,
    },
    /// `unsubscribe <path>`.
    Unsubscribe {
        /// Tree path.
        path: String,
    },
}

/// A path the engine will parse back as one token: absolute, no
/// whitespace, no NUL, no query string.
///
/// # Errors
/// [`ApolloError::Invalid`] otherwise.
pub fn check_path(path: &str) -> Result<()> {
    if !path.starts_with('/') {
        return Err(ApolloError::Invalid(format!(
            "path {path:?} is not absolute"
        )));
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || c == '\0' || c == '?')
    {
        return Err(ApolloError::Invalid(format!(
            "path {path:?} has whitespace, NUL or '?'"
        )));
    }
    Ok(())
}

/// The value path of a property: `/x/Prop` → `/x/Prop/value` (a path
/// that already ends in `/value` is returned as is).
#[must_use]
pub fn value_path(property: &str) -> String {
    if property.ends_with("/value") {
        property.to_owned()
    } else {
        format!("{property}/value")
    }
}

impl Command {
    /// `get <path>`.
    #[must_use]
    pub fn get(path: impl Into<String>) -> Self {
        Self::Get {
            path: path.into(),
            recursive: false,
        }
    }

    /// `get <path>?recursive=1`.
    #[must_use]
    pub fn get_recursive(path: impl Into<String>) -> Self {
        Self::Get {
            path: path.into(),
            recursive: true,
        }
    }

    /// `set <property>/value <value>`.
    #[must_use]
    pub fn set(property: &str, value: Value) -> Self {
        Self::Set {
            path: value_path(property),
            value,
        }
    }

    /// The path a reply to this command carries (no query string).
    #[must_use]
    pub fn reply_path(&self) -> &str {
        match self {
            Self::Get { path, .. }
            | Self::Set { path, .. }
            | Self::Subscribe { path }
            | Self::Unsubscribe { path } => path,
        }
    }

    /// Whether this command changes engine state.
    #[must_use]
    pub const fn is_write(&self) -> bool {
        matches!(self, Self::Set { .. })
    }

    /// The command's text, without the terminator.
    ///
    /// Values are JSON: strings quoted and escaped (`"Dante"`), numbers
    /// and booleans bare. Both engines parse a `set` value this way.
    ///
    /// # Errors
    /// [`ApolloError::Invalid`] for a path [`check_path`] refuses, or a
    /// value that is not a scalar.
    pub fn text(&self) -> Result<String> {
        check_path(self.reply_path())?;
        Ok(match self {
            Self::Get {
                path,
                recursive: false,
            } => format!("get {path}"),
            Self::Get {
                path,
                recursive: true,
            } => format!("get {path}?recursive=1"),
            Self::Set { path, value } => {
                if !path.ends_with("/value") {
                    return Err(ApolloError::Invalid(format!(
                        "set {path}: only a property's /value is written"
                    )));
                }
                if value.is_object() || value.is_array() {
                    return Err(ApolloError::Invalid(format!(
                        "set {path}: value must be a string, number or boolean"
                    )));
                }
                format!("set {path} {value}")
            }
            Self::Subscribe { path } => format!("subscribe {path}"),
            Self::Unsubscribe { path } => format!("unsubscribe {path}"),
        })
    }

    /// The command on the wire, terminator included.
    ///
    /// # Errors
    /// As [`Command::text`].
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(super::framing::encode(&self.text()?))
    }
}
