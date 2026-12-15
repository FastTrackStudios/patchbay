//! Every property the curated tables in [`super::params`] don't name,
//! read straight off the engine's tree.
//!
//! The walk turns each property into a patchbay path the same way:
//! collections lose their plural and count from 1 (`inputs/3` →
//! `input/4`, `sends/0` → `send/1`, `preamps/0` → `preamp`), property
//! names become snake case (`SoloSafe` → `solo_safe`). Root properties
//! sit under `engine/`, the unit's own under `device/`. Kind, range and
//! choices come from the property's own description ([`codec`]);
//! whether it may be written, and whether a write drops audio, from its
//! name ([`policy`]).
//!
//! Not walked: meters (measurements pushed at meter rate, not params),
//! the plug-in scene lists,
//! the `…Tapered` 0..1 companions of dB values, the node `Type` tags,
//! and the I/O matrix (`inputroutes`, `outputroutes`, the driver's
//! `asioinputs`/`asiooutputs`), which is the device's router.

use crate::apollo::params::Codec;
use crate::protocol::tree::{Node, Prop};

/// Children never walked: measurement, the router, and the plug-in
/// scene lists (128 empty name/tempo slots per plug-in; the recalled
/// scene index stays).
const SKIP_NODES: &[&str] = &[
    "meters",
    "scenes",
    "asioinputs",
    "asiooutputs",
    "inputroutes",
    "outputroutes",
];

/// One property the walk found.
#[derive(Debug, Clone, PartialEq)]
pub struct Found<'a> {
    /// The patchbay path (`input/4/solo_safe`).
    pub path: String,
    /// What `path` falls back to when it is taken: the property's own
    /// name in place of its snake case (`input/4/SoloSafe`).
    pub raw_path: String,
    /// Display label, unit included (`ANALOG 1 solo safe`).
    pub label: String,
    /// The UA property's absolute path.
    pub ua: String,
    /// The property's name (`SoloSafe`).
    pub name: &'a str,
    /// Its description.
    pub prop: &'a Prop,
}

/// Where a node sits: its UA path, its patchbay path, the words its
/// labels start with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct At {
    /// The node's absolute UA path (`/devices/0/inputs/3`; empty for the
    /// root).
    pub ua: String,
    /// The node's patchbay path (`input/4`).
    pub path: String,
    /// The start of its labels (`ANALOG 4`).
    pub what: String,
}

impl At {
    /// A node at these paths.
    #[must_use]
    pub fn new(ua: impl Into<String>, path: impl Into<String>, what: impl Into<String>) -> Self {
        Self {
            ua: ua.into(),
            path: path.into(),
            what: what.into(),
        }
    }

    fn child(&self, ua_key: &str, path_segment: &str, what: String) -> Self {
        Self {
            ua: format!("{}/{ua_key}", self.ua),
            path: join(&self.path, path_segment),
            what,
        }
    }
}

/// Label words after `what`, when there is a `what`.
fn join_words(what: &str, rest: &str) -> String {
    if what.is_empty() {
        rest.to_owned()
    } else {
        format!("{what} {rest}")
    }
}

fn join(base: &str, segment: &str) -> String {
    match (base.is_empty(), segment.is_empty()) {
        (_, true) => base.to_owned(),
        (true, false) => segment.to_owned(),
        (false, false) => format!("{base}/{segment}"),
    }
}

/// Every property of `node` and of its children, depth first, the
/// node's own properties first.
#[must_use]
pub fn walk<'a>(node: &'a Node, at: &At) -> Vec<Found<'a>> {
    let mut out = own_props(node, at);
    for (key, child) in &node.children {
        if SKIP_NODES.contains(&key.as_str()) {
            continue;
        }
        out.extend(walk_collection(key, child, at));
    }
    out
}

/// The properties of `node` itself.
fn own_props<'a>(node: &'a Node, at: &At) -> Vec<Found<'a>> {
    node.properties
        .iter()
        .filter(|(name, _)| !skipped(name))
        .map(|(name, prop)| found(at, name, prop))
        .collect()
}

fn found<'a>(at: &At, name: &'a str, prop: &'a Prop) -> Found<'a> {
    let label = labelled(&join_words(&at.what, &words(name)), name);
    Found {
        path: join(&at.path, &snake(name)),
        raw_path: join(&at.path, name),
        label,
        ua: format!("{}/{name}", at.ua),
        name,
        prop,
    }
}

/// A named child: a collection (`sends`), whose numbered children are
/// its items and carry their own labels, or a branch (`openapollo`),
/// whose words join the labels.
fn walk_collection<'a>(key: &str, node: &'a Node, parent: &At) -> Vec<Found<'a>> {
    let singular = segment(key);
    let is_collection = node.indexed().next().is_some();
    let what = if is_collection {
        parent.what.clone()
    } else {
        join_words(&parent.what, &words(&singular))
    };
    let at = parent.child(key, &singular, what);
    let mut out = own_props(node, &at);
    for (item_key, item) in &node.children {
        if SKIP_NODES.contains(&item_key.as_str()) {
            continue;
        }
        let Ok(index) = item_key.parse::<u32>() else {
            out.extend(walk_collection(item_key, item, &at));
            continue;
        };
        let item_at = at.child(
            item_key,
            &item_segment(key, index),
            item_label(key, index, item, &parent.what),
        );
        out.extend(walk(item, &item_at));
    }
    out
}

/// The path segment of item `index` of collection `key`: 1-based, except
/// the one preamp of a channel, which is just `preamp`.
fn item_segment(key: &str, index: u32) -> String {
    if key == "preamps" && index == 0 {
        String::new()
    } else {
        index.saturating_add(1).to_string()
    }
}

/// How an item's labels start: a send by its bus (`ANALOG 1 → CUE 1`),
/// anything else by its name or its number (`plugin scene 1`).
fn item_label(key: &str, index: u32, item: &Node, what: &str) -> String {
    let n = index.saturating_add(1);
    let name = item
        .prop("Name")
        .and_then(Prop::str)
        .filter(|s| !s.is_empty());
    let own = name.map_or_else(|| format!("{} {n}", words(&segment(key))), str::to_owned);
    match key {
        "sends" => format!("{what} → {own}"),
        "preamps" => format!("{what} preamp"),
        _ => join_words(what, &own),
    }
}

/// A collection's path segment: singular and snake case (`inputs` →
/// `input`, `pluginscenes` → `plugin_scene`).
#[must_use]
pub fn segment(key: &str) -> String {
    match key {
        "inputs" => "input".to_owned(),
        "outputs" => "output".to_owned(),
        "auxs" => "aux".to_owned(),
        "sends" => "send".to_owned(),
        "preamps" => "preamp".to_owned(),
        "scenes" => "scene".to_owned(),
        "pluginscenes" => "plugin_scene".to_owned(),
        other => snake(other),
    }
}

/// Whether a property is left out of the params.
fn skipped(name: &str) -> bool {
    name == "Type" || name == "MeterPulse" || name.ends_with("Tapered") || name.starts_with("Meter")
}

/// A UA property name in snake case: `SoloSafe` → `solo_safe`,
/// `HP1SendPostFader` → `hp1_send_post_fader`, `CRMonitorLevel` →
/// `cr_monitor_level`, `48V` → `48v`; snake case stays as it is.
#[must_use]
pub fn snake(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len().saturating_add(4));
    for (i, c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).and_then(|p| chars.get(p));
        let next = chars.get(i.saturating_add(1));
        if c.is_ascii_uppercase() && starts_word(prev, next) {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Whether an uppercase letter between `prev` and `next` starts a word:
/// after a lowercase letter, or as the last capital of an acronym or a
/// number that a lowercase word follows (`CRMonitor`, `HP1Send`).
fn starts_word(prev: Option<&char>, next: Option<&char>) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    let next_lower = next.is_some_and(char::is_ascii_lowercase);
    prev.is_ascii_lowercase()
        || ((prev.is_ascii_uppercase() || prev.is_ascii_digit()) && next_lower)
}

/// A name as label words: `HP1SendPostFader` → `hp1 send post fader`.
#[must_use]
pub fn words(name: &str) -> String {
    snake(name).replace('_', " ")
}

/// `label`, with the property's unit when it has one: `… (Hz)`.
#[must_use]
pub fn labelled(label: &str, name: &str) -> String {
    policy::unit(name).map_or_else(|| label.to_owned(), |unit| format!("{label} ({unit})"))
}

/// The codec a property's own description asks for: a bool is a toggle,
/// a property listing its values an enum, a float a level when its name
/// says dB (`…Level`, `…Gain`, `…Trim`), a pan when it says pan, else a
/// number; an int an integer in its range; a string text.
#[must_use]
pub fn codec(name: &str, prop: &Prop) -> Option<Codec> {
    if let Some(choices) = &prop.choices {
        return Some(Codec::Enum(choices.clone()));
    }
    match prop.ty.as_str() {
        "bool" => Some(Codec::Toggle),
        "string" => Some(Codec::Text),
        "int" | "int64" => Some(Codec::Int {
            min: prop
                .min
                .and_then(super::params::f64_to_i64)
                .unwrap_or(i64::MIN),
            max: prop
                .max
                .and_then(super::params::f64_to_i64)
                .unwrap_or(i64::MAX),
        }),
        "float" if policy::is_db(name) => Some(Codec::Level {
            min: prop.min.unwrap_or(-144.0),
            max: prop.max.unwrap_or(12.0),
        }),
        "float" if name.starts_with("Pan") => Some(Codec::Pan),
        "float" => Some(Codec::Number {
            min: prop.min,
            max: prop.max,
        }),
        _ => None,
    }
}

/// What a property's name says about writing it.
pub mod policy {
    /// Values the engine reports and owns: state, identity, capability,
    /// what it computed. Never written, whatever the tree says.
    const ENGINE_OWNED: &[&str] = &[
        "Active",
        "ActiveSpans",
        "AnalogBoardID",
        "AudioStreaming",
        "AvailableLLMDiskChannels",
        "CustomIntegratedPreampInputMeter",
        "ClockLocked",
        "CorrectionLicenseState",
        "DanteDevicesStatus",
        "DanteErrorStatus",
        "DefaultSpans",
        "DeviceConnectionMode",
        "DeviceHwID",
        "DeviceOnline",
        "DeviceTypeID",
        "DigitalMirrorAvailable",
        "Dirty",
        "ID",
        "IOMapPresetDirty",
        "IOMapUsingDefault",
        "LLMDiskChannel",
        "LLMDiskChannelR",
        "Latency",
        "MaxAltMons",
        "MaxSpans",
        "MixerState",
        "ModifiedSessions",
        "MultiUnitOrder",
        "OverridingApp",
        "PeerToPeerLatency",
        "PluginBackend",
        "PreampGainCustomDisplayText",
        "PreampInputKnobSteps",
        "Progress",
        "ProtocolVersion",
        "SerialNumber",
        "TotalDSPLoad",
        "TotalMEMLoad",
        "TotalPGMLoad",
        "Type",
        "UseAlternateResetKey",
        "Version",
        "errors",
        "initialized",
        "initialized_percent",
        "initialized_status",
        // open-apollo's own branches: the Dante and PipeWire views.
        "available_collections",
        "available_network_adapters",
        "available_presets",
        "primary_network_adapter",
        "device_list",
        "timeout_ms",
    ];

    /// Engine-owned by shape: capability flags, change counters, list
    /// notifications, what a correction profile computed.
    const ENGINE_OWNED_PREFIX: &[&str] = &["Supports"];
    const ENGINE_OWNED_SUFFIX: &[&str] = &[
        "ListChanged",
        "ImageUpdateCount",
        "CorrectionName",
        "SafeHeadroom",
    ];

    /// Properties whose write is an action, not a setting (load a
    /// session or preset, recall a snapshot or scene, undo, sleep the
    /// unit): read only here; they want verbs of their own.
    const COMMANDS: &[&str] = &[
        "AppCommand",
        "IOMapPreset",
        "Preset",
        "PrimedSnapshot",
        "RecalledSceneIndex",
        "Session",
        "Sleep",
        "Snapshot",
        "UndoRecording",
        "UndoRedo",
    ];

    /// Writes that interrupt audio or jump a level: the clock, rate and
    /// buffer, the driver's channel counts, DSP spanning, the Dante
    /// latency, the optical port's format, the cue count (removes cue
    /// outputs), +24 dB output mode, the `PipeWire` overrides, sample-rate
    /// conversion, and +48V (a thump, and harm to a ribbon mic).
    const DISRUPTIVE: &[&str] = &[
        "48V",
        "BufferSize",
        "ClockSource",
        "CueBusCount",
        "DSPSpanning",
        "DanteDeviceLatency",
        "Enable24dBMode",
        "FirstMADIChannelBlockIndex",
        "ForceQuantum",
        "ForceRate",
        "MaxDelayComp",
        "SRConvert",
        "SampleRate",
        "TOSLink",
        "TotalDriverInputRoutes",
        "TotalDriverOutputRoutes",
        "USBStreamingMode",
    ];

    /// Units of the values that aren't dB levels (a level's unit is its
    /// kind).
    const UNITS: &[(&str, &str)] = &[
        ("AltMonSelection", "#"),
        ("BassMgrXOverFreq", "Hz"),
        ("BufferSize", "samples"),
        ("DanteDeviceLatency", "µs"),
        ("DimAttenuation", "dB"),
        ("ForceQuantum", "samples"),
        ("ForceRate", "Hz"),
        ("Latency", "samples"),
        ("MaxQuantum", "samples"),
        ("MinQuantum", "samples"),
        ("Quantum", "samples"),
        ("Rate", "Hz"),
        ("Tempo", "BPM"),
        ("TotalDSPLoad", "%"),
        ("TotalMEMLoad", "%"),
        ("TotalPGMLoad", "%"),
        ("additional_input", "samples"),
        ("additional_output", "samples"),
        ("initialized_percent", "%"),
        ("input_frames", "samples"),
        ("output_frames", "samples"),
    ];

    /// Whether the engine owns the property or a write would act rather
    /// than set.
    #[must_use]
    pub fn read_only(name: &str) -> bool {
        ENGINE_OWNED.contains(&name)
            || COMMANDS.contains(&name)
            || ENGINE_OWNED_PREFIX.iter().any(|p| name.starts_with(p))
            || ENGINE_OWNED_SUFFIX.iter().any(|s| name.ends_with(s))
    }

    /// Whether a write interrupts audio or jumps a level.
    #[must_use]
    pub fn disruptive(name: &str) -> bool {
        DISRUPTIVE.contains(&name)
    }

    /// The unit of a property's value, when it isn't a level.
    #[must_use]
    pub fn unit(name: &str) -> Option<&'static str> {
        UNITS.iter().find(|(n, _)| *n == name).map(|(_, u)| *u)
    }

    /// Whether a float property is a gain in dB.
    #[must_use]
    pub fn is_db(name: &str) -> bool {
        ["Level", "Gain", "Trim", "Headroom", "Meter"]
            .iter()
            .any(|s| name.ends_with(s))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(v: &serde_json::Value) -> Node {
        Node::from_json(v)
    }

    #[test]
    fn names_become_snake_case() {
        for (name, want) in [
            ("SoloSafe", "solo_safe"),
            ("HP1SendPostFader", "hp1_send_post_fader"),
            ("CRMonitorLevel", "cr_monitor_level"),
            ("48V", "48v"),
            ("TOSLink", "tos_link"),
            ("IOType", "io_type"),
            ("Pan2", "pan2"),
            ("DSPSpanning", "dsp_spanning"),
            ("TalkbackInPhysicalCR", "talkback_in_physical_cr"),
            ("timeout_ms", "timeout_ms"),
            ("pcie_link", "pcie_link"),
        ] {
            assert_eq!(snake(name), want, "{name}");
        }
    }

    #[test]
    fn a_channel_walks_to_one_based_paths() {
        let input = node(&json!({
            "properties": {
                "Name": {"type": "string", "value": "ANALOG 1"},
                "SoloSafe": {"type": "bool", "value": false},
                "FaderLevelTapered": {"type": "float", "value": 0.5},
                "Type": {"type": "string", "value": "input"}
            },
            "children": {
                "meters": {"children": {"0": {"properties": {"MeterLevel": {"type": "float"}}}}},
                "preamps": {"children": {"0": {"properties": {
                    "PreampInputKnobSteps": {"type": "int", "value": 1, "min": 1, "max": 4095}
                }}}},
                "sends": {"children": {"2": {"properties": {
                    "Name": {"type": "string", "value": "CUE 1"},
                    "PostFaderOverride": {"type": "int", "value": -1, "min": -1, "max": 1}
                }}}}
            }
        }));
        let at = At::new("/devices/0/inputs/0", "input/1", "ANALOG 1");
        let found = walk(&input, &at);
        let paths: Vec<&str> = found.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            [
                "input/1/name",
                "input/1/solo_safe",
                "input/1/preamp/preamp_input_knob_steps",
                "input/1/send/3/name",
                "input/1/send/3/post_fader_override",
            ]
        );
        let knob = &found[2];
        assert_eq!(
            knob.ua,
            "/devices/0/inputs/0/preamps/0/PreampInputKnobSteps"
        );
        assert_eq!(knob.label, "ANALOG 1 preamp preamp input knob steps");
        assert_eq!(found[4].label, "ANALOG 1 → CUE 1 post fader override");
        assert_eq!(found[1].raw_path, "input/1/SoloSafe");
    }

    #[test]
    fn root_branches_walk_under_their_names() {
        let root = node(&json!({
            "properties": {"Tempo": {"type": "float", "value": 120.0, "min": 1.0, "max": 999.0}},
            "children": {
                "inputroutes": {"children": {"0": {"properties": {"IOType": {"type": "string"}}}}},
                "openapollo": {
                    "properties": {"pcie_link_speed": {"type": "int", "value": 8, "readonly": true}},
                    "children": {"pipewire": {"properties": {"ForceQuantum": {"type": "int", "value": 0}}}}
                },
                "pluginscenes": {"children": {"0": {
                    "properties": {"RecalledSceneIndex": {"type": "int", "value": 0}},
                    "children": {"scenes": {"children": {"1": {
                        "properties": {"SceneName": {"type": "string", "value": "A"}}
                    }}}}
                }}}
            }
        }));
        let found = walk(&root, &At::new("", "engine", "engine"));
        let pairs: Vec<(&str, &str, &str)> = found
            .iter()
            .map(|f| (f.path.as_str(), f.ua.as_str(), f.label.as_str()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("engine/tempo", "/Tempo", "engine tempo (BPM)"),
                (
                    "engine/openapollo/pcie_link_speed",
                    "/openapollo/pcie_link_speed",
                    "engine openapollo pcie link speed"
                ),
                (
                    "engine/openapollo/pipewire/force_quantum",
                    "/openapollo/pipewire/ForceQuantum",
                    "engine openapollo pipewire force quantum (samples)"
                ),
                (
                    "engine/plugin_scene/1/recalled_scene_index",
                    "/pluginscenes/0/RecalledSceneIndex",
                    "engine plugin scene 1 recalled scene index"
                ),
            ]
        );
    }

    #[test]
    fn kinds_come_from_the_description() {
        let p = |v: serde_json::Value| crate::protocol::tree::Prop::from_json(&v).unwrap();
        assert_eq!(
            codec("Mute", &p(json!({"type": "bool"}))),
            Some(Codec::Toggle)
        );
        assert_eq!(
            codec(
                "AltMonTrim",
                &p(json!({"type": "float", "min": -30.0, "max": 30.0}))
            ),
            Some(Codec::Level {
                min: -30.0,
                max: 30.0
            })
        );
        assert_eq!(
            codec("Pan2", &p(json!({"type": "float"}))),
            Some(Codec::Pan)
        );
        assert_eq!(
            codec(
                "BassMgrXOverFreq",
                &p(json!({"type": "float", "min": 80.0, "max": 150.0}))
            ),
            Some(Codec::Number {
                min: Some(80.0),
                max: Some(150.0)
            })
        );
        assert_eq!(
            codec(
                "DimAttenuation",
                &p(json!({"type": "int", "min": 0.0, "max": 60.0}))
            ),
            Some(Codec::Int { min: 0, max: 60 })
        );
        assert!(matches!(
            codec("TOSLink", &p(json!({"type": "string", "values": ["S/PDIF", "ADAT"]}))),
            Some(Codec::Enum(c)) if c.len() == 2
        ));
        assert_eq!(codec("X", &p(json!({"type": "blob"}))), None);
    }

    #[test]
    fn policy_reads_the_name() {
        assert!(policy::read_only("SupportsDante"));
        assert!(policy::read_only("SampleRateListChanged"));
        assert!(policy::read_only("Session"), "a write loads a session");
        assert!(!policy::read_only("SoloSafe"));
        assert!(policy::disruptive("48V"));
        assert!(policy::disruptive("BufferSize"));
        assert!(!policy::disruptive("Gain"));
        assert_eq!(policy::unit("BassMgrXOverFreq"), Some("Hz"));
        assert_eq!(labelled("dim", "DimAttenuation"), "dim (dB)");
    }
}
