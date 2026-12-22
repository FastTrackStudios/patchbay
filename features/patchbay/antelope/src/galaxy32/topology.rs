//! What the Galaxy32 does between its crosspoints.
//!
//! The routing pages say which source each output slot takes; the AFX
//! rack, the mic modeller, the surround processor and the four mixers
//! are slots on one page and sources on another. This is the hop between
//! the two, and which pages are Dante, and which are the computer.

use std::collections::HashMap;

use patchbay::proto::{DeviceChannel, DevicePortGroup, DeviceView, FlowStage};
use patchbay::topology::{DeviceTopology, Hop, Unit, strip_stop};

/// Inserts: `(name, in, out)`; channel `n` in is channel `n` out.
const INSERTS: [(&str, &str, &str); 3] = [
    ("AFX", "AFX_IN0", "AFX_OUT0"),
    ("Mic modelling", "MIC_IN0", "MIC_OUT0"),
    ("Surround", "SURROUND_IN0", "SURROUND_OUT0"),
];
/// How many mixers it has.
const MIXERS: u16 = 4;

fn groups(ids: [&str; 2]) -> Vec<String> {
    ids.map(str::to_owned).to_vec()
}

fn channels(groups: &[DevicePortGroup]) -> HashMap<&str, u16> {
    groups.iter().map(|g| (g.id.as_str(), g.channels)).collect()
}

/// The Galaxy's inside as `view` has it now: a mixer strip that is muted
/// or down stops its hop.
#[must_use]
pub fn topology(view: &DeviceView) -> DeviceTopology {
    let slots = channels(&view.outputs);
    let sources = channels(&view.inputs);
    let mut units = Vec::new();
    let mut hops = Vec::new();
    for (name, into, out) in INSERTS {
        units.push(Unit {
            name: name.to_owned(),
            stage: FlowStage::Insert,
            inputs: vec![into.to_owned()],
            outputs: vec![out.to_owned()],
            through: true,
        });
        let n = slots
            .get(into)
            .copied()
            .unwrap_or(0)
            .min(sources.get(out).copied().unwrap_or(0));
        hops.extend((0..n).map(|ch| Hop {
            from: DeviceChannel::new(into, ch),
            to: DeviceChannel::new(out, ch),
            stopped: String::new(),
        }));
    }
    for m in 0..MIXERS {
        let (into, out) = (format!("MIXER_IN{m}"), format!("MIXER_OUT{m}"));
        let mix = m.saturating_add(1);
        let master = strip_stop(
            view,
            &format!("mixer/{mix}/master/mute"),
            &format!("mixer/{mix}/master/level"),
        );
        for ch in 0..slots.get(into.as_str()).copied().unwrap_or(0) {
            let strip = ch.saturating_add(1);
            let own = strip_stop(
                view,
                &format!("mixer/{mix}/strip/{strip}/mute"),
                &format!("mixer/{mix}/strip/{strip}/level"),
            );
            let stopped = match (own.is_empty(), master.is_empty()) {
                (false, _) => own,
                (true, false) => format!("mix {master}"),
                (true, true) => own,
            };
            for lr in 0..sources.get(out.as_str()).copied().unwrap_or(0) {
                hops.push(Hop {
                    from: DeviceChannel::new(into.clone(), ch),
                    to: DeviceChannel::new(out.clone(), lr),
                    stopped: stopped.clone(),
                });
            }
        }
        units.push(Unit {
            name: format!("Mix {mix}"),
            stage: FlowStage::Mix,
            inputs: vec![into],
            outputs: vec![out],
            through: false,
        });
    }
    DeviceTopology {
        units,
        hops,
        dante_rx: groups(["DANTE_IN0", "DANTE_IN1"]),
        dante_tx: groups(["DANTE_OUT0", "DANTE_OUT1"]),
        capture: groups(["COM_REC0", "COM_REC1"]),
        playback: groups(["COM_PLAY0", "COM_PLAY1"]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchbay::proto::{
        DeviceLinkState, DeviceParamKind, DeviceParamValue, DeviceSummary, ParamView,
    };

    fn bank(id: &str, channels: u16) -> DevicePortGroup {
        DevicePortGroup {
            id: id.into(),
            name: id.into(),
            channels,
        }
    }

    fn muted(path: &str) -> ParamView {
        ParamView {
            path: path.into(),
            label: String::new(),
            kind: DeviceParamKind::Toggle,
            value: DeviceParamValue::Toggle(true),
            writable: true,
            disruptive: false,
        }
    }

    fn view(params: Vec<ParamView>) -> DeviceView {
        DeviceView {
            summary: DeviceSummary {
                id: String::new(),
                name: "galaxy32".into(),
                kind: "antelope-galaxy32".into(),
                vendor: String::new(),
                model: "Galaxy32".into(),
                serial: String::new(),
                firmware: String::new(),
                transport: String::new(),
                state: DeviceLinkState::Online,
                error: String::new(),
            },
            inputs: vec![
                bank("AFX_OUT0", 32),
                bank("MIXER_OUT0", 2),
                bank("MIXER_OUT1", 2),
            ],
            outputs: vec![
                bank("AFX_IN0", 32),
                bank("MIXER_IN0", 32),
                bank("MIXER_IN1", 32),
            ],
            routes: Vec::new(),
            params,
        }
    }

    fn stop(t: &DeviceTopology, group: &str, channel: u16) -> Vec<String> {
        t.hops
            .iter()
            .filter(|h| h.from == DeviceChannel::new(group, channel))
            .map(|h| h.stopped.clone())
            .collect()
    }

    #[test]
    fn a_strip_reaches_both_sides_of_its_own_mix() {
        let t = topology(&view(vec![
            muted("mixer/1/strip/3/mute"),
            muted("mixer/2/master/mute"),
        ]));
        assert_eq!(stop(&t, "MIXER_IN0", 0), ["", ""]);
        assert_eq!(stop(&t, "MIXER_IN0", 2), ["muted", "muted"]);
        assert_eq!(stop(&t, "MIXER_IN1", 2), ["mix muted", "mix muted"]);
        assert_eq!(stop(&t, "AFX_IN0", 4), [""]);
        assert_eq!(t.hops.len(), 32 + 64 + 64);
    }
}
