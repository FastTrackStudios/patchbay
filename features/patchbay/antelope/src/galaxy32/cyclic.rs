//! Params read from the cyclic state report (0x73, ~10 Hz): the fields
//! the panel shows outside the router and the mixers. Most are status
//! (what the device has, talkback, headphones, SMUX); a few have a setter
//! of their own (brightness, hard mute, ADAT/S/PDIF input gains, the
//! LINE OUT master).
//!
//! The monitor and clock fields stay in `params::state_params`, which
//! existed first and carries the clock's disruptive writes.

use patchbay::device::{ParamKind, ParamValue};
use serde_json::Value;

use super::sections::CyclicWrite;
use super::tables::{ADAT_GAINS, LINE_OUT_OUTPUT, SPDIF_GAINS};

/// How a cyclic param is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CyclicTarget {
    /// Its own `set_*`.
    Write(CyclicWrite),
    /// `set_volume [output, value]`.
    Volume(u8),
    /// `set_mute [output, 0|1]`.
    Mute(u8),
}

/// One param backed by a cyclic-state field.
#[derive(Debug, Clone, PartialEq)]
pub struct CyclicParam {
    /// Param path.
    pub path: String,
    /// Label.
    pub label: String,
    /// Kind (`Toggle` or `Int`).
    pub kind: ParamKind,
    /// JSON pointer into the cyclic `contents`.
    pub pointer: String,
    /// How it is written; `None` = read-only.
    pub target: Option<CyclicTarget>,
    /// Writes interrupt or silence audio.
    pub disruptive: bool,
}

fn status(path: &str, label: &str, pointer: &str, kind: ParamKind) -> CyclicParam {
    CyclicParam {
        path: path.to_owned(),
        label: label.to_owned(),
        kind,
        pointer: pointer.to_owned(),
        target: None,
        disruptive: false,
    }
}

const fn int(min: i64, max: i64) -> ParamKind {
    ParamKind::Int { min, max }
}

/// Every cyclic param, in display order.
#[must_use]
pub fn catalog() -> Vec<CyclicParam> {
    let byte = int(0, 255);
    let gain = int(-128, 127);
    let mut out = vec![
        CyclicParam {
            target: Some(CyclicTarget::Write(CyclicWrite::Brightness)),
            ..status(
                "display/brightness",
                "Front panel brightness (%)",
                "/brightness",
                int(0, 100),
            )
        },
        CyclicParam {
            target: Some(CyclicTarget::Write(CyclicWrite::HardMute)),
            disruptive: true,
            ..status(
                "output/hard_mute",
                "Hard mute (every output)",
                "/hard_mute",
                ParamKind::Toggle,
            )
        },
        CyclicParam {
            target: Some(CyclicTarget::Volume(LINE_OUT_OUTPUT)),
            disruptive: true,
            ..status(
                "line_out/volume",
                "LINE OUT master volume (raw)",
                "/volumes_and_mutes/1/volume",
                int(0, 1023),
            )
        },
        CyclicParam {
            target: Some(CyclicTarget::Mute(LINE_OUT_OUTPUT)),
            disruptive: true,
            ..status(
                "line_out/mute",
                "LINE OUT master mute",
                "/volumes_and_mutes/1/mute",
                ParamKind::Toggle,
            )
        },
        status(
            "output/3/volume",
            "Volume output 3 (raw; role unidentified)",
            "/volumes_and_mutes/2/volume",
            int(0, 1023),
        ),
        status(
            "output/3/mute",
            "Volume output 3 mute (role unidentified)",
            "/volumes_and_mutes/2/mute",
            ParamKind::Toggle,
        ),
        status(
            "monitor/trim",
            "Monitor trim (raw)",
            "/volumes_and_mutes/0/trim",
            int(0, 31),
        ),
        status(
            "talkback/on",
            "Talkback on",
            "/talkback_on",
            ParamKind::Toggle,
        ),
        status(
            "talkback/mic_volume",
            "Talkback mic volume (raw)",
            "/tb_mic_volume",
            byte.clone(),
        ),
        status(
            "talkback/mic_type",
            "Talkback mic type",
            "/tb_mic_type",
            int(0, 3),
        ),
        status(
            "headphones/1/enabled",
            "Headphones 1 enabled",
            "/hp1_enabled",
            ParamKind::Toggle,
        ),
        status(
            "headphones/2/enabled",
            "Headphones 2 enabled",
            "/hp2_enabled",
            ParamKind::Toggle,
        ),
        status(
            "monitor/a/enabled",
            "Monitor A enabled",
            "/mon_a_enabled",
            ParamKind::Toggle,
        ),
        status(
            "monitor/b/enabled",
            "Monitor B enabled",
            "/mon_b_enabled",
            ParamKind::Toggle,
        ),
    ];
    out.extend((0..ADAT_GAINS).map(|i| CyclicParam {
        target: Some(CyclicTarget::Write(CyclicWrite::AdatGain(i))),
        ..status(
            &format!("adat/gain/{}", u16::from(i).saturating_add(1)),
            &format!("ADAT IN {} gain (raw)", u16::from(i).saturating_add(1)),
            &format!("/adat_gains/{i}"),
            gain.clone(),
        )
    }));
    out.extend((0..SPDIF_GAINS).map(|i| CyclicParam {
        target: Some(CyclicTarget::Write(CyclicWrite::SpdifGain(i))),
        ..status(
            &format!("spdif/gain/{}", u16::from(i).saturating_add(1)),
            &format!("S/PDIF IN {} gain (raw)", u16::from(i).saturating_add(1)),
            &format!("/spdif_gains/{i}"),
            gain.clone(),
        )
    }));
    out.extend(io_status());
    out
}

/// What the device has and how its digital I/O is set up (read-only:
/// SMUX and DC coupling change the channel count or what reaches the
/// speakers, so patchbay never writes them).
fn io_status() -> Vec<CyclicParam> {
    let toggles = [
        ("io/adat/present", "ADAT present", "adat_present"),
        ("io/spdif/present", "S/PDIF present", "spdif_present"),
        ("io/madi/present", "MADI present", "madi_present"),
        (
            "io/computer/present",
            "Computer link present",
            "comp_present",
        ),
        ("io/dlink1/present", "D-Link 1 present", "dlink1_present"),
        ("io/dc_coupled", "DC-coupled inputs", "dc_coupled"),
        ("io/adat/1/in_smux", "ADAT 1 in SMUX", "adat1_in_smux"),
        ("io/adat/1/out_smux", "ADAT 1 out SMUX", "adat1_out_smux"),
        ("io/adat/2/in_smux", "ADAT 2 in SMUX", "adat2_in_smux"),
        ("io/adat/2/out_smux", "ADAT 2 out SMUX", "adat2_out_smux"),
        ("io/madi/1/in_smux", "MADI 1 in SMUX", "madi1_in_smux"),
        ("io/madi/1/out_smux", "MADI 1 out SMUX", "madi1_out_smux"),
        ("io/madi/2/in_smux", "MADI 2 in SMUX", "madi2_in_smux"),
        ("io/madi/2/out_smux", "MADI 2 out SMUX", "madi2_out_smux"),
        ("clock/oven", "Oven-controlled oscillator", "oven"),
        (
            "clock/locked_atomic",
            "Locked to atomic clock",
            "locked_atomic",
        ),
    ]
    .map(|(path, label, key)| status(path, label, &format!("/{key}"), ParamKind::Toggle));
    let counts = [
        (
            "io/dc_coupled_outputs",
            "DC-coupled outputs (raw)",
            "dc_coupled_outputs",
        ),
        (
            "io/adat/channels",
            "ADAT channels available",
            "adat_avail_channels",
        ),
        (
            "io/madi/channels",
            "MADI channels available",
            "madi_avail_channels",
        ),
        (
            "io/dante/channels",
            "Dante channels available",
            "dante_avail_channels",
        ),
    ]
    .map(|(path, label, key)| status(path, label, &format!("/{key}"), int(0, 255)));
    toggles.into_iter().chain(counts).collect()
}

/// The catalog's values in a cyclic `contents` (params whose field is
/// missing are left out).
#[must_use]
pub fn values(catalog: &[CyclicParam], contents: &Value) -> Vec<(String, ParamValue)> {
    catalog
        .iter()
        .filter_map(|c| {
            let n = contents.pointer(&c.pointer)?.as_i64()?;
            let v = match c.kind {
                ParamKind::Toggle => ParamValue::Toggle(n != 0),
                _ => ParamValue::Int(n),
            };
            Some((c.path.clone(), v))
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const CYCLIC: &str =
        include_str!("../../tests/fixtures/antelope/cyclic_state_galaxy32_idle.json");

    #[test]
    fn every_catalog_field_is_in_the_cyclic_report() {
        let frame: Value = serde_json::from_str(CYCLIC).unwrap();
        let contents = &frame["contents"];
        let cat = catalog();
        let v = values(&cat, contents);
        let missing: Vec<&str> = cat
            .iter()
            .filter(|c| !v.iter().any(|(p, _)| *p == c.path))
            .map(|c| c.pointer.as_str())
            .collect();
        assert!(missing.is_empty(), "not in the fixture: {missing:?}");
        let get = |p: &str| v.iter().find(|(x, _)| x == p).map(|(_, v)| v.clone());
        assert_eq!(get("display/brightness"), Some(ParamValue::Int(100)));
        assert_eq!(get("io/adat/present"), Some(ParamValue::Toggle(true)));
        assert_eq!(get("output/3/volume"), Some(ParamValue::Int(600)));
    }

    #[test]
    fn paths_are_unique_and_only_safe_writes_are_plain() {
        let cat = catalog();
        let mut paths: Vec<&str> = cat.iter().map(|c| c.path.as_str()).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), cat.len());
        let plain: Vec<&str> = cat
            .iter()
            .filter(|c| c.target.is_some() && !c.disruptive)
            .map(|c| c.path.as_str())
            .collect();
        assert!(plain.iter().all(|p| p.starts_with("display/")
            || p.starts_with("adat/gain/")
            || p.starts_with("spdif/gain/")));
    }
}
