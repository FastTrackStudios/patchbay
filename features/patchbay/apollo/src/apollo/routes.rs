//! The I/O matrix as a router: `/inputroutes` and `/outputroutes`.
//!
//! The engine's I/O matrix is what the computer sees of the Apollo:
//!
//! - `/inputroutes/<k>` is driver (DAW) input channel `k + 1`, fed by
//!   one source, `(IOType, ChannelIndex)` — `("MicLineHiZ", 1)`,
//!   `("CtrlRoom", 2)`, `("None", _)` for nothing. That is router
//!   semantics as is: the output group `DAW_IN` has one channel per
//!   entry, and each source type is an input group `IN.<IOType>`.
//! - `/outputroutes/<k>` is driver (DAW) playback channel `k + 1`, sent
//!   to one destination. Read as a router the other way round: every
//!   destination type is an output group `OUT.<IOType>`, and its channel
//!   `c` is fed by the playback channel (input group `DAW_OUT`) routed
//!   there, if any.
//!
//! Group ids come from the engine's own `IOType` names, so they survive
//! reconnects; a group seen once stays (a type with nothing routed to it
//! right now keeps its channels).
//!
//! On a multi-unit engine (UA's, with several Apollos) the matrix is the
//! engine's, not a unit's: only the first unit's adapter carries it.

use std::collections::BTreeMap;

use patchbay::device::{ChannelRef, Crosspoint, PortGroup};

use crate::protocol::tree::{Node, Prop};

/// The driver's input channels: an output group.
pub const DAW_IN: &str = "DAW_IN";
/// The driver's playback channels: an input group.
pub const DAW_OUT: &str = "DAW_OUT";
/// Prefix of a source-type input group (`IN.Dante`).
pub const IN_PREFIX: &str = "IN.";
/// Prefix of a destination-type output group (`OUT.CtrlRoom`).
pub const OUT_PREFIX: &str = "OUT.";
/// The `IOType` that means "nothing".
pub const NONE: &str = "None";

/// One matrix entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// `Name` (`MIC/LINE/HIZ 1`, `MON L`).
    pub name: String,
    /// `IOType`.
    pub io_type: String,
    /// `ChannelIndex` (1-based).
    pub channel: u32,
}

impl Entry {
    fn is_none(&self) -> bool {
        self.io_type == NONE || self.io_type.is_empty() || self.channel == 0
    }
}

/// One side of the matrix, by entry index.
pub type Table = BTreeMap<u32, Entry>;

/// Read `/inputroutes` or `/outputroutes`.
#[must_use]
pub fn read_table(node: &Node) -> Table {
    node.indexed()
        .map(|(k, n)| {
            let text = |p: &str| n.prop(p).and_then(Prop::str).unwrap_or_default().to_owned();
            let channel = n
                .prop("ChannelIndex")
                .and_then(Prop::i64)
                .and_then(|c| u32::try_from(c).ok())
                .unwrap_or(0);
            (
                k,
                Entry {
                    name: text("Name"),
                    io_type: text("IOType"),
                    channel,
                },
            )
        })
        .collect()
}

/// The matrix: both tables and the groups seen so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Matrix {
    /// `/inputroutes`.
    pub inputs: Table,
    /// `/outputroutes`.
    pub outputs: Table,
    /// Source types seen, with their channel counts.
    sources: BTreeMap<String, u32>,
    /// Destination types seen, with their channel counts.
    dests: BTreeMap<String, u32>,
}

fn widen(seen: &mut BTreeMap<String, u32>, table: &Table) {
    for e in table.values().filter(|e| !e.is_none()) {
        let n = seen.entry(e.io_type.clone()).or_insert(0);
        *n = (*n).max(e.channel);
    }
}

fn len_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

impl Matrix {
    /// A matrix over two freshly read tables, keeping the groups `prev`
    /// had seen.
    #[must_use]
    pub fn new(inputs: Table, outputs: Table, prev: Option<&Self>) -> Self {
        let mut m = Self {
            inputs,
            outputs,
            sources: prev.map(|p| p.sources.clone()).unwrap_or_default(),
            dests: prev.map(|p| p.dests.clone()).unwrap_or_default(),
        };
        m.widen();
        m
    }

    fn widen(&mut self) {
        widen(&mut self.sources, &self.inputs);
        widen(&mut self.dests, &self.outputs);
    }

    /// Whether the engine has a matrix at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.outputs.is_empty()
    }

    /// Change one entry's field (a push, a read-back); `false` when the
    /// entry doesn't exist.
    pub fn update(
        &mut self,
        side: Side,
        index: u32,
        field: Field,
        value: &serde_json::Value,
    ) -> bool {
        let table = match side {
            Side::Input => &mut self.inputs,
            Side::Output => &mut self.outputs,
        };
        let Some(e) = table.get_mut(&index) else {
            return false;
        };
        match field {
            Field::IoType => {
                if let Some(s) = value.as_str() {
                    s.clone_into(&mut e.io_type);
                }
            }
            Field::Channel => {
                if let Some(c) = value.as_i64().and_then(|c| u32::try_from(c).ok()) {
                    e.channel = c;
                }
            }
        }
        self.widen();
        true
    }

    /// Router sources: one `IN.<type>` per source type, then `DAW_OUT`.
    #[must_use]
    pub fn input_groups(&self) -> Vec<PortGroup> {
        let mut out: Vec<PortGroup> = self
            .sources
            .iter()
            .map(|(t, n)| PortGroup {
                id: format!("{IN_PREFIX}{t}"),
                name: format!("{t} in"),
                channels: u16::try_from(*n).unwrap_or(u16::MAX),
            })
            .collect();
        if !self.outputs.is_empty() {
            out.push(PortGroup {
                id: DAW_OUT.to_owned(),
                name: "DAW playback".to_owned(),
                channels: len_u16(self.outputs.len()),
            });
        }
        out
    }

    /// Router destinations: `DAW_IN`, then one `OUT.<type>` per
    /// destination type.
    #[must_use]
    pub fn output_groups(&self) -> Vec<PortGroup> {
        let mut out = Vec::new();
        if !self.inputs.is_empty() {
            out.push(PortGroup {
                id: DAW_IN.to_owned(),
                name: "DAW inputs".to_owned(),
                channels: len_u16(self.inputs.len()),
            });
        }
        out.extend(self.dests.iter().map(|(t, n)| PortGroup {
            id: format!("{OUT_PREFIX}{t}"),
            name: format!("{t} out"),
            channels: u16::try_from(*n).unwrap_or(u16::MAX),
        }));
        out
    }

    /// The `DAW_IN`/`DAW_OUT` channel of a table entry (0-based, in entry
    /// order).
    fn position(table: &Table, index: u32) -> Option<u16> {
        table
            .keys()
            .position(|k| *k == index)
            .and_then(|p| u16::try_from(p).ok())
    }

    /// The entry index of `DAW_IN`/`DAW_OUT` channel `channel`.
    #[must_use]
    pub fn index_of(&self, side: Side, channel: u16) -> Option<u32> {
        let table = match side {
            Side::Input => &self.inputs,
            Side::Output => &self.outputs,
        };
        table.keys().nth(usize::from(channel)).copied()
    }

    /// Every crosspoint: each `DAW_IN` channel, then each channel of
    /// every `OUT.<type>` group.
    #[must_use]
    pub fn crosspoints(&self) -> Vec<Crosspoint> {
        let mut out = Vec::new();
        for (pos, e) in self.inputs.values().enumerate() {
            let source = (!e.is_none()).then(|| {
                ChannelRef::new(
                    format!("{IN_PREFIX}{}", e.io_type),
                    u16::try_from(e.channel.saturating_sub(1)).unwrap_or(u16::MAX),
                )
            });
            out.push(Crosspoint {
                output: ChannelRef::new(DAW_IN, len_u16(pos)),
                source,
            });
        }
        for (t, n) in &self.dests {
            for c in 1..=*n {
                let source = self
                    .outputs
                    .iter()
                    .find(|(_, e)| !e.is_none() && e.io_type == *t && e.channel == c)
                    .and_then(|(k, _)| Self::position(&self.outputs, *k))
                    .map(|p| ChannelRef::new(DAW_OUT, p));
                out.push(Crosspoint {
                    output: ChannelRef::new(
                        format!("{OUT_PREFIX}{t}"),
                        u16::try_from(c.saturating_sub(1)).unwrap_or(u16::MAX),
                    ),
                    source,
                });
            }
        }
        out
    }

    /// Channels a source or destination type has (`None`: never seen).
    #[must_use]
    pub fn channels_of(&self, group: &str) -> Option<u32> {
        if let Some(t) = group.strip_prefix(IN_PREFIX) {
            return self.sources.get(t).copied();
        }
        if let Some(t) = group.strip_prefix(OUT_PREFIX) {
            return self.dests.get(t).copied();
        }
        None
    }
}

/// Which table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// `/inputroutes`.
    Input,
    /// `/outputroutes`.
    Output,
}

impl Side {
    /// The table's root path.
    #[must_use]
    pub const fn root(self) -> &'static str {
        match self {
            Self::Input => "/inputroutes",
            Self::Output => "/outputroutes",
        }
    }
}

/// Which field of an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    /// `IOType`.
    IoType,
    /// `ChannelIndex`.
    Channel,
}

/// `…/inputroutes/3/IOType/value` → `(Side::Input, 3, Field::IoType)`.
#[must_use]
pub fn parse_route_path(path: &str) -> Option<(Side, u32, Field)> {
    let rest = path.strip_suffix("/value").unwrap_or(path);
    let mut it = rest.trim_start_matches('/').split('/');
    let side = match it.next()? {
        "inputroutes" => Side::Input,
        "outputroutes" => Side::Output,
        _ => return None,
    };
    let index = it.next()?.parse().ok()?;
    let field = match it.next()? {
        "IOType" => Field::IoType,
        "ChannelIndex" => Field::Channel,
        _ => return None,
    };
    it.next().is_none().then_some((side, index, field))
}
