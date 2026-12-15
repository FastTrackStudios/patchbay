//! Yamaha TF params against a live console, outside the engine: list
//! the table, stream meters, or round-trip each write family once on one
//! unused input channel.
//!
//! ```bash
//! # read-only: every param (or under a prefix) with kind, range and value
//! cargo run -p patchbay-yamaha-tf --features server --example tf_params -- 192.168.1.215 list in/3
//! # read-only on the mixer: stream meters for N seconds (one session's mtrstart)
//! cargo run -p patchbay-yamaha-tf --features server --example tf_params -- 192.168.1.215 meters 3 meter/in
//! # writes, each restored at once: CH <n> and its send to AUX <m>
//! cargo run -p patchbay-yamaha-tf --features server --example tf_params -- 192.168.1.215 check 20 1
//! ```
//!
//! `check` refuses unless CH n is OFF with its fader at -inf and its
//! pre-HPF meter below -80 dBFS, and AUX m's master is OFF: nothing a
//! test value does can reach an output. Each write is read back, then
//! the original is written back and read back. A second session watches
//! for the console's own `NOTIFY set`, which proves the console applied
//! the change (what the surface shows). It never writes stereo, SUB or
//! AUX masters, scenes, or mute groups.

use std::net::SocketAddr;
use std::time::Duration;

use patchbay::device::{DeviceAdapter, DeviceEvent, Param, ParamKind, ParamValue};
use patchbay_yamaha_tf::{Client, ClientEvent, ClientOptions, RCP_PORT, TfAdapter, TfOptions};
use tokio::sync::broadcast;

type BoxError = Box<dyn std::error::Error>;

fn kind_text(k: &ParamKind) -> String {
    match k {
        ParamKind::Level { min_db, max_db } => format!("level {min_db}..{max_db} dB"),
        ParamKind::Pan => "pan -1..1".to_owned(),
        ParamKind::Toggle => "toggle".to_owned(),
        ParamKind::Enum { options } => format!("enum[{}]", options.len()),
        ParamKind::Int { min, max } => format!("int {min}..{max}"),
        ParamKind::Text => "text".to_owned(),
    }
}

fn value_text(p: &Param) -> String {
    match (&p.value, &p.kind) {
        (ParamValue::Level(db), _) if db.is_infinite() => "-inf dB".to_owned(),
        (ParamValue::Level(db), _) => format!("{db:.2} dB"),
        (ParamValue::Enum(i), ParamKind::Enum { options }) => usize::try_from(*i)
            .ok()
            .and_then(|i| options.get(i))
            .cloned()
            .unwrap_or_else(|| format!("#{i}")),
        (v, _) => format!("{v:?}"),
    }
}

fn param_line(p: &Param) -> String {
    let rw = if p.writable { "rw" } else { "r " };
    format!(
        "{:<34} {rw} {:<20} {:<16} {}",
        p.path,
        kind_text(&p.kind),
        value_text(p),
        p.label
    )
}

/// `d` from now (saturating).
fn after(d: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    now.checked_add(d).unwrap_or(now)
}

fn opts() -> TfOptions {
    TfOptions {
        client: ClientOptions {
            // Leave the console's session keepalive setting alone.
            keepalive: None,
            reconnect: false,
            ..ClientOptions::default()
        },
        ..TfOptions::default()
    }
}

fn list(adapter: &TfAdapter, prefix: &str) {
    let snap = adapter.cached_snapshot();
    let hits: Vec<&Param> = snap
        .params
        .iter()
        .filter(|p| p.path.starts_with(prefix))
        .collect();
    for p in &hits {
        println!("{}", param_line(p));
    }
    println!("({} of {} params)", hits.len(), snap.params.len());
}

async fn meters(adapter: &TfAdapter, secs: u64, prefix: &str) -> Result<(), BoxError> {
    let mut rx = adapter.subscribe();
    adapter
        .set_param("meter/on", ParamValue::Toggle(true))
        .await?;
    let deadline = after(Duration::from_secs(secs));
    let mut updates = 0usize;
    while let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        if let DeviceEvent::ParamChanged { path, value } = ev
            && path.starts_with(prefix)
        {
            updates = updates.saturating_add(1);
            if let ParamValue::Level(db) = value {
                println!("{path:<28} {db:>7.1} dBFS");
            }
        }
    }
    adapter
        .set_param("meter/on", ParamValue::Toggle(false))
        .await?;
    println!("({updates} meter updates in {secs} s; streams stopped)");
    Ok(())
}

fn value_of(adapter: &TfAdapter, path: &str) -> Result<ParamValue, BoxError> {
    adapter
        .cached_snapshot()
        .param(path)
        .map(|p| p.value.clone())
        .ok_or_else(|| format!("no param {path}").into())
}

/// Why CH `ch` / AUX `aux` are not safe to write, if they aren't.
async fn unsafe_reason(adapter: &TfAdapter, ch: u16, aux: u16) -> Result<Option<String>, BoxError> {
    let base = format!("in/{ch}");
    if value_of(adapter, &format!("{base}/on"))? != ParamValue::Toggle(false) {
        return Ok(Some(format!("{base} is ON")));
    }
    if value_of(adapter, &format!("{base}/level"))? != ParamValue::Level(f64::NEG_INFINITY) {
        return Ok(Some(format!("{base} fader is not at -inf")));
    }
    if value_of(adapter, &format!("aux/{aux}/on"))? != ParamValue::Toggle(false) {
        return Ok(Some(format!("aux/{aux} master is ON")));
    }
    let peak = peak_meter(adapter, &format!("meter/in/{ch}/prehpf")).await?;
    if peak > -80.0 {
        return Ok(Some(format!(
            "{base} has signal (pre-HPF peak {peak:.0} dBFS)"
        )));
    }
    Ok(None)
}

/// The loudest reading of one meter over about a second.
async fn peak_meter(adapter: &TfAdapter, path: &str) -> Result<f64, BoxError> {
    let mut rx = adapter.subscribe();
    adapter
        .set_param("meter/on", ParamValue::Toggle(true))
        .await?;
    let mut peak = f64::NEG_INFINITY;
    let deadline = after(Duration::from_millis(1200));
    while let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        if let DeviceEvent::ParamChanged {
            path: p,
            value: ParamValue::Level(db),
        } = ev
            && p == path
        {
            peak = peak.max(db);
        }
    }
    adapter
        .set_param("meter/on", ParamValue::Toggle(false))
        .await?;
    Ok(peak.max(match value_of(adapter, path)? {
        ParamValue::Level(db) => db,
        _ => f64::NEG_INFINITY,
    }))
}

/// Whether the observer session saw the console announce `address x y`.
async fn observed(
    rx: &mut broadcast::Receiver<ClientEvent>,
    address: &str,
    x: u16,
    y: u16,
) -> bool {
    let deadline = after(Duration::from_millis(800));
    while let Ok(Ok(ev)) = tokio::time::timeout_at(deadline, rx.recv()).await {
        if let ClientEvent::Notify(n) = ev
            && let Some(p) = n.param()
            && p.address == address
            && (p.x, p.y) == (x, y)
        {
            return true;
        }
    }
    false
}

/// Write `test`, read it back, write the original back, read that back.
async fn round_trip(
    adapter: &TfAdapter,
    watch: &mut broadcast::Receiver<ClientEvent>,
    path: &str,
    test: ParamValue,
) -> Result<bool, BoxError> {
    let original = value_of(adapter, path)?;
    let (address, x, y) = adapter
        .table()
        .by_path(path)
        .and_then(|d| match &d.target {
            patchbay_yamaha_tf::Target::Rcp { address, x, y } => Some((address.clone(), *x, *y)),
            _ => None,
        })
        .ok_or_else(|| format!("{path} is not an RCP param"))?;
    adapter.set_param(path, test.clone()).await?;
    let applied = value_of(adapter, path)?;
    let seen = observed(watch, &address, x, y).await;
    adapter.set_param(path, original.clone()).await?;
    let restored = value_of(adapter, path)?;
    let ok = same(&applied, &test) && same(&restored, &original) && seen;
    println!(
        "{} {path:<30} {original:?} -> {applied:?} -> {restored:?}  (console NOTIFY on 2nd session: {seen})",
        if ok { "OK  " } else { "FAIL" }
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(ok)
}

async fn check(adapter: &TfAdapter, addr: SocketAddr, ch: u16, aux: u16) -> Result<(), BoxError> {
    if let Some(why) = unsafe_reason(adapter, ch, aux).await? {
        return Err(format!("refusing to write: {why}").into());
    }
    let observer = Client::connect_with(
        addr,
        ClientOptions {
            keepalive: None,
            reconnect: false,
            ..ClientOptions::default()
        },
    )
    .await?;
    let mut watch = observer.subscribe();
    let b = format!("in/{ch}");
    let s = format!("{b}/send/aux/{aux}");
    let mut failed = 0usize;
    let plan: Vec<(String, ParamValue)> = vec![
        (format!("{b}/name"), ParamValue::Text("PB TEST".into())),
        (format!("{b}/color"), ParamValue::Enum(0)),
        (format!("{b}/level"), ParamValue::Level(-90.0)),
        (format!("{b}/pan"), ParamValue::Pan(0.5)),
        (format!("{b}/on"), ParamValue::Toggle(true)),
        (format!("{s}/level"), ParamValue::Level(-90.0)),
        (format!("{s}/on"), ParamValue::Toggle(false)),
        (format!("{s}/pan"), ParamValue::Pan(-0.5)),
        (format!("{s}/prepost"), ParamValue::Enum(0)),
        (format!("{b}/send/fx/2/level"), ParamValue::Level(-90.0)),
        (format!("{b}/send/fx/2/prepost"), ParamValue::Enum(1)),
        (format!("{b}/send/sub/level"), ParamValue::Level(-90.0)),
    ];
    for (path, test) in plan {
        // Pick a test value that differs from the current one.
        let current = value_of(adapter, &path)?;
        let test = if current == test { flip(&test) } else { test };
        if !round_trip(adapter, &mut watch, &path, test).await? {
            failed = failed.saturating_add(1);
        }
    }
    observer.close().await;
    if failed > 0 {
        return Err(format!("{failed} write famil(ies) failed").into());
    }
    Ok(())
}

/// Equal at the console's resolution (pans step 1/63).
fn same(a: &ParamValue, b: &ParamValue) -> bool {
    match (a, b) {
        (ParamValue::Pan(x), ParamValue::Pan(y)) => (x - y).abs() <= 0.5 / 63.0 + 1e-9,
        _ => a == b,
    }
}

/// Another test value when the planned one is already set.
fn flip(v: &ParamValue) -> ParamValue {
    match v {
        ParamValue::Toggle(b) => ParamValue::Toggle(!b),
        ParamValue::Enum(i) => ParamValue::Enum(u32::from(*i == 0)),
        ParamValue::Level(_) => ParamValue::Level(-95.0),
        ParamValue::Pan(p) => ParamValue::Pan(-p),
        ParamValue::Text(_) => ParamValue::Text("PB TEST2".into()),
        ParamValue::Int(n) => ParamValue::Int(n.saturating_add(1)),
    }
}

#[tokio::main]
async fn main() -> Result<(), BoxError> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [host, cmd, rest @ ..] = args.as_slice() else {
        return Err(
            "usage: tf_params <host> list [prefix] | meters <secs> [prefix] | check <ch> <aux>"
                .into(),
        );
    };
    let addr: SocketAddr = host
        .parse()
        .or_else(|_| format!("{host}:{RCP_PORT}").parse())?;
    let adapter = TfAdapter::connect_with(addr, opts()).await?;
    let arg = |i: usize| rest.get(i).map_or("", String::as_str);
    match cmd.as_str() {
        "list" => list(&adapter, arg(0)),
        "meters" => meters(&adapter, arg(0).parse().unwrap_or(3), arg(1)).await?,
        "check" => check(&adapter, addr, arg(0).parse()?, arg(1).parse()?).await?,
        other => return Err(format!("unknown command {other}").into()),
    }
    adapter.client().close().await;
    Ok(())
}
