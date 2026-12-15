//! The wire layer, pure: framing, commands, messages, the tree.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use common::fake_engine::{OA_TWINX, UA_X16D_X4};
use patchbay_apollo::protocol::command::{Command, value_path};
use patchbay_apollo::protocol::framing::{Decoder, encode};
use patchbay_apollo::protocol::message::{Body, Message};
use patchbay_apollo::protocol::tree::Node;
use serde_json::json;

#[test]
fn messages_are_split_on_nul_whatever_the_reads() {
    let mut d = Decoder::new();
    assert_eq!(d.feed(b"{\"path\":\"/a\",").unwrap().len(), 0);
    let got = d
        .feed(b"\"data\":1}\0\0{\"path\":\"/b\",\"data\":2}\0{\"pa")
        .unwrap();
    assert_eq!(
        got,
        vec![
            "{\"path\":\"/a\",\"data\":1}".to_owned(),
            "{\"path\":\"/b\",\"data\":2}".to_owned()
        ]
    );
    assert_eq!(d.pending(), 4);
    assert!(d.feed(b"\xff\xfe\0").is_err());
    assert_eq!(encode("get /"), b"get /\0".to_vec());
}

#[test]
fn commands_are_text_with_json_values() {
    let text = |c: Command| c.text().unwrap();
    assert_eq!(
        text(Command::get("/devices/0/DeviceName/value")),
        "get /devices/0/DeviceName/value"
    );
    assert_eq!(text(Command::get_recursive("/")), "get /?recursive=1");
    // Strings are quoted (and escaped), as the engine expects.
    assert_eq!(
        text(Command::set("/ClockSource", json!("Dante"))),
        "set /ClockSource/value \"Dante\""
    );
    assert_eq!(
        text(Command::set(
            "/devices/0/inputs/0/Name",
            json!("Kick \"In\"")
        )),
        "set /devices/0/inputs/0/Name/value \"Kick \\\"In\\\"\""
    );
    assert_eq!(
        text(Command::set(
            "/devices/0/inputs/0/FaderLevel/value",
            json!(-6.5)
        )),
        "set /devices/0/inputs/0/FaderLevel/value -6.5"
    );
    assert_eq!(
        text(Command::set("/devices/0/inputs/0/Mute", json!(true))),
        "set /devices/0/inputs/0/Mute/value true"
    );
    assert_eq!(
        text(Command::Subscribe {
            path: "/SampleRate/value".into()
        }),
        "subscribe /SampleRate/value"
    );
    assert_eq!(
        Command::get_recursive("/devices/0").reply_path(),
        "/devices/0"
    );
    assert_eq!(value_path("/x/Mute"), "/x/Mute/value");
    assert_eq!(value_path("/x/Mute/value"), "/x/Mute/value");

    // Paths the engine would read as two tokens, or with a query, and
    // non-scalar values, never go out.
    assert!(Command::get("/a b").text().is_err());
    assert!(Command::get("relative").text().is_err());
    assert!(Command::get("/a?recursive=1").text().is_err());
    assert!(Command::set("/x", json!({"a": 1})).text().is_err());
    assert!(
        Command::Set {
            path: "/x/Mute".into(),
            value: json!(true)
        }
        .text()
        .is_err()
    );
}

#[test]
fn replies_pushes_errors_and_batches_parse() {
    let m =
        Message::parse(r#"{"path":"/devices/0/DeviceName/value","data":"Apollo x16D"}"#).unwrap();
    assert_eq!(m.len(), 1);
    assert_eq!(m[0].path, "/devices/0/DeviceName/value");
    assert_eq!(m[0].data(), Some(&json!("Apollo x16D")));

    let e =
        Message::parse(r#"{"path": "/nonexistent", "error": "Unable to resolve path for get."}"#)
            .unwrap();
    assert_eq!(
        e[0].body,
        Body::Error("Unable to resolve path for get.".into())
    );

    let multi = Message::parse(
        r#"{"path":"multi","data":[{"path":"/a/value","data":1},{"path":"/b/value","data":false}]}"#,
    )
    .unwrap();
    assert_eq!(multi.len(), 2);
    assert_eq!(multi[1].path, "/b/value");

    assert!(Message::parse("[1,2]").is_err());
    assert!(Message::parse(r#"{"data":1}"#).is_err());
}

#[test]
fn the_tree_reads_choices_ranges_and_numbered_children() {
    let ua = Node::from_json(&serde_json::from_str(UA_X16D_X4).unwrap());
    let rate = ua.prop("SampleRate").unwrap();
    let choices = rate.choices.as_ref().unwrap();
    assert_eq!(choices[1].label, "48 kHz");
    assert_eq!(choices[1].value, json!(48000));
    assert_eq!(rate.i64(), Some(48000));
    let clock = ua.prop("ClockSource").unwrap();
    assert_eq!(
        clock
            .choices
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| c.label.as_str())
            .collect::<Vec<_>>(),
        ["Internal", "Word Clock", "AES/EBU", "Dante"]
    );

    let inputs = ua.at("devices/0/inputs").unwrap();
    let keys: Vec<u32> = inputs.indexed().map(|(i, _)| i).collect();
    assert_eq!(keys.len(), 28);
    assert!(
        keys.windows(2).all(|w| w[0] < w[1]),
        "numeric order: {keys:?}"
    );
    let fader = inputs.child("0").unwrap().prop("FaderLevel").unwrap();
    assert_eq!((fader.min, fader.max), (Some(-144.0), Some(12.0)));
    let v48 = ua
        .at("devices/0/inputs/0/preamps/0")
        .unwrap()
        .prop("48V")
        .unwrap();
    assert_eq!(v48.enabled, Some(false));
    assert!(
        ua.at("devices/0/inputs/0")
            .unwrap()
            .prop("Active")
            .unwrap()
            .readonly
    );

    // Output destinations list objects with `enabled`.
    let od = ua
        .at("devices/0/outputs/18")
        .unwrap()
        .prop("OutputDestination")
        .unwrap();
    let od = od.choices.as_ref().unwrap();
    assert!(od.iter().any(|c| !c.enabled));

    let oa = Node::from_json(&serde_json::from_str(OA_TWINX).unwrap());
    assert_eq!(
        oa.at("devices/0")
            .unwrap()
            .prop("DeviceName")
            .unwrap()
            .str(),
        Some("Apollo Twin X")
    );
}
