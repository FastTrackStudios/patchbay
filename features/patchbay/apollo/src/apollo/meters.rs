//! Apollo level meters through the UA Mixer Engine.
//!
//! Every input, output and aux strip has `…/meters/0/{MeterLevel,
//! MeterPeakLevel, MeterClip}` in the engine's tree (dB, `-77` the
//! floor; a clip flag). The engine sends them only to a client that
//! subscribes, at its meter rate (~33 Hz) and only when they move, so
//! the adapter subscribes while someone reads `meters` and unsubscribes
//! once nobody has for [`METER_HOLD`]. Everything here is pure: which
//! strips there are (from the mapped params), the paths to subscribe,
//! what a push says, and the readings it adds up to.

use std::collections::HashMap;
use std::time::Duration;

use patchbay::device::{MeterReading, ParamValue};
use serde_json::Value;

use crate::apollo::params::ParamDef;

/// How long meters stay subscribed after the last `meters` call.
pub const METER_HOLD: Duration = Duration::from_secs(10);

/// The engines' meter floor (each meter's `min` in every captured tree):
/// at or below it a channel is silent.
pub const FLOOR_DB: f64 = -77.0;

/// A strip kind, as the tree names its collection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Strip {
    /// `inputs`.
    Input,
    /// `auxs`.
    Aux,
    /// `outputs`.
    Output,
}

impl Strip {
    const fn collection(self) -> &'static str {
        match self {
            Self::Input => "inputs",
            Self::Aux => "auxs",
            Self::Output => "outputs",
        }
    }

    /// The meter group, as patchbay's params name the strip (`input/4`).
    const fn group(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Aux => "aux",
            Self::Output => "output",
        }
    }

    const fn display(self) -> &'static str {
        match self {
            Self::Input => "Input",
            Self::Aux => "Aux",
            Self::Output => "Output",
        }
    }

    fn parse(collection: &str) -> Option<Self> {
        [Self::Input, Self::Aux, Self::Output]
            .into_iter()
            .find(|s| s.collection() == collection)
    }
}

/// One metered strip: its kind, its 0-based index in the tree, and the
/// param holding its name (`input/4/name`), if it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Metered {
    /// Strip kind.
    pub strip: Strip,
    /// 0-based index in the tree.
    pub index: u32,
    /// Path of the strip's name param.
    pub name_param: Option<String>,
}

/// Which meter property a push carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prop {
    /// `MeterPeakLevel` (dB).
    Peak,
    /// `MeterClip` (bool).
    Clip,
}

/// The strips of unit `unit` that have meters: every input, aux and
/// output strip the mapped params name, in tree order.
#[must_use]
pub fn metered<'a>(defs: impl IntoIterator<Item = &'a ParamDef>, unit: u32) -> Vec<Metered> {
    let prefix = format!("/devices/{unit}/");
    let mut found: HashMap<(Strip, u32), Option<String>> = HashMap::new();
    for d in defs {
        let Some((strip, index, rest)) = d.ua.strip_prefix(&prefix).and_then(strip_of) else {
            continue;
        };
        let name = found.entry((strip, index)).or_default();
        if rest == "Name" {
            *name = Some(d.path.clone());
        }
    }
    let mut out: Vec<Metered> = found
        .into_iter()
        .map(|((strip, index), name_param)| Metered {
            strip,
            index,
            name_param,
        })
        .collect();
    out.sort_by_key(|m| (m.strip, m.index));
    out
}

/// The value paths to subscribe for `m`'s meter.
#[must_use]
pub fn paths(unit: u32, m: &Metered) -> [String; 2] {
    let base = format!(
        "/devices/{unit}/{}/{}/meters/0",
        m.strip.collection(),
        m.index
    );
    [
        format!("{base}/MeterPeakLevel/value"),
        format!("{base}/MeterClip/value"),
    ]
}

/// What a push on `path` is, when it is one of unit `unit`'s strip meters.
#[must_use]
pub fn parse_push(path: &str, unit: u32) -> Option<(Strip, u32, Prop)> {
    let rest = path.strip_prefix(&format!("/devices/{unit}/"))?;
    let (strip, index, rest) = strip_of(rest)?;
    let prop = match rest.strip_prefix("meters/0/")? {
        "MeterPeakLevel/value" => Prop::Peak,
        "MeterClip/value" => Prop::Clip,
        _ => return None,
    };
    Some((strip, index, prop))
}

/// The latest reading of every metered strip.
#[derive(Debug, Clone, Default)]
pub struct Readings {
    by_strip: HashMap<(Strip, u32), (f64, bool)>,
}

impl Readings {
    /// Take one push's value; `false` when it doesn't decode.
    pub fn apply(&mut self, strip: Strip, index: u32, prop: Prop, data: &Value) -> bool {
        let entry = self
            .by_strip
            .entry((strip, index))
            .or_insert((f64::NEG_INFINITY, false));
        match prop {
            Prop::Peak => data.as_f64().map(|db| entry.0 = silence_below_floor(db)),
            Prop::Clip => data.as_bool().map(|c| entry.1 = c),
        }
        .is_some()
    }

    /// Every strip's reading, named from `values` (the params mirror),
    /// at the floor until its first push.
    #[must_use]
    pub fn readings(
        &self,
        strips: &[Metered],
        values: &HashMap<String, ParamValue>,
    ) -> Vec<MeterReading> {
        strips
            .iter()
            .map(|m| {
                let (peak, clip) = self
                    .by_strip
                    .get(&(m.strip, m.index))
                    .copied()
                    .unwrap_or((f64::NEG_INFINITY, false));
                let channel = u16::try_from(m.index.saturating_add(1)).unwrap_or(u16::MAX);
                let name = m.name_param.as_ref().and_then(|p| match values.get(p) {
                    Some(ParamValue::Text(t)) if !t.trim().is_empty() => Some(t.clone()),
                    _ => None,
                });
                MeterReading {
                    clip,
                    ..MeterReading::from_peak(
                        m.strip.group(),
                        channel,
                        name.unwrap_or_else(|| format!("{} {channel}", m.strip.display())),
                        peak,
                    )
                }
            })
            .collect()
    }
}

/// `inputs/3/Name` → (input, 3, `Name`).
fn strip_of(rest: &str) -> Option<(Strip, u32, &str)> {
    let (collection, rest) = rest.split_once('/')?;
    let strip = Strip::parse(collection)?;
    let (index, rest) = rest.split_once('/')?;
    Some((strip, index.parse().ok()?, rest))
}

fn silence_below_floor(db: f64) -> f64 {
    if db.is_nan() || db <= FLOOR_DB {
        f64::NEG_INFINITY
    } else {
        db
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::apollo::params::Codec;
    use serde_json::json;

    fn def(path: &str, ua: &str) -> ParamDef {
        ParamDef {
            path: path.to_owned(),
            label: String::new(),
            ua: ua.to_owned(),
            codec: Codec::Text,
            writable: true,
            disruptive: false,
        }
    }

    fn strips() -> Vec<Metered> {
        let defs = [
            def("output/1/name", "/devices/0/outputs/0/Name"),
            def("input/2/level", "/devices/0/inputs/1/FaderLevel"),
            def("input/1/name", "/devices/0/inputs/0/Name"),
            def("input/1/level", "/devices/0/inputs/0/FaderLevel"),
            def("aux/1/name", "/devices/0/auxs/0/Name"),
            def("x/1/name", "/devices/1/inputs/0/Name"),
            def("monitor/level", "/devices/0/CRMonitorLevel"),
        ];
        metered(&defs, 0)
    }

    #[test]
    fn strips_come_from_the_mapped_params_in_tree_order() {
        let s = strips();
        let got: Vec<(Strip, u32, Option<&str>)> = s
            .iter()
            .map(|m| (m.strip, m.index, m.name_param.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                (Strip::Input, 0, Some("input/1/name")),
                (Strip::Input, 1, None),
                (Strip::Aux, 0, Some("aux/1/name")),
                (Strip::Output, 0, Some("output/1/name")),
            ]
        );
        assert_eq!(
            paths(0, &s[1]),
            [
                "/devices/0/inputs/1/meters/0/MeterPeakLevel/value",
                "/devices/0/inputs/1/meters/0/MeterClip/value",
            ]
        );
    }

    #[test]
    fn pushes_parse_and_add_up_to_readings() {
        let s = strips();
        let mut r = Readings::default();
        let peak = parse_push("/devices/0/inputs/0/meters/0/MeterPeakLevel/value", 0);
        assert_eq!(peak, Some((Strip::Input, 0, Prop::Peak)));
        assert!(r.apply(Strip::Input, 0, Prop::Peak, &json!(-12.5)));
        assert!(r.apply(Strip::Output, 0, Prop::Clip, &json!(true)));
        assert!(r.apply(Strip::Aux, 0, Prop::Peak, &json!(-77.0)));
        assert!(!r.apply(Strip::Aux, 0, Prop::Peak, &json!("loud")));
        assert_eq!(
            parse_push("/devices/0/inputs/0/meters/0/MeterLevel/value", 0),
            None
        );
        assert_eq!(
            parse_push("/devices/1/inputs/0/meters/0/MeterClip/value", 0),
            None
        );
        assert_eq!(parse_push("/devices/0/inputs/0/Mute/value", 0), None);

        let names = HashMap::from([
            (
                "input/1/name".to_owned(),
                ParamValue::Text("Kick".to_owned()),
            ),
            ("aux/1/name".to_owned(), ParamValue::Text(" ".to_owned())),
        ]);
        let out = r.readings(&s, &names);
        assert_eq!(out[0].label, "Kick");
        assert_eq!(out[0].peak_db.to_bits(), (-12.5_f64).to_bits());
        assert!(out[0].has_signal() && !out[0].is_clipping());
        assert_eq!((out[1].label.as_str(), out[1].channel), ("Input 2", 2));
        assert!(out[1].peak_db.is_infinite(), "no push yet: the floor");
        assert_eq!(out[2].label, "Aux 1");
        assert!(out[2].peak_db.is_infinite(), "-77 dB is the floor");
        assert!(out[3].is_clipping() && out[3].group == "output");
    }
}
