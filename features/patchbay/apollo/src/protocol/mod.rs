//! The UA Mixer Engine wire protocol, pure (no I/O).
//!
//! The engine (UA's own Mixer Engine on macOS/Windows, open-apollo's
//! `ua_mixer_daemon` on Linux) speaks NUL-terminated UTF-8 on TCP 4710:
//!
//! - commands are text: `get <path>[?recursive=1]`, `set <path>/value
//!   <json value>`, `subscribe <path>`, `unsubscribe <path>`;
//! - everything the engine sends is a JSON object
//!   `{"path": …, "data": …}` (a reply, a subscription push or a greeting
//!   value), or `{"path": …, "error": …}` when it can't resolve a path.
//!
//! There are no request ids: a reply carries the path it answers
//! (without the query string), and the engine answers in order.

pub mod command;
pub mod framing;
pub mod message;
pub mod tree;
