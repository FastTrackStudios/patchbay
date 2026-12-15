//! WRITES (and restores): one round trip per new Galaxy32 write family,
//! each on a param chosen so the change can't be heard, read back from
//! the device and restored at once. Nothing disruptive is touched (clock,
//! routing, hard mute, LINE OUT master, monitor volume), and the panning
//! law (it changes every mix) is left alone.
//!
//! Each target is checked first (its output goes nowhere, the change
//! only lowers a level, …); a target that fails its check is skipped and
//! said so. `set_stereo_link` predates these families and is not tried:
//! no mixer pair is free on a working rig.
//!
//! ```bash
//! cargo run -p patchbay-antelope --features server --example galaxy_params_live [PATH…]
//! ```
//!
//! With paths, only those cases run.

use std::time::Duration;

use patchbay::device::{DeviceAdapter, DeviceSnapshot, ParamValue, WriteGuard};
use patchbay_antelope::Galaxy32Adapter;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

const PAUSE: Duration = Duration::from_millis(300);

/// One write family's test: the param, the value to try, and what must
/// hold for the change to be inaudible.
struct Case {
    family: &'static str,
    path: &'static str,
    to: ParamValue,
    unused: fn(&DeviceSnapshot) -> Result<(), String>,
}

/// `group` (`channel` 0-based, or any channel) feeds no output.
fn not_a_source(snap: &DeviceSnapshot, group: &str, channel: Option<u16>) -> Result<(), String> {
    match snap.routes.iter().find(|x| {
        x.source
            .as_ref()
            .is_some_and(|s| s.group == group && channel.is_none_or(|c| s.channel == c))
    }) {
        Some(x) => Err(format!("{group} feeds {}", x.output)),
        None => Ok(()),
    }
}

/// The change only lowers `path`'s level.
fn lowers(snap: &DeviceSnapshot, path: &str, to: f64) -> Result<(), String> {
    match snap.param(path).map(|p| &p.value) {
        Some(ParamValue::Level(db)) if to < *db => Ok(()),
        other => Err(format!("{path} is {other:?}; {to} dB would not lower it")),
    }
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            family: "cyclic setter (set_brightness)",
            path: "display/brightness",
            to: ParamValue::Int(90),
            unused: |_| Ok(()),
        },
        Case {
            family: "cyclic setter (set_adat_gain)",
            path: "adat/gain/16",
            to: ParamValue::Int(-1),
            unused: |_| Ok(()),
        },
        Case {
            family: "LINE OUT trims (set_trim_config 1)",
            path: "trim/line_out/32",
            to: ParamValue::Level(-0.5),
            // Every line out is routed on the rig; half a dB down for a
            // second is the gentlest change a trim can make.
            unused: |s| lowers(s, "trim/line_out/32", -0.5),
        },
        Case {
            family: "mic emulation (set_mic_emulation)",
            path: "mic_emu/8/pattern",
            to: ParamValue::Int(51),
            // The emulation's output feeds nothing, whatever comes in.
            unused: |s| not_a_source(s, "MIC_OUT0", None),
        },
        Case {
            family: "surround (set_surround)",
            path: "surround/16/eq/16/gain",
            to: ParamValue::Int(-10),
            unused: |s| not_a_source(s, "SURROUND_OUT0", Some(15)),
        },
        Case {
            family: "AFX field (set_powergate_conf)",
            path: "afx/strip/13/slot/1/hold",
            to: ParamValue::Int(61),
            unused: |_| Ok(()),
        },
        Case {
            family: "AFX bypass (set_afx_bypass)",
            path: "afx/strip/1/slot/6/bypass",
            to: ParamValue::Toggle(true),
            unused: |s| match s.param("afx/strip/1/slot/6/effect").map(|p| &p.value) {
                // A tuner passes audio through unchanged.
                Some(ParamValue::Enum(72)) => Ok(()),
                other => Err(format!("slot holds {other:?}, not the tuner")),
            },
        },
    ]
}

/// `path` as the device reports it now: a fresh read, not the adapter's
/// mirror (which a write's own confirmation updates).
async fn read(adapter: &Galaxy32Adapter, path: &str) -> Res<ParamValue> {
    let snap = adapter.snapshot().await?;
    Ok(snap
        .param(path)
        .ok_or_else(|| format!("no param {path}"))?
        .value
        .clone())
}

async fn round_trip(adapter: &Galaxy32Adapter, case: &Case) -> Res<String> {
    let snap = adapter.snapshot().await?;
    if let Err(why) = (case.unused)(&snap) {
        return Ok(format!("SKIPPED ({why})"));
    }
    let original = snap
        .param(case.path)
        .ok_or_else(|| format!("no param {}", case.path))?
        .value
        .clone();
    if original == case.to {
        return Ok(format!("SKIPPED (already {original:?})"));
    }
    let wrote = adapter
        .apply_param(case.path, case.to.clone(), WriteGuard::Normal)
        .await;
    tokio::time::sleep(PAUSE).await;
    let during = read(adapter, case.path).await;
    let restored = adapter
        .apply_param(case.path, original.clone(), WriteGuard::Normal)
        .await;
    tokio::time::sleep(PAUSE).await;
    let after = adapter.snapshot().await?;
    let after = after.param(case.path).map(|p| p.value.clone());
    let back = after.as_ref() == Some(&original);
    Ok(format!(
        "write {wrote:?} read {during:?} | restore {restored:?} now {after:?} {}",
        if back { "(restored)" } else { "(NOT RESTORED)" }
    ))
}

#[tokio::main]
async fn main() -> Res<()> {
    let adapter = Galaxy32Adapter::discover_and_connect(None, Duration::from_millis(1500)).await?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let only: Vec<String> = std::env::args().skip(1).collect();
    for case in cases()
        .into_iter()
        .filter(|c| only.is_empty() || only.iter().any(|p| p == c.path))
    {
        let outcome = round_trip(&adapter, &case)
            .await
            .unwrap_or_else(|e| format!("ERROR {e}"));
        println!("{:<38} {:<28} {outcome}", case.family, case.path);
    }
    Ok(())
}
