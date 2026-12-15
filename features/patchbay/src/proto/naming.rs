//! Derived port names: what each channel of an audio interface's host
//! node carries, read from the interface's own routing (see
//! `docs/devices.md`, "Derived port names").
//!
//! A device family derives a [`DerivedNames`] for its host-audio node(s);
//! the engine turns it into aliases on the matching `PipeWire` ports.
//! User aliases always win over derived ones.
//!
//! Label format (one format for every family, number first so ordering
//! stays obvious):
//!
//! | case | label |
//! |---|---|
//! | routed, named source | `DAW In 5 · Evo DI 1` |
//! | routed, unnamed source | `DAW In 6 · Line In 9` (the vendor default) |
//! | mixer bus | `DAW In 3–4 · Mix 2 L` (a pair) |
//! | unrouted | `DAW In 16 · —` |
//! | playback, nothing known | `DAW Out 4` |
//! | stereo pair (one row) | `DAW In 7–8 · Sphere (L/R)` |
//! | a port of that pair | `DAW In 7–8 · Sphere L` / `… R` |

use facet::Facet;
use serde::{Deserialize, Serialize};

/// Which side of the interface a channel is on, from the computer's
/// point of view.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum PortSide {
    /// Recorded by the computer (`capture_AUX<n>` on the source node).
    Capture,
    /// Played by the computer (`playback_AUX<n>`, and its `monitor_AUX<n>`).
    Playback,
}

impl PortSide {
    /// `capture` / `playback`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Capture => "capture",
            Self::Playback => "playback",
        }
    }

    /// The side a `PipeWire` port of an ALSA node belongs to, from its
    /// name: `capture_*` vs `playback_*` / `monitor_*`.
    #[must_use]
    pub fn of_port(port_name: &str) -> Option<Self> {
        if port_name.starts_with("capture") {
            Some(Self::Capture)
        } else if port_name.starts_with("playback") || port_name.starts_with("monitor") {
            Some(Self::Playback)
        } else {
            None
        }
    }
}

/// Why two channels are one stereo pair, strongest first.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum PairBasis {
    /// The device says so: a stereo link (Galaxy `get_*_links`, Apollo
    /// `Stereo`).
    Device,
    /// The source is stereo by nature (a mixer bus's L/R outputs).
    Inherent,
    /// The interface's own channel map names them L/R (`/proc/asound`
    /// `io_map`: `MON L`/`MON R`, `AES/EBU L`/`R`).
    Map,
    /// Weak: the channel names end in L/R (`Sphere L`/`Sphere R`,
    /// `GTR 1L`/`GTR 1R`), used only when the device gives no link.
    Name,
}

impl PairBasis {
    /// `device` / `inherent` / `map` / `name`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Inherent => "inherent",
            Self::Map => "map",
            Self::Name => "name",
        }
    }
}

/// One channel's derived name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DerivedChannel {
    /// 0-based channel of the host node (`capture_AUX<channel>`).
    pub channel: u32,
    /// The alias the port gets.
    pub label: String,
    /// What it carries, without the channel number (`Evo DI 1`), empty
    /// when nothing is routed to it.
    pub name: String,
    /// The device-side source (`ADAT_IN0:1`, `IN.Dante:3`, the kernel's
    /// `io_map` name), empty when unrouted.
    #[serde(default)]
    #[facet(default)]
    pub source: String,
    /// Where a playback channel goes on the device (`LINE_OUT0:5`).
    #[serde(default)]
    #[facet(default)]
    pub feeds: Vec<String>,
    /// Left channel of the pair this channel is in, if any.
    #[serde(default)]
    #[facet(default)]
    pub pair: Option<u32>,
    /// `L` / `R` in its pair, empty when unpaired.
    #[serde(default)]
    #[facet(default)]
    pub side: String,
}

/// Two channels the device treats as one stereo signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DerivedPair {
    /// Left channel (0-based, even).
    pub left: u32,
    /// Right channel (`left + 1`).
    pub right: u32,
    /// The pair as one thing: `DAW In 7–8 · Sphere (L/R)`.
    pub label: String,
    /// What the pair carries, without numbers (`Sphere`).
    pub name: String,
    /// Why it is a pair.
    pub basis: PairBasis,
}

/// Every channel of one side of the interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DerivedSide {
    pub side: PortSide,
    /// The label's prefix (`DAW In`, `In`, `Out`).
    pub prefix: String,
    /// One per host-node channel, in channel order.
    pub channels: Vec<DerivedChannel>,
    /// The stereo pairs among them, in channel order.
    pub pairs: Vec<DerivedPair>,
}

/// What one device derived for its host-audio node(s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DerivedNames {
    /// The ALSA card id the node(s) belong to (`Galaxy32`, `x16D`, `X`):
    /// a node matches when its `alsa.id` (or the card in its
    /// `object.path`) is this. Stable across hot-plug and PCI moves.
    pub card: String,
    pub sides: Vec<DerivedSide>,
}

impl DerivedNames {
    /// The side named `side`, if derived.
    #[must_use]
    pub fn side(&self, side: PortSide) -> Option<&DerivedSide> {
        self.sides.iter().find(|s| s.side == side)
    }
}

/// One `PipeWire` port named by a device, as the engine applied it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct PortNameView {
    /// `node.name`.
    pub node: String,
    /// `port.name`.
    pub port: String,
    /// The derived alias.
    pub derived: String,
    /// The user's own alias for this port, which wins; empty when none.
    pub user: String,
}

/// A device's derived port names and where they landed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DevicePortNames {
    /// Config entry name (`galaxy32`).
    pub device: String,
    /// Device id (`antelope:galaxy32:4202524000109`), empty before the
    /// first connect.
    pub id: String,
    /// Config kind.
    pub kind: String,
    /// What was derived; `None` before the first derivation or when it
    /// failed (`error` says why).
    pub names: Option<DerivedNames>,
    /// The `PipeWire` nodes it matched (`node.name`), empty when the
    /// interface's nodes are not in the graph.
    pub nodes: Vec<String>,
    /// Every matched port with its derived and user alias.
    pub ports: Vec<PortNameView>,
    /// Why the last derivation failed; empty when it worked.
    pub error: String,
    /// When it was last derived (ms since the Unix epoch), 0 = never.
    pub updated_ms: u64,
    /// Derivations so far (each routing/name change adds one).
    pub generation: u64,
}

/// One patchbay-owned channel name.
///
/// A device-side channel (`ADAT_IN0:1`, group id and 1-based channel)
/// and what the user calls it. Patchbay owns these (`channel_names` in the config); a family may import them
/// once from its vendor's own files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct ChannelNameEntry {
    /// Config entry name of the device (`galaxy32`).
    pub device: String,
    /// `<GROUP>:<1-based channel>`.
    pub channel: String,
    pub name: String,
}
