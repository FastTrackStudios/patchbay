//! The Apollo family as Architect hosts it: linked in beside the Patchbay
//! core, its `build` adds the family to the core's engine, and the core's
//! actions reach an Apollo like any device.
//!
//! The engine keeps off the machine's audio, its network and its real
//! engines: a free loopback port, a scratch config whose `devices`
//! section lists only `apollo`, pinned to a fake UA Mixer Engine on
//! another loopback port, no `PipeWire` connection, and `PATCHBAY_LAN=off`
//! (no Bonjour, no probe of this machine's engine ports). One test
//! function: the engine and the family registrations are one per process.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::time::{Duration, Instant};

use architect::action::ActionList;
use architect_extensions::extensions::Extensions;
use architect_extensions::host::{Host, SharedSections};
use architect_extensions::install::Installs;
use architect_settings::Registry;
use common::fake_engine::{Fake, OA_TWINX};
use futures::executor::block_on;
use serde_json::{Value, json};

fn run(list: &ActionList, id: &str, args: &Value) -> Result<Value, String> {
    block_on(list.run_json_async(id, args.to_string().as_bytes()))
        .map(|out| serde_json::from_slice(&out).unwrap_or(Value::Null))
        .map_err(|e| e.to_string())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

#[test]
fn the_apollo_extension_adds_the_family_and_its_unit_reads_through_the_core() {
    // The fake engine, on the engine's runtime (it outlives this call).
    let fake: Fake = block_on(patchbay::server::spawn(Fake::start(OA_TWINX))).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("patchbay.styx");
    std::fs::write(
        &config,
        format!(
            "devices ({{name apollo, kind uaudio-apollo, addr \"{}\"}})\n",
            fake.addr
        ),
    )
    .unwrap();
    let addr = format!("127.0.0.1:{}", free_port());
    // SAFETY: before anything in this process reads the environment
    // (nextest runs each test in a process of its own; the fake's runtime
    // reads none of these).
    unsafe {
        std::env::set_var("PATCHBAY_CONFIG", &config);
        std::env::set_var("PATCHBAY_ADDR", &addr);
        std::env::set_var("PATCHBAY_PIPEWIRE", "off");
        std::env::set_var("PATCHBAY_LAN", "off");
    }

    let list = ActionList::new();
    let host = Host::new(list.clone(), SharedSections::new(Registry::new()));
    let ext = Extensions::new(host, Installs::new(tmp.path().join("installs")))
        .with_linked(&patchbay::ext::Patchbay)
        .unwrap()
        .with_linked(&patchbay_apollo::ext::Apollo)
        .unwrap();
    ext.install_contribution_actions().unwrap();
    let _ = ext.sync();

    // The core's engine has the family, after the built-ins.
    let families = run(&list, "PATCHBAY_FAMILIES", &json!({})).unwrap();
    let apollo = families.as_array().unwrap().last().cloned().unwrap();
    assert_eq!(apollo["kind"], "uaudio-apollo", "{families}");
    assert_eq!(apollo["label"], "Universal Audio Apollo");
    assert_eq!(apollo["origin"], "linked");
    assert_eq!(apollo["available"], true);
    assert_eq!(apollo["discovers"], true);

    // The hub connects the unit through it.
    let start = Instant::now();
    let unit = loop {
        let devices = run(&list, "PATCHBAY_DEVICE_LIST", &json!({})).unwrap();
        let unit = devices
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == "apollo")
            .cloned()
            .unwrap();
        if unit["state"] == "Online" || unit["state"] == "online" {
            break unit;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "apollo never came online: {unit}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(unit["kind"], "uaudio-apollo");
    assert_eq!(unit["vendor"], "Universal Audio");
    assert_eq!(unit["id"], "uaudio:apollo-twin-x:apollo");

    // `device show apollo`: params and the I/O matrix, through the core.
    let shown = run(&list, "PATCHBAY_DEVICE_SHOW", &json!({"id": "apollo"})).unwrap();
    let params = shown["params"].as_array().unwrap();
    assert!(params.len() > 300, "{} params", params.len());
    assert!(params.iter().any(|p| p["path"] == "input/1/preamp/gain"));
    assert!(params.iter().any(|p| p["path"] == "monitor/level"));
    assert!(fake_sets_nothing(&fake), "connecting wrote to the engine");
}

fn fake_sets_nothing(fake: &Fake) -> bool {
    block_on(patchbay::server::spawn({
        let st = std::sync::Arc::clone(&fake.state);
        async move { st.lock().await.sets().is_empty() }
    }))
    .unwrap()
}
