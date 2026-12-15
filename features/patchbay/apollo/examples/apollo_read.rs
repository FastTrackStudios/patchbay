//! Read-only smoke test against live UA Mixer Engines: the units each
//! serves, the I/O matrix, and a mixer snapshot.
//!
//! ```bash
//! cargo run -p patchbay-apollo --features server --example apollo_read                 # 127.0.0.1:4710 and :4810
//! cargo run -p patchbay-apollo --features server --example apollo_read -- 10.0.0.5:4710
//! cargo run -p patchbay-apollo --features server --example apollo_read -- --discover   # + Bonjour
//! ```
//!
//! Sends only `get` and `subscribe`: it never changes anything.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::net::SocketAddr;
use std::time::Duration;

use patchbay::device::{DeviceAdapter, DeviceSnapshot, ParamKind, ParamValue};
use patchbay_apollo::{ApolloAdapter, ApolloOptions, discovery, probe_all};

fn value(snap: &DeviceSnapshot, path: &str) -> String {
    let Some(p) = snap.param(path) else {
        return "-".to_owned();
    };
    match (&p.value, &p.kind) {
        (ParamValue::Level(db), _) if *db <= -144.0 => "-inf".to_owned(),
        (ParamValue::Level(db), _) => format!("{db:.1}"),
        (ParamValue::Pan(x), _) => format!("{x:+.2}"),
        (ParamValue::Toggle(b), _) => if *b { "on" } else { "off" }.to_owned(),
        (ParamValue::Enum(i), ParamKind::Enum { options }) => usize::try_from(*i)
            .ok()
            .and_then(|i| options.get(i))
            .cloned()
            .unwrap_or_else(|| format!("#{i}")),
        (ParamValue::Int(n), _) => n.to_string(),
        (ParamValue::Text(t), _) => t.clone(),
        (v, _) => format!("{v:?}"),
    }
}

fn print_unit(snap: &DeviceSnapshot) {
    let i = &snap.info;
    println!(
        "== {} — {} ({}), serial {}, via {:?}",
        i.id,
        value(snap, "device/name"),
        i.model,
        i.serial.as_deref().unwrap_or("none"),
        i.transport
    );
    println!(
        "   engine {}  clock {} @ {}  locked {}  delay comp {}",
        value(snap, "engine/version"),
        value(snap, "clock/source"),
        value(snap, "clock/sample_rate"),
        value(snap, "clock/locked"),
        value(snap, "delay_comp"),
    );
    println!(
        "   monitor {} dB  mute {}  dim {}  mono {}  source {}",
        value(snap, "monitor/level"),
        value(snap, "monitor/mute"),
        value(snap, "monitor/dim"),
        value(snap, "monitor/mono"),
        value(snap, "monitor/source"),
    );
    println!("   params: {}", snap.params.len());

    println!("   inputs (active):");
    for n in 1u32.. {
        let base = format!("input/{n}");
        if snap.param(&format!("{base}/name")).is_none() {
            break;
        }
        if value(snap, &format!("{base}/active")) == "off" {
            continue;
        }
        let preamp = if snap.param(&format!("{base}/preamp/gain")).is_some() {
            format!(
                "  preamp {} dB 48V {} pad {} ø {}",
                value(snap, &format!("{base}/preamp/gain")),
                value(snap, &format!("{base}/preamp/phantom")),
                value(snap, &format!("{base}/preamp/pad")),
                value(snap, &format!("{base}/preamp/phase")),
            )
        } else {
            String::new()
        };
        println!(
            "     {n:>2} {:<12} {:<6} fader {:>6}  pan {:>5}  mute {:<3} solo {:<3}{preamp}",
            value(snap, &format!("{base}/name")),
            value(snap, &format!("{base}/io_type")),
            value(snap, &format!("{base}/level")),
            value(snap, &format!("{base}/pan")),
            value(snap, &format!("{base}/mute")),
            value(snap, &format!("{base}/solo")),
        );
    }
    println!("   outputs:");
    for n in 1u32.. {
        let base = format!("output/{n}");
        if snap.param(&format!("{base}/name")).is_none() {
            if snap
                .param(&format!("output/{}/name", n.saturating_add(1)))
                .is_none()
            {
                break;
            }
            continue;
        }
        println!(
            "     {n:>2} {:<22} {:<9} source {:<8} mirror {}",
            value(snap, &format!("{base}/name")),
            value(snap, &format!("{base}/io_type")),
            value(snap, &format!("{base}/source")),
            value(snap, &format!("{base}/mirror")),
        );
    }

    if snap.outputs.is_empty() {
        println!("   I/O matrix: (carried by the engine's first unit)");
    } else {
        let groups = |gs: &[patchbay::device::PortGroup]| {
            gs.iter()
                .map(|g| format!("{}[{}]", g.id, g.channels))
                .collect::<Vec<_>>()
                .join(" ")
        };
        println!("   I/O matrix sources: {}", groups(&snap.inputs));
        println!("   I/O matrix dests:   {}", groups(&snap.outputs));
        for c in &snap.routes {
            let src = c
                .source
                .as_ref()
                .map_or_else(|| "—".to_owned(), ToString::to_string);
            println!("     {:<16} ← {src}", c.output.to_string());
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let discover = args.iter().any(|a| a == "--discover");
    let mut addrs: Vec<SocketAddr> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .filter_map(|a| a.parse().ok())
        .collect();
    if addrs.is_empty() {
        addrs = if discover {
            discovery::candidates(Duration::from_secs(2)).await
        } else {
            discovery::local_endpoints(2)
        };
    }
    println!("probing {addrs:?}");
    let found = probe_all(&addrs, Duration::from_secs(2)).await;
    if found.is_empty() {
        eprintln!("no UA Mixer Engine answered");
        return;
    }
    for f in &found {
        println!(
            "found {} unit {}: {} ({}) online {} key {}",
            f.addr,
            f.unit.index,
            f.unit.name,
            f.unit.model,
            f.unit.online,
            f.unit.unit_key()
        );
    }
    for f in found.iter().filter(|f| f.unit.online) {
        let opts = ApolloOptions {
            device_index: f.unit.index,
            ..ApolloOptions::default()
        };
        match ApolloAdapter::connect_with(f.addr, opts).await {
            Ok(a) => match a.current().await {
                Ok(snap) => print_unit(&snap),
                Err(e) => eprintln!("{}: {e}", f.addr),
            },
            Err(e) => eprintln!("{}: {e}", f.addr),
        }
    }
}
