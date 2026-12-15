//! The adapter against an in-process fake UA Mixer Engine serving trees
//! captured from real engines: reads, writes with read-back, disruptive
//! guards, pushes, the I/O matrix, going offline.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::time::Duration;

use common::fake_engine::{Fake, OA_TWINX, UA_X16D_X4};
use patchbay::device::{
    ChannelRef, DeviceAdapter, DeviceError, DeviceEvent, ParamValue, WriteGuard,
};
use patchbay_apollo::{ApolloAdapter, ApolloOptions};
use serde_json::json;
use tokio::sync::broadcast;

async fn connect(fake: &Fake, index: u32) -> ApolloAdapter {
    ApolloAdapter::connect_with(
        fake.addr,
        ApolloOptions {
            device_index: index,
            fallback_id: "test".into(),
            readback_timeout: Duration::from_millis(400),
            rescan_debounce: Duration::from_millis(20),
            ..ApolloOptions::default()
        },
    )
    .await
    .unwrap()
}

/// The next event matching `want`, within a second.
async fn next(
    rx: &mut broadcast::Receiver<DeviceEvent>,
    want: impl Fn(&DeviceEvent) -> bool + Send + Sync,
) -> DeviceEvent {
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let ev = rx.recv().await.unwrap();
            if want(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("no such event")
}

#[tokio::test]
async fn connecting_reads_and_subscribes_and_writes_nothing() {
    let fake = Fake::start(UA_X16D_X4).await;
    let a = connect(&fake, 0).await;
    let info = a.info();
    assert_eq!(info.id.as_str(), "uaudio:apollo-x16d:hw1265815588");
    assert_eq!(info.vendor, "Universal Audio");
    assert_eq!(info.model, "Apollo x16D");
    assert!(info.online);

    let snap = a.current().await.unwrap();
    assert_eq!(
        snap.param("input/1/name").unwrap().value,
        ParamValue::Text("DANTE 1".into())
    );
    assert_eq!(snap.outputs[0].id, "DAW_IN");
    assert_eq!(
        snap.source_of(&ChannelRef::new("DAW_IN", 0)),
        Some(Some(&ChannelRef::new("IN.Dante", 0)))
    );

    let st = fake.state.lock().await;
    assert_eq!(st.sets().len(), 0, "{:?}", st.sets());
    assert!(
        st.log
            .iter()
            .all(|l| l.starts_with("get ") || l.starts_with("subscribe "))
    );
    assert!(
        st.log
            .iter()
            .any(|l| l == "subscribe /devices/0/inputs/0/FaderLevel/value")
    );
    assert!(
        st.log
            .iter()
            .any(|l| l == "subscribe /inputroutes/0/IOType/value")
    );
    // The plug-in catalogue is never read.
    assert!(!st.log.iter().any(|l| l == "get /?recursive=1"));
    drop(st);
}

#[tokio::test]
async fn a_write_is_read_back_and_announced() {
    let fake = Fake::start(OA_TWINX).await;
    let a = connect(&fake, 0).await;
    let mut rx = a.subscribe();

    a.set_param("input/1/level", ParamValue::Level(-6.5))
        .await
        .unwrap();
    assert_eq!(
        fake.state.lock().await.sets(),
        ["set /devices/0/inputs/0/FaderLevel/value -6.5"]
    );
    let ev = next(
        &mut rx,
        |e| matches!(e, DeviceEvent::ParamChanged { path, .. } if path == "input/1/level"),
    )
    .await;
    assert_eq!(
        ev,
        DeviceEvent::ParamChanged {
            path: "input/1/level".into(),
            value: ParamValue::Level(-6.5)
        }
    );
    assert_eq!(
        a.current()
            .await
            .unwrap()
            .param("input/1/level")
            .unwrap()
            .value,
        ParamValue::Level(-6.5)
    );
    // The read-back is a get of the value.
    assert!(
        fake.state
            .lock()
            .await
            .log
            .iter()
            .any(|l| l == "get /devices/0/inputs/0/FaderLevel/value")
    );

    // Names go out quoted.
    a.set_param("input/2/name", ParamValue::Text("Bass DI".into()))
        .await
        .unwrap();
    assert_eq!(
        fake.state
            .lock()
            .await
            .value("/devices/0/inputs/1/Name/value"),
        Some(json!("Bass DI"))
    );
    a.set_param("input/1/preamp/phase", ParamValue::Toggle(false))
        .await
        .unwrap();
    // A Hi-Z jack is in: the engine says +48V is not available (`enabled:
    // false`), so it is read only.
    assert_eq!(
        a.set_param("input/1/preamp/phantom", ParamValue::Toggle(false))
            .await
            .unwrap_err(),
        DeviceError::ReadOnly("input/1/preamp/phantom".into())
    );
    a.set_param("output/6/source", ParamValue::Enum(2))
        .await
        .unwrap();
    assert_eq!(
        fake.state
            .lock()
            .await
            .value("/devices/0/outputs/5/MixInSource/value"),
        Some(json!("cue2"))
    );
}

#[tokio::test]
async fn guards_refuse_before_anything_is_sent() {
    let fake = Fake::start(OA_TWINX).await;
    let a = connect(&fake, 0).await;

    let e = a
        .set_param("clock/sample_rate", ParamValue::Enum(3))
        .await
        .unwrap_err();
    assert_eq!(e, DeviceError::DisruptiveWrite("clock/sample_rate".into()));
    let e = a
        .set_param("clock/locked", ParamValue::Toggle(false))
        .await
        .unwrap_err();
    assert_eq!(e, DeviceError::ReadOnly("clock/locked".into()));
    let e = a
        .set_param("nope", ParamValue::Toggle(false))
        .await
        .unwrap_err();
    assert_eq!(e, DeviceError::UnknownParam("nope".into()));
    let e = a
        .set_param("input/1/level", ParamValue::Level(40.0))
        .await
        .unwrap_err();
    assert!(matches!(e, DeviceError::InvalidValue { .. }), "{e:?}");
    assert_eq!(fake.state.lock().await.sets().len(), 0);

    // With the opt-in it goes.
    a.apply_param(
        "clock/source",
        ParamValue::Enum(1),
        WriteGuard::AllowDisruptive,
    )
    .await
    .unwrap();
    assert_eq!(
        fake.state.lock().await.sets(),
        ["set /ClockSource/value \"S/PDIF\""]
    );
}

#[tokio::test]
async fn a_write_the_engine_does_not_take_is_not_confirmed() {
    let fake = Fake::start(OA_TWINX).await;
    fake.state
        .lock()
        .await
        .hold
        .insert("/devices/0/inputs/0/Mute/value".into());
    let a = connect(&fake, 0).await;
    let mut rx = a.subscribe();
    let before = a
        .current()
        .await
        .unwrap()
        .param("input/1/mute")
        .unwrap()
        .value
        .clone();
    let e = a
        .set_param("input/1/mute", ParamValue::Toggle(false))
        .await
        .unwrap_err();
    assert!(
        matches!(e, DeviceError::Protocol(ref m) if m.contains("not confirmed")),
        "{e:?}"
    );
    // The mirror keeps what the engine holds.
    assert_eq!(
        a.current()
            .await
            .unwrap()
            .param("input/1/mute")
            .unwrap()
            .value,
        before
    );
    assert_eq!(before, ParamValue::Toggle(true));
    assert!(rx.try_recv().is_err(), "nothing changed, nothing announced");
}

#[tokio::test]
async fn pushes_from_other_clients_become_events() {
    let fake = Fake::start(OA_TWINX).await;
    let a = connect(&fake, 0).await;
    let mut rx = a.subscribe();
    fake.change("/devices/0/outputs/4/CRMonitorLevel/value", json!(-20.0))
        .await;
    let ev = next(&mut rx, |e| matches!(e, DeviceEvent::ParamChanged { .. })).await;
    assert_eq!(
        ev,
        DeviceEvent::ParamChanged {
            path: "monitor/level".into(),
            value: ParamValue::Level(-20.0)
        }
    );
    fake.change("/inputroutes/0/ChannelIndex/value", json!(2))
        .await;
    let ev = next(&mut rx, |e| matches!(e, DeviceEvent::RouteChanged(_))).await;
    let DeviceEvent::RouteChanged(c) = ev else {
        panic!()
    };
    assert_eq!(c.output, ChannelRef::new("DAW_IN", 0));
    assert_eq!(c.source, Some(ChannelRef::new("IN.MicLineHiZ", 1)));

    // A Mic/Line switch reshapes the strip: everything is re-read.
    fake.change("/devices/0/inputs/1/IOType/value", json!("Mic"))
        .await;
    next(&mut rx, |e| *e == DeviceEvent::SnapshotReplaced).await;
}

#[tokio::test]
async fn routes_are_written_entry_by_entry_and_read_back() {
    let fake = Fake::start(OA_TWINX).await;
    let a = connect(&fake, 0).await;
    let mut rx = a.subscribe();

    // DAW input 1 ← virtual 3.
    a.set_route(
        ChannelRef::new("DAW_IN", 0),
        Some(ChannelRef::new("IN.Virtual", 2)),
    )
    .await
    .unwrap();
    assert_eq!(
        fake.state.lock().await.sets(),
        [
            "set /inputroutes/0/IOType/value \"Virtual\"",
            "set /inputroutes/0/ChannelIndex/value 3"
        ]
    );
    let ev = next(&mut rx, |e| matches!(e, DeviceEvent::RouteChanged(_))).await;
    assert_eq!(
        ev,
        DeviceEvent::RouteChanged(patchbay::device::Crosspoint {
            output: ChannelRef::new("DAW_IN", 0),
            source: Some(ChannelRef::new("IN.Virtual", 2)),
        })
    );

    // Monitor L ← playback 5: playback 1 stops going there first.
    a.set_route(
        ChannelRef::new("OUT.CtrlRoom", 0),
        Some(ChannelRef::new("DAW_OUT", 4)),
    )
    .await
    .unwrap();
    let snap = a.current().await.unwrap();
    assert_eq!(
        snap.source_of(&ChannelRef::new("OUT.CtrlRoom", 0)),
        Some(Some(&ChannelRef::new("DAW_OUT", 4)))
    );
    let st = fake.state.lock().await;
    assert_eq!(
        st.value("/outputroutes/0/IOType/value"),
        Some(json!("None"))
    );
    assert_eq!(
        st.value("/outputroutes/4/IOType/value"),
        Some(json!("CtrlRoom"))
    );
    assert_eq!(
        st.value("/outputroutes/4/ChannelIndex/value"),
        Some(json!(1))
    );
    drop(st);

    // Silence.
    a.set_route(ChannelRef::new("DAW_IN", 1), None)
        .await
        .unwrap();
    assert_eq!(
        a.current()
            .await
            .unwrap()
            .source_of(&ChannelRef::new("DAW_IN", 1)),
        Some(None)
    );

    // Unknown ports are refused before anything is sent.
    let n = fake.state.lock().await.sets().len();
    for (out, src) in [
        (
            ChannelRef::new("DAW_IN", 99),
            Some(ChannelRef::new("IN.Virtual", 0)),
        ),
        (
            ChannelRef::new("DAW_IN", 0),
            Some(ChannelRef::new("IN.Virtual", 40)),
        ),
        (
            ChannelRef::new("DAW_IN", 0),
            Some(ChannelRef::new("Nope", 0)),
        ),
        (
            ChannelRef::new("OUT.Cue", 0),
            Some(ChannelRef::new("IN.Virtual", 0)),
        ),
    ] {
        assert!(a.set_route(out, src).await.is_err());
    }
    assert_eq!(fake.state.lock().await.sets().len(), n);
}

#[tokio::test]
async fn only_the_first_unit_carries_the_matrix() {
    let fake = Fake::start(UA_X16D_X4).await;
    let x4 = connect(&fake, 1).await;
    assert_eq!(x4.info().model, "Apollo x4 Gen 2");
    assert!(!x4.info().online);
    let snap = x4.current().await.unwrap();
    assert!(snap.inputs.is_empty() && snap.routes.is_empty());
    assert!(snap.param("input/1/preamp/gain").is_some());
    let e = x4
        .set_route(ChannelRef::new("DAW_IN", 0), None)
        .await
        .unwrap_err();
    assert!(matches!(e, DeviceError::Unsupported(_)), "{e:?}");
    // A unit the engine doesn't have.
    assert!(
        ApolloAdapter::connect_with(
            fake.addr,
            ApolloOptions {
                device_index: 7,
                ..ApolloOptions::default()
            }
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn a_closed_connection_is_offline() {
    let fake = Fake::start(OA_TWINX).await;
    let a = connect(&fake, 0).await;
    let mut rx = a.subscribe();
    fake.kick();
    next(&mut rx, |e| *e == DeviceEvent::Offline).await;
    assert!(!a.info().online);
    assert_eq!(
        a.set_param("input/1/mute", ParamValue::Toggle(true))
            .await
            .unwrap_err(),
        DeviceError::Offline
    );
}

#[tokio::test]
async fn a_full_snapshot_rereads_the_engine() {
    let fake = Fake::start(OA_TWINX).await;
    let a = connect(&fake, 0).await;
    // Changed behind the adapter's back, with no push (no subscriber).
    {
        let mut st = fake.state.lock().await;
        for c in st.conns.values_mut() {
            c.subs.clear();
        }
    }
    fake.change("/devices/0/inputs/0/Solo/value", json!(true))
        .await;
    assert_eq!(
        a.snapshot()
            .await
            .unwrap()
            .param("input/1/solo")
            .unwrap()
            .value,
        ParamValue::Toggle(true)
    );
}
