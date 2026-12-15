//! UA tree properties ↔ patchbay params: the path grammar, kinds read
//! off each property's own description, value decode/encode.
//!
//! Paths (1-based, like Console's strips):
//!
//! | patchbay path | UA property (under `/devices/<d>`) |
//! |---|---|
//! | `input/<n>/{name,level,pan,mute,solo,stereo,io_type,active}` | `inputs/<n-1>/{Name,FaderLevel,Pan,Mute,Solo,Stereo,IOType,Active}` |
//! | `input/<n>/preamp/{gain,48v,pad,low_cut,phase,hiz}` | `inputs/<n-1>/preamps/0/{Gain,48V,Pad,LowCut,Phase,HiZ}` |
//! | `input/<n>/send/<s>/{name,level,pan,mute}` | `inputs/<n-1>/sends/<s-1>/{Name,Gain,Pan,Bypass}` |
//! | `aux/<n>/{name,level,mute,mono}`, `aux/<n>/send/<s>/…` | `auxs/<n-1>/{Name,FaderLevel,Mute,MixToMono}`, `…/sends/…` |
//! | `output/<n>/{name,io_type,active,source,mirror,mono,mute}` | `outputs/<n-1>/{Name,IOType,Active,MixInSource,OutputDestination,MixToMono,Mute}` |
//! | `monitor/{name,level,mute,dim,mono,source}` | the output whose `IOType` is `Monitor`: `{Name,CRMonitorLevel,Mute,DimOn,MixToMono,MixInSource}` |
//! | `monitor/{dim_amount,alt}` | `DimAttenuation`, `AltMonSelection` |
//! | `device/{name,model,online}` | `DeviceName`, `DeviceTypeID`, `DeviceOnline` |
//! | `clock/{source,sample_rate}` (disruptive), `clock/locked` | root `/ClockSource`, `/SampleRate`, `/ClockLocked` |
//! | `delay_comp` (disruptive) | root `/MaxDelayComp` |
//! | `engine/version` | root `/Version` |
//!
//! Levels are written as dB (`FaderLevel`, `Gain`, `CRMonitorLevel`),
//! never the `…Tapered` 0..1 companions Console drags.

use std::collections::HashMap;

use patchbay::device::{ParamKind, ParamValue};
use serde_json::Value;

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
            Codec::Text => ParamKind::Text,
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
        Codec::Text => Some(ParamValue::Text(match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })),
    }
}

/// A whole number held as `f64`, as an `i64`.
fn f64_to_i64(f: f64) -> Option<i64> {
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
        (codec, v) => Err(format!("a {v:?} doesn't fit a {codec:?} param")),
    }
}

/// Whether `got` (read back) confirms `want` (written): levels within
/// half a dB (the hardware takes whole-dB preamp gain), pans within 1 %,
/// everything else exactly.
#[must_use]
pub fn confirms(want: &ParamValue, got: &ParamValue) -> bool {
    match (want, got) {
        (ParamValue::Level(a), ParamValue::Level(b)) => (a - b).abs() <= 0.5,
        (ParamValue::Pan(a), ParamValue::Pan(b)) => (a - b).abs() <= 0.01,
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

struct Builder {
    out: Params,
    seen_ua: std::collections::HashSet<String>,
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
];

const PREAMP: &[Leaf] = &[
    ("gain", "Gain", Hint::Level),
    ("48v", "48V", Hint::Toggle),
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

const DEVICE: &[Leaf] = &[
    ("device/name", "DeviceName", Hint::Text),
    ("device/model", "DeviceTypeID", Hint::Text),
    ("device/online", "DeviceOnline", Hint::Toggle),
    ("monitor/dim_amount", "DimAttenuation", Hint::Int),
    ("monitor/alt", "AltMonSelection", Hint::Int),
];

/// Root properties: (path, property, hint, disruptive).
const ROOT: &[(&str, &str, Hint, bool)] = &[
    ("clock/source", "ClockSource", Hint::Choice, true),
    ("clock/sample_rate", "SampleRate", Hint::Choice, true),
    ("clock/locked", "ClockLocked", Hint::Toggle, false),
    ("delay_comp", "MaxDelayComp", Hint::Choice, true),
    ("engine/version", "Version", Hint::Text, false),
];

/// Properties the engine owns: never written, whatever the tree says.
const READ_ONLY: &[&str] = &[
    "Active",
    "DeviceTypeID",
    "DeviceOnline",
    "ClockLocked",
    "Version",
];

impl Builder {
    fn add(
        &mut self,
        path: String,
        label: String,
        ua: String,
        prop: &Prop,
        hint: Hint,
        disruptive: bool,
    ) {
        let Some(codec) = codec(prop, hint) else {
            return;
        };
        // One UA property, one param: the event map is keyed by it.
        if !self.seen_ua.insert(ua.clone()) {
            return;
        }
        let name = ua.rsplit('/').next().unwrap_or_default();
        let writable = !prop.readonly && prop.enabled != Some(false) && !READ_ONLY.contains(&name);
        let def = ParamDef {
            path,
            label,
            ua,
            codec,
            writable,
            disruptive,
        };
        if let Some(v) = prop.value.as_ref().and_then(|v| def.decode(v)) {
            self.out.values.insert(def.path.clone(), v);
        }
        self.out.defs.push(def);
    }

    fn leaves(&mut self, node: &Node, ua_base: &str, path_base: &str, what: &str, leaves: &[Leaf]) {
        for (leaf, prop_name, hint) in leaves {
            if let Some(prop) = node.prop(prop_name) {
                self.add(
                    format!("{path_base}/{leaf}"),
                    format!("{what} {}", leaf.replace('_', " ")),
                    format!("{ua_base}/{prop_name}"),
                    prop,
                    *hint,
                    false,
                );
            }
        }
    }

    fn sends(&mut self, node: &Node, ua_base: &str, path_base: &str, what: &str) {
        let Some(sends) = node.child("sends") else {
            return;
        };
        for (i, send) in sends.indexed() {
            let n = i.saturating_add(1);
            let send_name = name_of(send).unwrap_or_else(|| format!("send {n}"));
            self.leaves(
                send,
                &format!("{ua_base}/sends/{i}"),
                &format!("{path_base}/send/{n}"),
                &format!("{what} → {send_name}"),
                SEND,
            );
        }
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

/// Map a unit's tree: `root` carries the root properties (clock, sample
/// rate, version), `device` is `/devices/<index>` read recursively.
#[must_use]
pub fn build(root: &Node, index: u32, device: &Node) -> Params {
    let mut b = Builder {
        out: Params::default(),
        seen_ua: std::collections::HashSet::new(),
    };
    let dev = format!("/devices/{index}");

    for (path, prop_name, hint, disruptive) in ROOT {
        if let Some(prop) = root.prop(prop_name) {
            b.add(
                (*path).to_owned(),
                path.replace(['/', '_'], " "),
                format!("/{prop_name}"),
                prop,
                *hint,
                *disruptive,
            );
        }
    }
    for (path, prop_name, hint) in DEVICE {
        if let Some(prop) = device.prop(prop_name) {
            b.add(
                (*path).to_owned(),
                path.replace(['/', '_'], " "),
                format!("{dev}/{prop_name}"),
                prop,
                *hint,
                false,
            );
        }
    }

    if let Some(inputs) = device.child("inputs") {
        for (i, input) in inputs.indexed() {
            let n = i.saturating_add(1);
            let ua = format!("{dev}/inputs/{i}");
            let path = format!("input/{n}");
            let what = name_of(input).unwrap_or_else(|| format!("input {n}"));
            b.leaves(input, &ua, &path, &what, STRIP);
            if let Some(pre) = input.at("preamps/0") {
                b.leaves(
                    pre,
                    &format!("{ua}/preamps/0"),
                    &format!("{path}/preamp"),
                    &format!("{what} preamp"),
                    PREAMP,
                );
            }
            b.sends(input, &ua, &path, &what);
        }
    }
    if let Some(auxs) = device.child("auxs") {
        for (i, aux) in auxs.indexed() {
            let n = i.saturating_add(1);
            let ua = format!("{dev}/auxs/{i}");
            let path = format!("aux/{n}");
            let what = name_of(aux).unwrap_or_else(|| format!("aux {n}"));
            b.leaves(aux, &ua, &path, &what, AUX);
            b.sends(aux, &ua, &path, &what);
        }
    }
    if let Some(outputs) = device.child("outputs") {
        let mut monitor_done = false;
        for (i, output) in outputs.indexed() {
            let n = i.saturating_add(1);
            let ua = format!("{dev}/outputs/{i}");
            if !monitor_done && is_monitor(output) {
                monitor_done = true;
                b.leaves(output, &ua, "monitor", "monitor", MONITOR);
                continue;
            }
            let what = name_of(output).unwrap_or_else(|| format!("output {n}"));
            b.leaves(output, &ua, &format!("output/{n}"), &what, OUTPUT);
        }
    }
    b.out
}
