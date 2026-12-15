//! Messages, engine → client.

use serde_json::Value;

use crate::error::{ApolloError, Result};

/// One message from the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// The path it is about (a reply's path has no query string).
    pub path: String,
    /// What it says.
    pub body: Body,
}

/// A message's payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    /// `"data"`: a value, a node, or `null`.
    Data(Value),
    /// `"error"`: the engine couldn't do it (`Unable to resolve path for
    /// get.`, or an engine-specific code).
    Error(String),
}

impl Message {
    /// Parse one message's text.
    ///
    /// `{"path":"multi","data":[{path,data},…]}` (a batched push) comes
    /// back as one message per item, in order.
    ///
    /// # Errors
    /// [`ApolloError::Protocol`] when it isn't a JSON object with a
    /// string `path`.
    pub fn parse(text: &str) -> Result<Vec<Self>> {
        let v: Value = serde_json::from_str(text)?;
        let one = Self::from_value(v)?;
        if one.path == "multi"
            && let Body::Data(Value::Array(items)) = &one.body
        {
            return items.iter().cloned().map(Self::from_value).collect();
        }
        Ok(vec![one])
    }

    fn from_value(v: Value) -> Result<Self> {
        let Value::Object(mut obj) = v else {
            return Err(ApolloError::Protocol("message is not an object".to_owned()));
        };
        let Some(Value::String(path)) = obj.remove("path") else {
            return Err(ApolloError::Protocol("message has no path".to_owned()));
        };
        let body = match obj.remove("error") {
            Some(Value::String(e)) => Body::Error(e),
            Some(other) => Body::Error(other.to_string()),
            None => Body::Data(obj.remove("data").unwrap_or(Value::Null)),
        };
        Ok(Self { path, body })
    }

    /// The data, if this isn't an error.
    #[must_use]
    pub const fn data(&self) -> Option<&Value> {
        match &self.body {
            Body::Data(v) => Some(v),
            Body::Error(_) => None,
        }
    }
}
