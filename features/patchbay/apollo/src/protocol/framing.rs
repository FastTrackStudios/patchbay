//! NUL framing: every message, both ways, ends in one `\0` byte.

use crate::error::{ApolloError, Result};

/// The terminator.
pub const NUL: u8 = 0;

/// The largest message the decoder accepts. A whole-tree reply from UA's
/// engine with its plug-in catalogue is about 6 MB; anything far past
/// that is a stream that lost its terminators.
pub const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// Accumulates bytes off the socket and yields complete messages.
#[derive(Debug, Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    /// An empty decoder.
    #[must_use]
    pub const fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Feed bytes; returns every message they complete, in order. Empty
    /// messages (two NULs in a row) are skipped.
    ///
    /// # Errors
    /// [`ApolloError::Protocol`] when a message is not UTF-8 or grows past
    /// [`MAX_MESSAGE`] without a terminator.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<String>> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some(end) = self.buf.iter().position(|b| *b == NUL) {
            let rest = self.buf.split_off(end.saturating_add(1));
            let mut frame = std::mem::replace(&mut self.buf, rest);
            frame.pop();
            if frame.is_empty() {
                continue;
            }
            let text = String::from_utf8(frame)
                .map_err(|e| ApolloError::Protocol(format!("message is not UTF-8: {e}")))?;
            out.push(text);
        }
        if self.buf.len() > MAX_MESSAGE {
            return Err(ApolloError::Protocol(format!(
                "no terminator within {MAX_MESSAGE} bytes"
            )));
        }
        Ok(out)
    }

    /// Bytes held waiting for a terminator.
    #[must_use]
    pub const fn pending(&self) -> usize {
        self.buf.len()
    }
}

/// `text` as one message on the wire.
#[must_use]
pub fn encode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len().saturating_add(1));
    out.extend_from_slice(text.as_bytes());
    out.push(NUL);
    out
}
