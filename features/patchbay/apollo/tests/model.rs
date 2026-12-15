//! The UA tree → patchbay's model, pure, on trees captured from UA's own
//! engine and from open-apollo's daemon.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::fake_engine::{OA_TWINX, OA_X16D, UA_X16D_X4};
use patchbay::device::{ChannelRef, ParamKind, ParamValue};
use patchbay_apollo::protocol::tree::Node;
use patchbay_apollo::{
    Field, Matrix, ParamDef, Side, Unit, build_params, confirms, model_slug, parse_route_path,
    read_table,
};

fn tree(fixture: &str) -> Node {
    Node::from_json(&serde_json::from_str(fixture).unwrap())
}

fn def<'a>(defs: &'a [ParamDef], path: &str) -> &'a ParamDef {
    defs.iter()
        .find(|d| d.path == path)
        .unwrap_or_else(|| panic!("no {path}"))
}

#[test]
fn identity_comes_from_the_tree() {
    let ua = tree(UA_X16D_X4);
    let x16d = Unit::read(&ua, 0, ua.at("devices/0").unwrap(), 2);
    assert_eq!(
        (x16d.name.as_str(), x16d.model.as_str()),
        ("Apollo x16D", "Apollo x16D")
    );
    assert!(x16d.online);
    // Two units on one engine: the root serial is ambiguous, the
    // hardware id is not.
    assert_eq!(x16d.serial, None);
    assert_eq!(
        x16d.device_id("apollo").as_str(),
        "uaudio:apollo-x16d:hw1265815588"
    );
    let x4 = Unit::read(&ua, 1, ua.at("devices/1").unwrap(), 2);
    assert_eq!(x4.model, "Apollo x4 Gen 2");
    assert!(!x4.online);
    assert_ne!(x4.unit_key(), x16d.unit_key());

    // A single-unit engine's root serial is the unit's.
    let one = Unit::read(&ua, 0, ua.at("devices/0").unwrap(), 1);
    assert_eq!(one.serial.as_deref(), Some("1234567890123"));
    assert_eq!(
        one.device_id("apollo").as_str(),
        "uaudio:apollo-x16d:1234567890123"
    );

    // open-apollo: serial `N/A`, hardware id 1 for every unit → the
    // config entry's name stands in.
    let oa = tree(OA_TWINX);
    let twin = Unit::read(&oa, 0, oa.at("devices/0").unwrap(), 1);
    assert_eq!(twin.serial, None);
    assert_eq!(twin.hw_id, None);
    assert_eq!(
        twin.device_id("apollo-2").as_str(),
        "uaudio:apollo-twin-x:apollo-2"
    );
    assert_eq!(twin.unit_key(), "apollo-twin-x/Apollo Twin X");
    assert!(twin.matches("twin x") || twin.matches("Apollo Twin X"));
    assert!(twin.matches("apollo-twin-x"));
    assert!(!twin.matches("Apollo x16D"));
    assert_eq!(model_slug("Apollo x4 Gen 2"), "apollo-x4-gen-2");
}

#[test]
fn params_take_kind_range_and_choices_from_each_property() {
    let ua = tree(UA_X16D_X4);
    let p = build_params(&ua, 0, ua.at("devices/0").unwrap());
    let defs = &p.defs;

    let fader = def(defs, "input/1/level");
    assert_eq!(fader.ua, "/devices/0/inputs/0/FaderLevel");
    assert_eq!(
        fader.kind(),
        ParamKind::Level {
            min_db: -144.0,
            max_db: 12.0
        }
    );
    assert!(fader.writable && !fader.disruptive);
    assert_eq!(fader.label, "DANTE 1 level");
    assert_eq!(p.values["input/1/name"], ParamValue::Text("DANTE 1".into()));
    assert_eq!(def(defs, "input/1/pan").kind(), ParamKind::Pan);
    assert_eq!(
        def(defs, "input/1/io_type").kind(),
        ParamKind::Enum {
            options: vec!["Line".into(), "Mic".into(), "Dante".into()]
        }
    );
    assert_eq!(p.values["input/1/io_type"], ParamValue::Enum(2));

    // Read only: what the engine marks readonly or not enabled now.
    assert!(!def(defs, "input/1/active").writable);
    assert!(
        !def(defs, "input/1/preamp/phantom").writable,
        "+48V is off on a Dante input"
    );
    assert!(!def(defs, "device/online").writable);
    assert!(!def(defs, "clock/locked").writable);

    // Sends are named for their bus.
    assert_eq!(
        def(defs, "input/1/send/3/level").label,
        "DANTE 1 → CUE 1 level"
    );
    assert_eq!(
        def(defs, "input/1/send/1/mute").ua,
        "/devices/0/inputs/0/sends/0/Bypass"
    );
    assert_eq!(def(defs, "aux/1/level").ua, "/devices/0/auxs/0/FaderLevel");

    // The monitor section, off the output whose IOType is Monitor.
    let mon = def(defs, "monitor/level");
    assert_eq!(mon.ua, "/devices/0/outputs/22/CRMonitorLevel");
    assert_eq!(
        mon.kind(),
        ParamKind::Level {
            min_db: -96.0,
            max_db: 0.0
        }
    );
    assert_eq!(def(defs, "monitor/dim").ua, "/devices/0/outputs/22/DimOn");
    assert!(!defs.iter().any(|d| d.path.starts_with("output/23/")));
    assert_eq!(
        def(defs, "output/19/source").ua,
        "/devices/0/outputs/18/MixInSource"
    );
    assert_eq!(
        def(defs, "output/19/mirror").ua,
        "/devices/0/outputs/18/OutputDestination"
    );

    // Clock, rate and delay compensation drop audio.
    let clock = def(defs, "clock/source");
    assert!(clock.disruptive);
    assert_eq!(p.values["clock/source"], ParamValue::Enum(3));
    let rate = def(defs, "clock/sample_rate");
    assert!(rate.disruptive);
    match rate.kind() {
        ParamKind::Enum { options } => assert_eq!(options[1], "48 kHz"),
        k => panic!("{k:?}"),
    }
    assert_eq!(p.values["clock/sample_rate"], ParamValue::Enum(1));
    assert!(def(defs, "delay_comp").disruptive);

    // One UA property, one param.
    let mut uas: Vec<&str> = defs.iter().map(|d| d.ua.as_str()).collect();
    uas.sort_unstable();
    let n = uas.len();
    uas.dedup();
    assert_eq!(uas.len(), n);
}

#[test]
fn values_are_checked_before_they_go_out() {
    let oa = tree(OA_TWINX);
    let p = build_params(&oa, 0, oa.at("devices/0").unwrap());
    let fader = def(&p.defs, "input/1/level");
    assert_eq!(
        fader.encode(&ParamValue::Level(-6.0)).unwrap(),
        serde_json::json!(-6.0)
    );
    assert!(fader.encode(&ParamValue::Level(20.0)).is_err());
    assert!(fader.encode(&ParamValue::Level(f64::NAN)).is_err());
    assert!(fader.encode(&ParamValue::Toggle(true)).is_err());
    let hp = def(&p.defs, "output/6/source");
    assert_eq!(
        hp.encode(&ParamValue::Enum(2)).unwrap(),
        serde_json::json!("cue2")
    );
    assert!(hp.encode(&ParamValue::Enum(99)).is_err());
    let gain = def(&p.defs, "input/1/preamp/gain");
    assert_eq!(p.values["input/1/preamp/gain"], ParamValue::Level(27.0));
    assert!(gain.writable);

    // Preamp gain lands on whole dB: half a dB counts as confirmed.
    assert!(confirms(&ParamValue::Level(27.4), &ParamValue::Level(27.0)));
    assert!(!confirms(
        &ParamValue::Level(30.0),
        &ParamValue::Level(27.0)
    ));
    assert!(!confirms(&ParamValue::Enum(1), &ParamValue::Enum(2)));

    // A choice the engine doesn't offer right now is refused.
    let ua = tree(UA_X16D_X4);
    let p = build_params(&ua, 0, ua.at("devices/0").unwrap());
    let mirror = def(&p.defs, "output/19/mirror");
    let ParamKind::Enum { options } = mirror.kind() else {
        panic!()
    };
    let off = options.iter().position(|o| o == "Dante 3-4").unwrap();
    assert!(
        mirror
            .encode(&ParamValue::Enum(u32::try_from(off).unwrap()))
            .is_err()
    );
}

#[test]
fn the_io_matrix_is_a_router() {
    let ua = tree(UA_X16D_X4);
    let m = Matrix::new(
        read_table(ua.at("inputroutes").unwrap()),
        read_table(ua.at("outputroutes").unwrap()),
        None,
    );
    let outs = m.output_groups();
    assert_eq!(outs[0].id, "DAW_IN");
    assert_eq!(outs[0].channels, 34);
    let ids: Vec<&str> = outs.iter().map(|g| g.id.as_str()).collect();
    assert!(
        ids.contains(&"OUT.CtrlRoom") && ids.contains(&"OUT.Cue"),
        "{ids:?}"
    );
    let ins = m.input_groups();
    let dante = ins.iter().find(|g| g.id == "IN.Dante").unwrap();
    assert_eq!(dante.channels, 16);
    assert_eq!(ins.last().unwrap().id, "DAW_OUT");
    assert_eq!(ins.last().unwrap().channels, 36);

    let xp = m.crosspoints();
    let src = |group: &str, ch: u16| {
        xp.iter()
            .find(|c| c.output == ChannelRef::new(group, ch))
            .unwrap()
            .source
            .clone()
    };
    assert_eq!(src("DAW_IN", 0), Some(ChannelRef::new("IN.Dante", 0)));
    assert_eq!(src("DAW_IN", 26), Some(ChannelRef::new("IN.CtrlRoom", 0)));
    // Playback 1-2 go to the monitor; CUE 1 L is playback 29.
    assert_eq!(src("OUT.CtrlRoom", 0), Some(ChannelRef::new("DAW_OUT", 0)));
    assert_eq!(src("OUT.Cue", 0), Some(ChannelRef::new("DAW_OUT", 28)));

    // A push moves one entry; the group survives a None.
    let mut m2 = m.clone();
    assert!(m2.update(Side::Input, 0, Field::IoType, &serde_json::json!("None")));
    let xp2 = m2.crosspoints();
    assert_eq!(
        xp2.iter()
            .find(|c| c.output == ChannelRef::new("DAW_IN", 0))
            .unwrap()
            .source,
        None
    );
    assert_eq!(m2.input_groups(), m.input_groups());
    assert!(!m2.update(Side::Input, 999, Field::Channel, &serde_json::json!(1)));

    assert_eq!(
        parse_route_path("/inputroutes/3/IOType/value"),
        Some((Side::Input, 3, Field::IoType))
    );
    assert_eq!(
        parse_route_path("/outputroutes/12/ChannelIndex/value"),
        Some((Side::Output, 12, Field::Channel))
    );
    assert_eq!(parse_route_path("/inputroutes/3/Name/value"), None);

    // open-apollo's x16D tree maps the same way.
    let oa = tree(OA_X16D);
    let p = build_params(&oa, 0, oa.at("devices/0").unwrap());
    assert!(p.defs.iter().any(|d| d.path == "monitor/level"));
    assert!(p.defs.len() > 500, "{}", p.defs.len());
}

/// Every property's UA path in `node` and below, minus what is not a
/// param: meters, the scene lists, the router, `…Tapered`, `Type`.
fn tree_props(node: &Node, ua: &str, out: &mut Vec<String>) {
    for name in node.properties.keys() {
        let skipped = name == "Type"
            || name == "MeterPulse"
            || name.ends_with("Tapered")
            || name.starts_with("Meter");
        if !skipped {
            out.push(format!("{ua}/{name}"));
        }
    }
    for (key, child) in &node.children {
        let not_params = [
            "meters",
            "scenes",
            "asioinputs",
            "asiooutputs",
            "inputroutes",
            "outputroutes",
        ];
        if not_params.contains(&key.as_str()) || (ua.is_empty() && key == "devices") {
            continue;
        }
        tree_props(child, &format!("{ua}/{key}"), out);
    }
}

#[test]
fn every_property_the_tree_holds_is_a_param() {
    for fixture in [UA_X16D_X4, OA_TWINX, OA_X16D] {
        let root = tree(fixture);
        let device = root.at("devices/0").unwrap();
        let p = build_params(&root, 0, device);
        let mapped: std::collections::HashSet<&str> =
            p.defs.iter().map(|d| d.ua.as_str()).collect();
        let mut want = Vec::new();
        tree_props(&root, "", &mut want);
        tree_props(device, "/devices/0", &mut want);
        let missing: Vec<&String> = want
            .iter()
            .filter(|u| !mapped.contains(u.as_str()))
            .collect();
        assert!(missing.is_empty(), "unmapped: {missing:?}");
        // One path per param.
        let mut paths: Vec<&str> = p.defs.iter().map(|d| d.path.as_str()).collect();
        let n = paths.len();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), n);
    }
}

#[test]
fn the_common_controls_have_friendly_paths() {
    let oa = tree(OA_TWINX);
    let p = build_params(&oa, 0, oa.at("devices/0").unwrap());
    let defs = &p.defs;

    let phantom = def(defs, "input/1/preamp/phantom");
    assert_eq!(phantom.ua, "/devices/0/inputs/0/preamps/0/48V");
    assert!(phantom.disruptive, "+48V needs --allow-disruptive");
    assert_eq!(
        def(defs, "input/1/preamp/gain").ua,
        "/devices/0/inputs/0/preamps/0/Gain"
    );
    assert!(!def(defs, "input/1/preamp/gain").disruptive);
    assert_eq!(
        def(defs, "input/1/preamp/hiz").ua,
        "/devices/0/inputs/0/preamps/0/HiZ"
    );

    assert_eq!(def(defs, "talkback/on").ua, "/TalkbackOn");
    assert_eq!(def(defs, "cue/count").ua, "/CueBusCount");
    assert!(def(defs, "cue/count").disruptive);
    assert_eq!(
        def(defs, "cue/1/post_fader").ua,
        "/devices/0/HP1SendPostFader"
    );
    let buffer = def(defs, "clock/buffer_size");
    assert!(buffer.disruptive);
    assert_eq!(buffer.label, "clock buffer size (samples)");
    assert!(def(defs, "digital/toslink").disruptive);
    assert_eq!(def(defs, "dante/latency").label, "dante latency (µs)");

    // The rest of the tree, under the path its place gives it.
    let safe = def(defs, "input/1/solo_safe");
    assert_eq!(safe.ua, "/devices/0/inputs/0/SoloSafe");
    assert!(safe.writable);
    assert_eq!(def(defs, "engine/tempo").label, "engine tempo (BPM)");
    // Engine-owned and command properties are read only.
    assert!(!def(defs, "engine/serial_number").writable);
    assert!(
        !def(defs, "engine/sleep").writable,
        "a write sleeps the unit"
    );
    assert!(!def(defs, "input/1/send/1/id").writable);
}

#[test]
fn numbers_that_are_not_levels_go_as_text() {
    let oa = tree(OA_TWINX);
    let p = build_params(&oa, 0, oa.at("devices/0").unwrap());
    let freq = def(&p.defs, "monitor/bass_mgr_x_over_freq");
    assert_eq!(freq.kind(), ParamKind::Text);
    assert_eq!(freq.label, "monitor bass mgr x over freq (Hz)");
    assert_eq!(p.values[&freq.path], ParamValue::Text("80".into()));
    assert_eq!(
        freq.encode(&ParamValue::Text("95.5 Hz".into())).unwrap(),
        serde_json::json!(95.5)
    );
    assert!(freq.encode(&ParamValue::Text("200".into())).is_err());
    assert!(freq.encode(&ParamValue::Text("loud".into())).is_err());
    assert!(confirms(
        &ParamValue::Text("95.5 Hz".into()),
        &ParamValue::Text("95.5".into())
    ));
}
