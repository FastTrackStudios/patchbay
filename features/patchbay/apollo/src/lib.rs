//! `patchbay-apollo` — Universal Audio Apollo interfaces for Patchbay: a
//! device family of its own, and its own Architect extension.
//!
//! - [`register`]: add the family and its console view to this process,
//!   before the engine and the window start. [`ext::Apollo`] (feature
//!   `extension`) does it from its `build`; an app that is not an
//!   Architect host (`fts-patchbay`, its CLI, the browser remote) calls it
//!   itself.
//! - [`family`] (feature `server`): the `DeviceFamily`.
//! - [`ui`] (feature `ui`): the Apollo console.
//!
//! The protocol (feature `server`) is the **UA Mixer Engine** protocol,
//! spoken by UA's own Mixer Engine on macOS and Windows and by
//! open-apollo's `ua_mixer_daemon` on Linux: NUL-terminated text commands
//! on TCP 4710 (`get`, `set`, `subscribe`, `unsubscribe`), JSON
//! `{"path","data"}` replies and pushes.
//!
//! - [`protocol`]: framing, commands, messages, the control tree — pure.
//! - [`Client`]: one connection, a reader task, path-correlated requests,
//!   a broadcast of pushes.
//! - [`discover`] / [`browse`] / [`probe`]: Bonjour `_uamixer._tcp` and
//!   this machine's engine ports → the units each engine serves.
//! - [`ApolloAdapter`]: one unit as a [`patchbay::device::DeviceAdapter`],
//!   its params read off the tree's own property descriptions.
//!
//! Written from the protocol as observed on UA's engine and open-apollo's
//! daemon; open-apollo's GPL-2.0-only `ua-engine` crate is not a
//! dependency and none of its code is copied here.

#[cfg(feature = "server")]
mod apollo;
#[cfg(feature = "server")]
mod client;
#[cfg(feature = "server")]
pub mod discovery;
#[cfg(feature = "server")]
mod error;
#[cfg(feature = "extension")]
pub mod ext;
#[cfg(feature = "server")]
pub mod family;
#[cfg(feature = "server")]
pub mod protocol;
#[cfg(feature = "ui")]
pub mod ui;

/// The config kind.
pub const KIND: &str = "uaudio-apollo";

#[cfg(feature = "server")]
pub use apollo::adapter::{ApolloAdapter, ApolloOptions};
#[cfg(feature = "server")]
pub use apollo::naming::{ApolloNamer, IoMap, parse_io_map};
#[cfg(feature = "server")]
pub use apollo::params::{Codec, ParamDef, Params, build as build_params, confirms};
#[cfg(feature = "server")]
pub use apollo::routes::{
    DAW_IN, DAW_OUT, Entry, Field, IN_PREFIX, Matrix, NONE, OUT_PREFIX, Side, Table,
    parse_route_path, read_table,
};
#[cfg(feature = "server")]
pub use apollo::unit::{Unit, VENDOR, VENDOR_ID, model_slug};
#[cfg(feature = "server")]
pub use client::{Client, ClientEvent, ClientOptions, ENGINE_PORT, PORT_STRIDE};
#[cfg(feature = "server")]
pub use discovery::{Found, SERVICE_TYPE, browse, discover, local_endpoints, probe, probe_all};
#[cfg(feature = "server")]
pub use error::{ApolloError, Result};

/// Add Universal Audio Apollos to this process, before the engine and
/// the window start.
///
/// Its device family goes to every engine started from now on (feature
/// `server`), its console view to every window (feature `ui`). Once is
/// enough; later calls do nothing.
pub fn register() {
    patchbay::register_family!(family: family::ApolloFamily::shared(), views: ui::views());
}
