//! REAPER `ChanMap` bridge.
//!
//! The chanmap (`~/.fasttrackstudio/Reaper/ChanMaps/<host>.ReaperChanMap`)
//! is how channel names reach REAPER's I/O pickers today — and
//! `set_dante_channel_names.py` pushes the same names to Inferno over
//! ARC. Patchbay aliases sync with it both ways, so "channel 23 is
//! Guitar" is one fact everywhere:
//!
//! ```text
//! [reaper_chanmap]
//! ch0=0            # channel remap (untouched here)
//! …
//! name0=1 - Kick In   # 0-based name index → channel 1
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

/// The host's default chanmap path.
#[must_use]
pub fn default_path() -> PathBuf {
    let host = std::fs::read_to_string("/etc/hostname")
        .map_or_else(|_| "default".to_owned(), |s| s.trim().to_owned());
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(format!(
            ".fasttrackstudio/Reaper/ChanMaps/{host}.ReaperChanMap"
        ))
}

#[must_use]
pub fn resolve_path(path: &str) -> PathBuf {
    if path.trim().is_empty() {
        default_path()
    } else if let Some(rest) = path.strip_prefix("~/") {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(rest)
    } else {
        PathBuf::from(path)
    }
}

/// `channel number (1-based) → name` from the chanmap's `nameN=` lines.
///
/// # Errors
/// If the chanmap file can't be read.
pub fn read_names(path: &str) -> Result<BTreeMap<u32, String>, String> {
    let path = resolve_path(path);
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut names = BTreeMap::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("name") else {
            continue;
        };
        let Some((idx, name)) = rest.split_once('=') else {
            continue;
        };
        let Ok(idx) = idx.parse::<u32>() else {
            continue;
        };
        let name = name.trim();
        // `nameN=` is 0-based; channels are 1-based. A file claiming
        // name4294967295= must not wrap around to channel 0.
        if let Some(channel) = idx.checked_add(1)
            && !name.is_empty()
        {
            names.insert(channel, name.to_owned());
        }
    }
    Ok(names)
}

/// Merge `channel (1-based) → name` into the chanmap's `nameN=` lines,
/// preserving everything else. Creates a minimal 128-channel identity
/// map when the file doesn't exist.
///
/// # Errors
/// If the chanmap file can't be written.
pub fn write_names(path: &str, names: &BTreeMap<u32, String>) -> Result<(), String> {
    let path = resolve_path(path);
    let existing = fs::read_to_string(&path).ok();
    let mut lines: Vec<String> = existing.as_ref().map_or_else(
        || {
            // No file yet: a minimal 128-channel identity map.
            let mut l = vec!["[reaper_chanmap]".to_owned()];
            l.extend((0..128).map(|i| format!("ch{i}={i}")));
            l
        },
        |text| text.lines().map(str::to_owned).collect(),
    );

    // Drop name lines we're about to rewrite, keep foreign ones.
    lines.retain(|line| {
        let Some(rest) = line.trim().strip_prefix("name") else {
            return true;
        };
        let Some((idx, _)) = rest.split_once('=') else {
            return true;
        };
        idx.parse::<u32>()
            .ok()
            .and_then(|i| i.checked_add(1))
            .is_none_or(|channel| !names.contains_key(&channel))
    });
    for (channel, name) in names {
        // Channels are 1-based, `nameN=` is 0-based. Channel 0 isn't a
        // real channel; skip rather than underflow.
        if let Some(idx) = channel.checked_sub(1) {
            lines.push(format!("name{idx}={name}"));
        }
    }

    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    fs::write(&path, lines.join("\n") + "\n").map_err(|e| format!("{}: {e}", path.display()))
}

/// `playback_97` → 97. Port names whose suffix isn't numeric don't
/// correspond to a chanmap channel.
///
/// Re-exported from the wire crate so the engine, the CLI and every UI
/// agree on channel identity — this used to be five near-identical
/// copies across three crates.
pub use crate::proto::channel_of_port;

// ─── Input buses ↔ one combined ChanMap ─────────────────────────────────

/// The name an empty slot is exported as (and read back as empty).
pub const SPARE: &str = "Spare";

/// Total DAW channels the buses span (the last channel of the last bus).
#[must_use]
pub fn bus_span(buses: &[crate::proto::InputBus]) -> u32 {
    buses
        .iter()
        .map(|b| b.first().saturating_add(b.channels).saturating_sub(1))
        .max()
        .unwrap_or(0)
}

/// `channel (1-based) → slot name` across every bus; channels no bus
/// covers are absent.
///
/// # Errors
/// If two buses claim the same DAW channel.
pub fn bus_channel_names(
    buses: &[crate::proto::InputBus],
) -> Result<BTreeMap<u32, String>, String> {
    let mut out = BTreeMap::new();
    for bus in buses {
        for slot in 1..=bus.channels {
            let channel = bus.first().saturating_add(slot.saturating_sub(1));
            if out
                .insert(channel, bus.slot_name(slot).to_owned())
                .is_some()
            {
                return Err(format!(
                    "input bus '{}' overlaps another bus at channel {channel}",
                    bus.name
                ));
            }
        }
    }
    Ok(out)
}

/// Render the buses as a complete REAPER `ChanMap`: identity `chN=N`,
/// `nameN=<channel> - <name>`, spares (and uncovered channels) as
/// `Spare`. Byte-stable: the same buses always render the same file.
///
/// # Errors
/// If buses overlap, or there are none.
pub fn render_bus_chanmap(buses: &[crate::proto::InputBus]) -> Result<String, String> {
    let names = bus_channel_names(buses)?;
    let total = bus_span(buses);
    if total == 0 {
        return Err("no input buses to export".to_owned());
    }
    use std::fmt::Write as _;
    let mut out = String::new();
    out.push_str("[reaper_chanmap]\n");
    let _ = write!(out, "map_hwnch={total}\nmap_size={total}\n");
    for i in 0..total {
        let _ = writeln!(out, "ch{i}={i}");
    }
    for i in 0..total {
        let channel = i.saturating_add(1);
        let name = names
            .get(&channel)
            .map(String::as_str)
            .filter(|n| !n.trim().is_empty())
            .unwrap_or(SPARE);
        let _ = writeln!(out, "name{i}={channel} - {name}");
    }
    Ok(out)
}

/// A chanmap label back to a slot name: drop the `"<channel> - "`
/// prefix when it is THIS channel's number, and read `Spare` as empty.
#[must_use]
pub fn slot_name_from_label(channel: u32, label: &str) -> String {
    let label = label.trim();
    let prefix = format!("{channel} - ");
    let name = label.strip_prefix(&prefix).unwrap_or(label).trim();
    if name.eq_ignore_ascii_case(SPARE) {
        String::new()
    } else {
        name.to_owned()
    }
}

#[cfg(test)]
mod bus_chanmap {
    use super::*;
    use crate::proto::{BusSlot, InputBus};

    fn bus(name: &str, first: u32, names: &[(u32, &str)]) -> InputBus {
        InputBus {
            name: name.to_owned(),
            channels: 64,
            first_channel: first,
            slots: names
                .iter()
                .map(|(slot, n)| BusSlot {
                    slot: *slot,
                    name: (*n).to_owned(),
                    ..BusSlot::default()
                })
                .collect(),
            pairs: Vec::new(),
        }
    }

    #[test]
    fn renders_two_banks_as_one_128_channel_map() {
        let text = render_bus_chanmap(&[
            bus("Studio Inputs", 1, &[(1, "Kick In")]),
            bus("Studio Processed", 65, &[(1, "Kick [DSP]")]),
        ])
        .unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "[reaper_chanmap]");
        assert_eq!(lines[1], "map_hwnch=128");
        assert_eq!(lines[2], "map_size=128");
        assert_eq!(lines[3], "ch0=0");
        assert_eq!(lines[130], "ch127=127");
        assert_eq!(lines[131], "name0=1 - Kick In");
        assert_eq!(lines[132], "name1=2 - Spare");
        assert_eq!(lines[131 + 64], "name64=65 - Kick [DSP]");
        assert_eq!(lines.last(), Some(&"name127=128 - Spare"));
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn overlapping_buses_are_refused() {
        let err = render_bus_chanmap(&[bus("A", 1, &[]), bus("B", 64, &[])]).unwrap_err();
        assert!(err.contains("overlaps"));
    }

    #[test]
    fn labels_read_back_to_slot_names() {
        assert_eq!(slot_name_from_label(65, "65 - Kick [DSP]"), "Kick [DSP]");
        assert_eq!(slot_name_from_label(44, "44 - Spare"), "");
        // A different number is part of the name, not a prefix.
        assert_eq!(slot_name_from_label(3, "808 - Clap"), "808 - Clap");
    }
}
