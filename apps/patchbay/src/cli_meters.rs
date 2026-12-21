//! `patchbay device meters <id>` and `patchbay meters`: the devices'
//! level meters over `PatchbayService` (`device_meters`,
//! `all_device_meters`).
//!
//! Meters are on demand: each read keeps a device's meter stream on for
//! a few seconds, so `--watch` polls, and a single read that finds the
//! stream just started reads once more after it has had time to send.

use std::fmt::Write as _;
use std::time::Duration;

use patchbay::proto::{DeviceMeterReading, DeviceMetersView, PatchbayServiceClient};

use crate::ok_or_msg;

/// How often `--watch` reads.
const WATCH_EVERY: Duration = Duration::from_millis(250);
/// How long a single read waits for a stream it just started.
const FIRST_VALUES: Duration = Duration::from_millis(600);
/// The span the text meter bar draws, in dBFS.
const BAR_FLOOR_DB: f64 = -60.0;
const BAR_WIDTH: u8 = 20;

/// `patchbay device meters <id> [--watch]`.
pub async fn device(
    c: &PatchbayServiceClient,
    id: String,
    watch: bool,
    json: bool,
) -> eyre::Result<()> {
    let mut v = ok_or_msg(c.device_meters(id.clone()).await)?;
    if !watch {
        if !v.live {
            tokio::time::sleep(FIRST_VALUES).await;
            v = ok_or_msg(c.device_meters(id).await)?;
        }
        return print_device(&v, json, false);
    }
    loop {
        print_device(&v, json, true)?;
        tokio::time::sleep(WATCH_EVERY).await;
        v = ok_or_msg(c.device_meters(id.clone()).await)?;
    }
}

/// `patchbay meters [--watch]`: every device, signal and clips at a glance.
pub async fn all(c: &PatchbayServiceClient, watch: bool, json: bool) -> eyre::Result<()> {
    let mut all = ok_or_msg(c.all_device_meters().await)?;
    if !watch {
        if all.iter().any(|v| v.error.is_empty() && !v.live) {
            tokio::time::sleep(FIRST_VALUES).await;
            all = ok_or_msg(c.all_device_meters().await)?;
        }
        return print_all(&all, json, false);
    }
    loop {
        print_all(&all, json, true)?;
        tokio::time::sleep(WATCH_EVERY).await;
        all = ok_or_msg(c.all_device_meters().await)?;
    }
}

fn print_device(v: &DeviceMetersView, json: bool, watching: bool) -> eyre::Result<()> {
    if json {
        return print_json(v, watching);
    }
    let mut out = String::new();
    if watching {
        out.push_str(CLEAR);
    }
    out.push_str(&device_header(v));
    let mut group = "";
    for r in &v.readings {
        if r.group != group {
            group = &r.group;
            // Writing to a String can't fail.
            let _ = writeln!(out, "{group}");
        }
        out.push_str(&reading_line(r));
    }
    print!("{out}");
    Ok(())
}

fn print_all(all: &[DeviceMetersView], json: bool, watching: bool) -> eyre::Result<()> {
    if json {
        return print_json(&all, watching);
    }
    let mut out = String::new();
    if watching {
        out.push_str(CLEAR);
    }
    for v in all {
        out.push_str(&summary_line(v));
    }
    print!("{out}");
    Ok(())
}

/// Pretty JSON once; one compact object per line while watching.
fn print_json<T: serde::Serialize>(v: &T, watching: bool) -> eyre::Result<()> {
    let s = if watching {
        serde_json::to_string(v)?
    } else {
        serde_json::to_string_pretty(v)?
    };
    println!("{s}");
    Ok(())
}

/// Home the cursor and clear the screen, so a watch redraws in place.
const CLEAR: &str = "\x1b[H\x1b[2J";

fn device_header(v: &DeviceMetersView) -> String {
    format!(
        "{}  {}  {} channel(s), {} with signal, {} clipping{}\n",
        v.name,
        v.id,
        v.readings.len(),
        v.signal,
        v.clipping,
        if v.live { "" } else { "  (meters starting)" }
    )
}

fn reading_line(r: &DeviceMeterReading) -> String {
    format!(
        "  {:>3} {:<24} {:>9} {}{}\n",
        r.channel,
        r.label,
        peak_text(r.peak_db),
        bar(r.peak_db),
        if r.clip { "  CLIP" } else { "" }
    )
}

fn summary_line(v: &DeviceMetersView) -> String {
    if !v.error.is_empty() {
        return format!("{:<14} {}\n", v.name, v.error);
    }
    let clipped: Vec<String> = v
        .readings
        .iter()
        .filter(|r| r.clip)
        .map(|r| format!("{} {}", r.group, r.channel))
        .collect();
    format!(
        "{:<14} {:>3}/{:<3} with signal  {} clipping{}{}\n",
        v.name,
        v.signal,
        v.readings.len(),
        v.clipping,
        if clipped.is_empty() {
            String::new()
        } else {
            format!(" ({})", clipped.join(", "))
        },
        if v.live { "" } else { "  (meters starting)" }
    )
}

fn peak_text(db: Option<f64>) -> String {
    db.map_or_else(|| "-inf".to_owned(), |d| format!("{d:.1} dB"))
}

/// `BAR_WIDTH` cells, filled from [`BAR_FLOOR_DB`] up to 0 dBFS.
fn bar(db: Option<f64>) -> String {
    let filled = db.map_or(0, |d| cells((d - BAR_FLOOR_DB) / -BAR_FLOOR_DB));
    (0..BAR_WIDTH)
        .map(|i| if i < filled { '#' } else { '.' })
        .collect()
}

/// How many of [`BAR_WIDTH`] cells `frac` (0..1, clamped) fills.
// In 0..=BAR_WIDTH by the clamp, so the cast neither truncates nor
// loses a sign.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::as_conversions
)]
fn cells(frac: f64) -> u8 {
    (frac.clamp(0.0, 1.0) * f64::from(BAR_WIDTH)).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_spans_the_floor_to_full_scale() {
        assert_eq!(bar(None), ".".repeat(20));
        assert_eq!(bar(Some(-90.0)), ".".repeat(20));
        assert_eq!(
            bar(Some(-30.0)),
            format!("{}{}", "#".repeat(10), ".".repeat(10))
        );
        assert_eq!(bar(Some(3.0)), "#".repeat(20));
        assert_eq!(peak_text(None), "-inf");
        assert_eq!(peak_text(Some(-12.04)), "-12.0 dB");
    }
}
