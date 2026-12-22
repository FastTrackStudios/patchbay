//! How a device is wired inside: what a family tells the signal-flow
//! graph (`server::plan::flow`) that a router's crosspoints don't.
//!
//! A router says "LINE OUT 1 takes MIX1 OUT L". It doesn't say that MIX1
//! OUT L is what MIX1's 32 inputs add up to, that DANTE IN 33-64 are the
//! device's Dante receivers 33-64, or that DAW IN 1 is what the computer
//! records on channel 1. Only the family knows, so it answers here
//! ([`crate::family::DeviceFamily::topology`]) and the graph never has
//! to know a model.
//!
//! Group ids are the device's own ([`crate::proto::DevicePortGroup::id`]).
//! A list of groups is one run of channels: the first group's, then the
//! next one's.

use crate::proto::{DeviceChannel, DeviceParamValue, DeviceView, FlowStage};

/// One thing inside a device that groups go into and come out of (an
/// insert rack, a mixer).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// `AFX`, `Mix 1`.
    pub name: String,
    pub stage: FlowStage,
    /// The groups going in.
    pub inputs: Vec<String>,
    /// The groups coming out.
    pub outputs: Vec<String>,
    /// Channel `n` in is channel `n` out (an insert, not a mixer).
    pub through: bool,
}

/// Signal passing inside the device from one channel to another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub from: DeviceChannel,
    pub to: DeviceChannel,
    /// Why nothing passes right now (`muted`, `fader down`); empty = it
    /// passes.
    pub stopped: String,
}

/// A device's inside. The default (nothing known) is a router with
/// inputs on one side and outputs on the other.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceTopology {
    /// Groups not in any unit are the device's own inputs and outputs.
    pub units: Vec<Unit>,
    pub hops: Vec<Hop>,
    /// The groups its Dante receivers arrive in, in channel order.
    pub dante_rx: Vec<String>,
    /// The groups its Dante transmitters take, in channel order.
    pub dante_tx: Vec<String>,
    /// The groups the computer records, in channel order of the ALSA
    /// capture node.
    pub capture: Vec<String>,
    /// The groups the computer plays into, in channel order of the ALSA
    /// playback node.
    pub playback: Vec<String>,
}

/// A fader this low (dB) passes nothing worth following.
const FADER_DOWN: f64 = -90.0;

/// Why a strip passes nothing: `mute` is on or `level` is all the way
/// down. Empty when it passes, or when the device has neither param.
#[must_use]
pub fn strip_stop(view: &DeviceView, mute: &str, level: &str) -> String {
    let value = |path: &str| {
        view.params
            .iter()
            .find(|p| p.path == path)
            .map(|p| &p.value)
    };
    if matches!(value(mute), Some(DeviceParamValue::Toggle(true))) {
        return "muted".to_owned();
    }
    match value(level) {
        Some(DeviceParamValue::Level(db)) if *db <= FADER_DOWN => "fader down".to_owned(),
        _ => String::new(),
    }
}
