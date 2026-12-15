//! UA tree properties ↔ patchbay params: the path grammar, kinds read
//! off each property's own description, value decode/encode.
//!
//! Paths (1-based, like Console's strips):
//!
//! | patchbay path | UA property (under `/devices/<d>`) |
//! |---|---|
//! | `input/<n>/{name,level,pan,mute,solo,stereo,io_type,active}` | `inputs/<n-1>/{Name,FaderLevel,Pan,Mute,Solo,Stereo,IOType,Active}` |
//! | `input/<n>/front_selected` | `inputs/<n-1>/SelectedOnFront` (the strip the front panel's knob drives) |
//! | `input/<n>/preamp/{gain,phantom,pad,low_cut,phase,hiz}` | `inputs/<n-1>/preamps/0/{Gain,48V,Pad,LowCut,Phase,HiZ}` (`phantom` is disruptive) |
//! | `input/<n>/send/<s>/{name,level,pan,mute}` | `inputs/<n-1>/sends/<s-1>/{Name,Gain,Pan,Bypass}` |
//! | `aux/<n>/{name,level,mute,mono}`, `aux/<n>/send/<s>/…` | `auxs/<n-1>/{Name,FaderLevel,Mute,MixToMono}`, `…/sends/…` |
//! | `output/<n>/{name,io_type,active,source,mirror,mono,mute}` | `outputs/<n-1>/{Name,IOType,Active,MixInSource,OutputDestination,MixToMono,Mute}` |
//! | `monitor/{name,level,mute,dim,mono,source}` | the output whose `IOType` is `Monitor`: `{Name,CRMonitorLevel,Mute,DimOn,MixToMono,MixInSource}` |
//! | `monitor/{dim_amount,alt}` | `DimAttenuation`, `AltMonSelection` |
//! | `device/{name,model,online}` | `DeviceName`, `DeviceTypeID`, `DeviceOnline` |
//! | `clock/{source,sample_rate,buffer_size}` (disruptive), `clock/locked` | root `/ClockSource`, `/SampleRate`, `/BufferSize`, `/ClockLocked` |
//! | `talkback/{on,master,mic,in_monitor}` | root `/TalkbackOn`, `/TalkbackMaster`, `/TalkbackMicSelect`, `/TalkbackInPhysicalCR` |
//! | `cue/count` (disruptive), `cue/<n>/post_fader` | root `/CueBusCount`; `HP<n>SendPostFader` |
//! | `meters/{clip_hold,peak_hold,post_fader}` | root `/ClipHold`, `/PeakHold`, `/PostFaderMetering` |
//! | `digital/toslink` (disruptive), `dante/latency` (disruptive), `device/24db_mode` (disruptive) | `TOSLink`; root `/DanteDeviceLatency`, `/Enable24dBMode` |
//! | `delay_comp` (disruptive) | root `/MaxDelayComp` |
//! | `engine/version` | root `/Version` |
//!
//! Everything else in the tree comes through [`super::generic`]: each
//! remaining property under the path its place in the tree gives it
//! (`input/4/solo_safe`, `monitor/alt_mon_trim`, `device/bass_mgr_enable`,
//! `engine/openapollo/pipewire/force_quantum`).
//!
//! Levels are written as dB (`FaderLevel`, `Gain`, `CRMonitorLevel`),
//! never the `…Tapered` 0..1 companions Console drags.

use std::collections::{HashMap, HashSet};

use patchbay::device::{ParamKind, ParamValue};
use serde_json::Value;

use crate::apollo::generic::{self, At, policy};
use crate::protocol::tree::{Choice, Node, Prop};

/// How a property's values map onto a patchbay param.
#[derive(Debug, Clone, PartialEq)]
pub enum Codec {
    /// A gain in dB.
    Level {
        /// Bottom of the range (the engine's `min`; -144 means off).
        min: f64,
        /// Top of the range.
        max: f64,
    },
    /// `-1.0 ..= 1.0`.
    Pan,
    /// A boolean.
    Toggle,
    /// One of the property's `values`; the param's value is the index.
    Enum(Vec<Choice>),
    /// An integer in `min..=max`.
    Int {
        /// Inclusive minimum.
        min: i64,
        /// Inclusive maximum.
        max: i64,
    },
    /// Free text.
    Text,
    /// A number that isn't a level (a frequency, a tempo, a load),
    /// shown and written as text: the core has no float kind. Its unit
    /// is in the label.
    Number {
        /// Inclusive minimum, when the engine gives one.
        min: Option<f64>,
        /// Inclusive maximum, when the engine gives one.
        max: Option<f64>,
    },
}

/// Which codec a mapped property wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hint {
    Level,
    Pan,
    Toggle,
    /// An enum when the property lists its values, else text.
    Choice,
    Int,
    Text,
}

/// One mapped param.
#[derive(Debug, Clone, PartialEq)]
pub struct ParamDef {
    /// The patchbay path.
    pub path: String,
    /// Display label.
    pub label: String,
    /// The UA property's absolute path (`/devices/0/inputs/3/FaderLevel`).
    pub ua: String,
    /// Kind and wire mapping.
    pub codec: Codec,
    /// Whether a write is allowed.
    pub writable: bool,
    /// Whether a write interrupts audio.
    pub disruptive: bool,
}

impl ParamDef {
    /// The patchbay kind.
    #[must_use]
    pub fn kind(&self) -> ParamKind {
        match &self.codec {
            Codec::Level { min, max } => ParamKind::Level {
                min_db: *min,
                max_db: *max,
            },
            Codec::Pan => ParamKind::Pan,
            Codec::Toggle => ParamKind::Toggle,
            Codec::Enum(choices) => ParamKind::Enum {
                options: choices.iter().map(|c| c.label.clone()).collect(),
            },
            Codec::Int { min, max } => ParamKind::Int {
                min: *min,
                max: *max,
            },
            Codec::Text | Codec::Number { .. } => ParamKind::Text,
        }
    }

    /// The UA value path (`…/FaderLevel/value`).
    #[must_use]
    pub fn value_path(&self) -> String {
        crate::protocol::command::value_path(&self.ua)
    }

    /// A value off the wire as this param's value; `None` when it
    /// doesn't fit (a choice the property doesn't list, a string where a
    /// number goes).
    #[must_use]
    pub fn decode(&self, v: &Value) -> Option<ParamValue> {
        decode(&self.codec, v)
    }

    /// This param's value as it goes on the wire, checked against the
    /// property's range and choices.
    ///
    /// # Errors
    /// Why the value doesn't fit.
    pub fn encode(&self, v: &ParamValue) -> Result<Value, String> {
        encode(&self.codec, v)
    }
}

/// A wire value as a param value.
#[must_use]
pub fn decode(codec: &Codec, v: &Value) -> Option<ParamValue> {
    match codec {
        Codec::Level { .. } => v.as_f64().map(ParamValue::Level),
        Codec::Pan => v.as_f64().map(|p| ParamValue::Pan(p.clamp(-1.0, 1.0))),
        Codec::Toggle => v
            .as_bool()
            .or_else(|| v.as_i64().map(|n| n != 0))
            .map(ParamValue::Toggle),
        Codec::Enum(choices) => choices
            .iter()
            .position(|c| same(&c.value, v))
            .and_then(|i| u32::try_from(i).ok())
            .map(ParamValue::Enum),
        Codec::Int { .. } => v
            .as_i64()
            .or_else(|| v.as_f64().and_then(f64_to_i64))
            .map(ParamValue::Int),
        Codec::Number { .. } => v.as_f64().map(|f| ParamValue::Text(number_text(f))),
        Codec::Text => Some(ParamValue::Text(match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })),
    }
}

/// A number as text (`120`, `12.5`: `Display` drops a whole number's
/// fraction).
fn number_text(f: f64) -> String {
    f.to_string()
}

/// A whole number held as `f64`, as an `i64`.
pub(super) fn f64_to_i64(f: f64) -> Option<i64> {
    let r = f.round();
    // Exact for every integer the engine uses (|n| < 2^53).
    if r.is_finite() && r.abs() < 9_007_199_254_740_992.0 {
        format!("{r:.0}").parse().ok()
    } else {
        None
    }
}

/// JSON equality with numbers compared as numbers (`48000` == `48000.0`).
fn same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(x), Some(y)) => (x - y).abs() < 1e-9,
        _ => a == b,
    }
}

/// A param value as a wire value.
///
/// # Errors
/// Why the value doesn't fit the codec.
pub fn encode(codec: &Codec, v: &ParamValue) -> Result<Value, String> {
    let number = |f: f64| {
        serde_json::Number::from_f64(f)
            .map(Value::Number)
            .ok_or_else(|| format!("{f} is not a finite number"))
    };
    match (codec, v) {
        (Codec::Level { min, max }, ParamValue::Level(db)) => {
            if !db.is_finite() || *db < *min || *db > *max {
                return Err(format!("{db} dB is outside {min}..={max} dB"));
            }
            number(*db)
        }
        (Codec::Pan, ParamValue::Pan(p)) => {
            if !p.is_finite() || !(-1.0..=1.0).contains(p) {
                return Err(format!("pan {p} is outside -1..=1"));
            }
            number(*p)
        }
        (Codec::Toggle, ParamValue::Toggle(b)) => Ok(Value::Bool(*b)),
        (Codec::Enum(choices), ParamValue::Enum(i)) => {
            let c = usize::try_from(*i)
                .ok()
                .and_then(|i| choices.get(i))
                .ok_or_else(|| format!("option {i} does not exist ({} options)", choices.len()))?;
            if !c.enabled {
                return Err(format!("the device doesn't offer {:?} now", c.label));
            }
            Ok(c.value.clone())
        }
        (Codec::Int { min, max }, ParamValue::Int(n)) => {
            if n < min || n > max {
                return Err(format!("{n} is outside {min}..={max}"));
            }
            Ok(Value::from(*n))
        }
        (Codec::Text, ParamValue::Text(s)) => {
            if s.contains('\0') {
                return Err("text holds a NUL".to_owned());
            }
            // open-apollo's daemon reads the string `default` as "reset
            // to the default" on every property (`StateTree.set`).
            if s == "default" {
                return Err("the engine reads \"default\" as a reset".to_owned());
            }
            Ok(Value::String(s.clone()))
        }
        (Codec::Number { min, max }, ParamValue::Text(s)) => {
            let f = parse_number(s)?;
            let below = min.is_some_and(|m| f < m);
            let above = max.is_some_and(|m| f > m);
            if below || above {
                let (lo, hi) = (
                    min.unwrap_or(f64::NEG_INFINITY),
                    max.unwrap_or(f64::INFINITY),
                );
                return Err(format!("{f} is outside {lo}..={hi}"));
            }
            number(f)
        }
        (codec, v) => Err(format!("a {v:?} doesn't fit a {codec:?} param")),
    }
}

/// A number written as text, a trailing unit allowed (`120`, `95.5 Hz`).
fn parse_number(s: &str) -> Result<f64, String> {
    let digits = s.split_whitespace().next().unwrap_or_default();
    digits
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())
        .ok_or_else(|| format!("expected a number, got {s:?}"))
}

/// Whether `got` (read back) confirms `want` (written): levels within
/// half a dB (the hardware takes whole-dB preamp gain), pans within 1 %,
/// numbers written as text as numbers, everything else exactly.
#[must_use]
pub fn confirms(want: &ParamValue, got: &ParamValue) -> bool {
    match (want, got) {
        (ParamValue::Level(a), ParamValue::Level(b)) => (a - b).abs() <= 0.5,
        (ParamValue::Pan(a), ParamValue::Pan(b)) => (a - b).abs() <= 0.01,
        // A number written as text (`95.5 Hz`) reads back bare (`95.5`).
        (ParamValue::Text(a), ParamValue::Text(b)) => match (parse_number(a), parse_number(b)) {
            (Ok(x), Ok(y)) => (x - y).abs() < 1e-6,
            _ => a == b,
        },
        (a, b) => a == b,
    }
}

fn codec(prop: &Prop, hint: Hint) -> Option<Codec> {
    let numeric = matches!(prop.ty.as_str(), "float" | "int" | "int64");
    match hint {
        Hint::Level if numeric => Some(Codec::Level {
            min: prop.min.unwrap_or(-144.0),
            max: prop.max.unwrap_or(12.0),
        }),
        Hint::Pan if numeric => Some(Codec::Pan),
        Hint::Toggle if prop.ty == "bool" => Some(Codec::Toggle),
        Hint::Choice => match &prop.choices {
            Some(c) => Some(Codec::Enum(c.clone())),
            None if prop.ty == "string" => Some(Codec::Text),
            None => None,
        },
        Hint::Int if numeric => Some(Codec::Int {
            min: prop.min.and_then(f64_to_i64).unwrap_or(i64::MIN),
            max: prop.max.and_then(f64_to_i64).unwrap_or(i64::MAX),
        }),
        Hint::Text if prop.ty == "string" => Some(Codec::Text),
        _ => None,
    }
}

/// What [`build`] produces: the defs, and the values the tree holds.
#[derive(Debug, Clone, Default)]
pub struct Params {
    /// Every mapped param, in a stable order.
    pub defs: Vec<ParamDef>,
    /// Their values as the tree had them.
    pub values: HashMap<String, ParamValue>,
}

/// One property to map: (patchbay leaf, UA property, hint).
type Leaf = (&'static str, &'static str, Hint);

const STRIP: &[Leaf] = &[
    ("name", "Name", Hint::Text),
    ("level", "FaderLevel", Hint::Level),
    ("pan", "Pan", Hint::Pan),
    ("mute", "Mute", Hint::Toggle),
    ("solo", "Solo", Hint::Toggle),
    ("stereo", "Stereo", Hint::Toggle),
    ("io_type", "IOType", Hint::Choice),
    ("active", "Active", Hint::Toggle),
    ("front_selected", "SelectedOnFront", Hint::Toggle),
];

const PREAMP: &[Leaf] = &[
    ("gain", "Gain", Hint::Level),
    ("phantom", "48V", Hint::Toggle),
    ("pad", "Pad", Hint::Toggle),
    ("low_cut", "LowCut", Hint::Toggle),
    ("phase", "Phase", Hint::Toggle),
    ("hiz", "HiZ", Hint::Toggle),
];

const SEND: &[Leaf] = &[
    ("name", "Name", Hint::Text),
    ("level", "Gain", Hint::Level),
    ("pan", "Pan", Hint::Pan),
    ("mute", "Bypass", Hint::Toggle),
];

const AUX: &[Leaf] = &[
    ("name", "Name", Hint::Text),
    ("level", "FaderLevel", Hint::Level),
    ("mute", "Mute", Hint::Toggle),
    ("mono", "MixToMono", Hint::Toggle),
];

const OUTPUT: &[Leaf] = &[
    ("name", "Name", Hint::Text),
    ("io_type", "IOType", Hint::Choice),
    ("active", "Active", Hint::Toggle),
    ("source", "MixInSource", Hint::Choice),
    ("mirror", "OutputDestination", Hint::Choice),
    ("mono", "MixToMono", Hint::Toggle),
    ("mute", "Mute", Hint::Toggle),
];

const MONITOR: &[Leaf] = &[
    ("name", "Name", Hint::Text),
    ("level", "CRMonitorLevel", Hint::Level),
    ("mute", "Mute", Hint::Toggle),
    ("dim", "DimOn", Hint::Toggle),
    ("mono", "MixToMono", Hint::Toggle),
    ("source", "MixInSource", Hint::Choice),
];

/// The unit's own properties, by friendly path.
const DEVICE: &[Leaf] = &[
    ("device/name", "DeviceName", Hint::Text),
    ("device/model", "DeviceTypeID", Hint::Text),
    ("device/online", "DeviceOnline", Hint::Toggle),
    ("monitor/dim_amount", "DimAttenuation", Hint::Int),
    ("monitor/alt", "AltMonSelection", Hint::Int),
    ("digital/toslink", "TOSLink", Hint::Choice),
    ("cue/1/post_fader", "HP1SendPostFader", Hint::Toggle),
    ("cue/2/post_fader", "HP2SendPostFader", Hint::Toggle),
    ("cue/3/post_fader", "HP3SendPostFader", Hint::Toggle),
    ("cue/4/post_fader", "HP4SendPostFader", Hint::Toggle),
];

/// The engine root's properties, by friendly path.
const ROOT: &[Leaf] = &[
    ("clock/source", "ClockSource", Hint::Choice),
    ("clock/sample_rate", "SampleRate", Hint::Choice),
    ("clock/buffer_size", "BufferSize", Hint::Choice),
    ("clock/locked", "ClockLocked", Hint::Toggle),
    ("delay_comp", "MaxDelayComp", Hint::Choice),
    ("engine/version", "Version", Hint::Text),
    ("talkback/on", "TalkbackOn", Hint::Toggle),
    ("talkback/master", "TalkbackMaster", Hint::Int),
    ("talkback/mic", "TalkbackMicSelect", Hint::Int),
    ("talkback/in_monitor", "TalkbackInPhysicalCR", Hint::Toggle),
    ("cue/count", "CueBusCount", Hint::Choice),
    ("meters/clip_hold", "ClipHold", Hint::Choice),
    ("meters/peak_hold", "PeakHold", Hint::Choice),
    ("meters/post_fader", "PostFaderMetering", Hint::Toggle),
    ("dante/latency", "DanteDeviceLatency", Hint::Int),
    ("device/24db_mode", "Enable24dBMode", Hint::Toggle),
];

/// Root children that aren't walked as engine params: the units (each
/// its own device) and the I/O matrix (the router).
pub(super) const NOT_ENGINE: &[&str] = &["devices", "inputroutes", "outputroutes"];

/// One param about to be added.
struct Entry<'a> {
    path: String,
    label: String,
    ua: String,
    codec: Codec,
    prop: &'a Prop,
}

#[derive(Default)]
struct Builder {
    out: Params,
    seen_ua: HashSet<String>,
    seen_path: HashSet<String>,
}

impl Builder {
    /// Add a param unless its UA property or its path is mapped
    /// already; `false` when the path was taken (by another property).
    fn add(&mut self, entry: Entry<'_>) -> bool {
        // One UA property, one param: the event map is keyed by it.
        if self.seen_ua.contains(&entry.ua) {
            return true;
        }
        if !self.seen_path.insert(entry.path.clone()) {
            return false;
        }
        self.seen_ua.insert(entry.ua.clone());
        let name = entry.ua.rsplit('/').next().unwrap_or_default();
        let def = ParamDef {
            writable: !entry.prop.readonly
                && entry.prop.enabled != Some(false)
                && !policy::read_only(name),
            disruptive: policy::disruptive(name),
            path: entry.path,
            label: entry.label,
            ua: entry.ua,
            codec: entry.codec,
        };
        if let Some(v) = entry.prop.value.as_ref().and_then(|v| def.decode(v)) {
            self.out.values.insert(def.path.clone(), v);
        }
        self.out.defs.push(def);
        true
    }

    /// The curated leaves of one node.
    fn leaves(&mut self, node: &Node, at: &At, leaves: &[Leaf]) {
        for (leaf, prop_name, hint) in leaves {
            let Some(prop) = node.prop(prop_name) else {
                continue;
            };
            let Some(codec) = codec(prop, *hint) else {
                continue;
            };
            let label = generic::labelled(
                &format!("{} {}", at.what, leaf.replace('_', " ")),
                prop_name,
            );
            self.add(Entry {
                path: format!("{}/{leaf}", at.path),
                label,
                ua: format!("{}/{prop_name}", at.ua),
                codec,
                prop,
            });
        }
    }

    /// Curated properties of a node, each under a path of its own
    /// (`ROOT`, `DEVICE`): (path, property, hint).
    fn named(&mut self, node: &Node, ua_base: &str, table: &[Leaf]) {
        for (path, prop_name, hint) in table {
            let Some(prop) = node.prop(prop_name) else {
                continue;
            };
            let Some(codec) = codec(prop, *hint) else {
                continue;
            };
            self.add(Entry {
                path: (*path).to_owned(),
                label: generic::labelled(&path.replace(['/', '_'], " "), prop_name),
                ua: format!("{ua_base}/{prop_name}"),
                codec,
                prop,
            });
        }
    }

    /// Every property of `node` (and below) no curated table took.
    fn rest(&mut self, node: &Node, at: &At) {
        for f in generic::walk(node, at) {
            let Some(codec) = generic::codec(f.name, f.prop) else {
                tracing::trace!(ua = %f.ua, ty = %f.prop.ty, "apollo: property of an unknown type");
                continue;
            };
            let entry = |path: String| Entry {
                path,
                label: f.label.clone(),
                ua: f.ua.clone(),
                codec: codec.clone(),
                prop: f.prop,
            };
            if !self.add(entry(f.path.clone())) {
                self.add(entry(f.raw_path.clone()));
            }
        }
    }

    fn sends(&mut self, node: &Node, at: &At) {
        let Some(sends) = node.child("sends") else {
            return;
        };
        for (i, send) in sends.indexed() {
            let n = i.saturating_add(1);
            let send_name = name_of(send).unwrap_or_else(|| format!("send {n}"));
            let send_at = At::new(
                format!("{}/sends/{i}", at.ua),
                format!("{}/send/{n}", at.path),
                format!("{} → {send_name}", at.what),
            );
            self.leaves(send, &send_at, SEND);
        }
    }

    fn input(&mut self, input: &Node, at: &At) {
        self.leaves(input, at, STRIP);
        if let Some(pre) = input.at("preamps/0") {
            let pre_at = At::new(
                format!("{}/preamps/0", at.ua),
                format!("{}/preamp", at.path),
                format!("{} preamp", at.what),
            );
            self.leaves(pre, &pre_at, PREAMP);
        }
        self.sends(input, at);
        self.rest(input, at);
    }

    fn aux(&mut self, aux: &Node, at: &At) {
        self.leaves(aux, at, AUX);
        self.sends(aux, at);
        self.rest(aux, at);
    }

    fn output(&mut self, output: &Node, at: &At, monitor: bool) {
        self.leaves(output, at, if monitor { MONITOR } else { OUTPUT });
        self.rest(output, at);
    }
}

fn name_of(node: &Node) -> Option<String> {
    node.prop("Name")
        .and_then(Prop::str)
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
}

/// Whether an output node is the monitor (control room) output.
#[must_use]
pub fn is_monitor(output: &Node) -> bool {
    output.prop("IOType").and_then(Prop::str) == Some("Monitor")
}

/// Where item `i` of a device collection (`/devices/0/inputs`) sits:
/// its UA path, its patchbay path (1-based), the words its labels start
/// with.
fn item_at(collection: &str, singular: &str, i: u32, node: &Node) -> At {
    let n = i.saturating_add(1);
    At::new(
        format!("{collection}/{i}"),
        format!("{singular}/{n}"),
        name_of(node).unwrap_or_else(|| format!("{singular} {n}")),
    )
}

/// Map a unit's tree into params.
///
/// `root` carries the root properties (clock, sample rate, version,
/// talkback) and the engine's own branches (`openapollo`, `dante`,
/// `pluginscenes`, …) read recursively; `device` is `/devices/<index>`
/// read recursively.
///
/// The curated paths come first; everything else the tree holds follows
/// under the path [`generic::walk`] gives it.
#[must_use]
pub fn build(root: &Node, index: u32, device: &Node) -> Params {
    let mut b = Builder::default();
    let dev = format!("/devices/{index}");

    b.named(root, "", ROOT);
    b.named(device, &dev, DEVICE);

    if let Some(inputs) = device.child("inputs") {
        for (i, input) in inputs.indexed() {
            b.input(input, &item_at(&format!("{dev}/inputs"), "input", i, input));
        }
    }
    if let Some(auxs) = device.child("auxs") {
        for (i, aux) in auxs.indexed() {
            b.aux(aux, &item_at(&format!("{dev}/auxs"), "aux", i, aux));
        }
    }
    if let Some(outputs) = device.child("outputs") {
        let monitor = outputs
            .indexed()
            .find(|(_, o)| is_monitor(o))
            .map(|(i, _)| i);
        for (i, output) in outputs.indexed() {
            if monitor == Some(i) {
                let at = At::new(format!("{dev}/outputs/{i}"), "monitor", "monitor");
                b.output(output, &at, true);
            } else {
                b.output(
                    output,
                    &item_at(&format!("{dev}/outputs"), "output", i, output),
                    false,
                );
            }
        }
    }

    b.rest(
        &without(device, &["inputs", "auxs", "outputs"]),
        &At::new(dev.as_str(), "device", "device"),
    );
    b.rest(&without(root, NOT_ENGINE), &At::new("", "engine", "engine"));
    b.out
}

/// `node` without the children named in `skip` (walked on their own).
fn without(node: &Node, skip: &[&str]) -> Node {
    Node {
        properties: node.properties.clone(),
        children: node
            .children
            .iter()
            .filter(|(k, _)| !skip.contains(&k.as_str()))
            .cloned()
            .collect(),
    }
}
