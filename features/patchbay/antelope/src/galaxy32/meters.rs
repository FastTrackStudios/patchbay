//! Galaxy32 level meters, from the cyclic state.
//!
//! The Manager Server already pushes the master state (cyclic 115,
//! ~10 Hz) on every control connection, and it carries the panel's peak
//! meters: `peaks_meters_a` / `peaks_meters_b` (the two meter banks,
//! whose sources `pm_bank_src` selects), `peaks_mixer`, `peaks_adat`,
//! `peaks_spdif` and `peaks_reverb` (`[{in_peaks, out_peaks}]`). So
//! metering a Galaxy costs no request at all: [`from_cyclic`] decodes the
//! latest frame the client holds.
//!
//! Each reading is attenuation below full scale in dB, the mixer's level
//! scale: `0` is full scale, [`ATTENUATION_OFF`] (96) and above is the
//! floor. An idle unit reads 96 everywhere.

use patchbay::device::{DeviceMeters, MeterReading, attenuation_to_dbfs};
use serde_json::Value;

use super::tables::ATTENUATION_OFF;

/// The flat peak arrays: (cyclic field, meter group, label prefix).
const BANKS: [(&str, &str, &str); 5] = [
    ("peaks_meters_a", "bank_a", "Bank A"),
    ("peaks_meters_b", "bank_b", "Bank B"),
    ("peaks_mixer", "mixer", "Mixer"),
    ("peaks_adat", "adat", "ADAT"),
    ("peaks_spdif", "spdif", "S/PDIF"),
];

/// The reverb returns' two sides: (field inside each entry, group, label).
const REVERB: [(&str, &str, &str); 2] = [
    ("in_peaks", "reverb_in", "Reverb in"),
    ("out_peaks", "reverb_out", "Reverb out"),
];

/// Every meter in one cyclic-115 frame's `contents`. A field the frame
/// lacks (another firmware) is left out, not guessed.
#[must_use]
pub fn from_cyclic(contents: &Value) -> Vec<MeterReading> {
    let flat = BANKS.iter().flat_map(|&(field, group, label)| {
        readings(group, label, contents.get(field).and_then(Value::as_array))
    });
    let reverb = REVERB.iter().flat_map(|&(field, group, label)| {
        let peaks: Vec<Value> = contents
            .get("peaks_reverb")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| r.get(field).and_then(Value::as_array))
            .flatten()
            .cloned()
            .collect();
        readings(group, label, Some(&peaks))
    });
    flat.chain(reverb).collect()
}

/// The meters an adapter reports: live while the connection is up and a
/// cyclic frame has arrived.
#[must_use]
pub fn device_meters(online: bool, latest: Option<&Value>) -> DeviceMeters {
    DeviceMeters {
        live: online && latest.is_some(),
        readings: latest.map(from_cyclic).unwrap_or_default(),
    }
}

/// One group's readings, 1-based; a value that isn't a small integer
/// reads as the floor.
fn readings(group: &str, label: &str, raw: Option<&Vec<Value>>) -> Vec<MeterReading> {
    let floor = u32::from(ATTENUATION_OFF);
    (1_u16..)
        .zip(raw.into_iter().flatten())
        .map(|(ch, v)| {
            let att = v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(floor);
            MeterReading::from_peak(
                group,
                ch,
                format!("{label} {ch}"),
                attenuation_to_dbfs(att, floor),
            )
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The shape of a captured idle frame (Galaxy 32, FW 8.24), trimmed.
    fn frame() -> Value {
        json!({
            "pm_bank_src": [3, 0, 22, 0],
            "peaks_meters_a": [96, 0, 18],
            "peaks_mixer": [96, 90],
            "peaks_meters_b": [96],
            "peaks_adat": [96, 96, 90, 75],
            "peaks_spdif": [96, 96],
            "peaks_reverb": [{"in_peaks": [96, 40], "out_peaks": [96, 96]}],
            "afx_meters": {"data": [96, 0]},
        })
    }

    #[test]
    fn every_bank_decodes_in_order() {
        let r = from_cyclic(&frame());
        let groups: Vec<&str> = r.iter().map(|m| m.group.as_str()).collect();
        assert_eq!(
            groups,
            [
                "bank_a",
                "bank_a",
                "bank_a",
                "bank_b",
                "mixer",
                "mixer",
                "adat",
                "adat",
                "adat",
                "adat",
                "spdif",
                "spdif",
                "reverb_in",
                "reverb_in",
                "reverb_out",
                "reverb_out",
            ]
        );
        let a2 = &r[1];
        assert_eq!((a2.channel, a2.label.as_str()), (2, "Bank A 2"));
        assert!(a2.is_clipping(), "0 dB attenuation is full scale");
        assert_eq!(r[2].peak_db.to_bits(), (-18.0_f64).to_bits());
        assert!(r[0].peak_db.is_infinite() && !r[0].has_signal());
        assert!(r[13].has_signal(), "reverb in 2 at -40 dBFS");
    }

    #[test]
    fn idle_reads_silent_and_missing_fields_are_left_out() {
        let r = from_cyclic(&json!({"peaks_spdif": [96, 96], "peaks_adat": "bad"}));
        assert_eq!(r.len(), 2);
        assert!(r.iter().all(|m| !m.has_signal() && !m.is_clipping()));
    }

    #[test]
    fn live_only_with_a_frame_and_a_connection() {
        let f = frame();
        assert!(device_meters(true, Some(&f)).live);
        assert!(!device_meters(false, Some(&f)).live);
        let none = device_meters(true, None);
        assert!(!none.live && none.readings.is_empty());
    }
}
