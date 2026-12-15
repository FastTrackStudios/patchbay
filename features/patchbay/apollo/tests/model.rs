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
        !def(defs, "input/1/preamp/48v").writable,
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
