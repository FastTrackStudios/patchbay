//! Device meters on the wire: an adapter's [`DeviceMeters`] (or why it
//! has none) as the [`DeviceMetersView`] every client reads.
//!
//! The hub resolves the device and asks its adapter
//! ([`crate::device::DeviceAdapter::meters`]); everything here is a pure
//! conversion, so the summary rules (what counts as signal, as a clip)
//! live in [`crate::device::meter`] and are tested there and below.

use crate::device::{DeviceError, DeviceMeters, MeterReading};
use crate::proto::{DeviceMeterReading, DeviceMetersView, DeviceSummary};

/// The wire view of one device's meters, from what its adapter answered.
pub(crate) fn view(
    summary: &DeviceSummary,
    read: Result<DeviceMeters, String>,
) -> DeviceMetersView {
    let (meters, error) = match read {
        Ok(m) => (m, String::new()),
        Err(why) => (DeviceMeters::default(), why),
    };
    let (signal, clipping) = meters.counts();
    DeviceMetersView {
        id: summary.id.clone(),
        name: summary.name.clone(),
        live: meters.live,
        signal: u32::try_from(signal).unwrap_or(u32::MAX),
        clipping: u32::try_from(clipping).unwrap_or(u32::MAX),
        readings: meters.readings.iter().map(reading).collect(),
        error,
    }
}

/// Why a device has no readings, in the words `all_device_meters` shows.
pub(crate) fn reason(e: &DeviceError) -> String {
    match e {
        DeviceError::Unsupported(_) => "no meters".to_owned(),
        other => other.to_string(),
    }
}

fn reading(r: &MeterReading) -> DeviceMeterReading {
    DeviceMeterReading {
        group: r.group.clone(),
        channel: u32::from(r.channel),
        label: r.label.clone(),
        peak_db: r.peak_db.is_finite().then_some(r.peak_db),
        clip: r.is_clipping(),
        signal: r.has_signal(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::devices::hub::blank_summary;

    #[test]
    fn readings_carry_signal_clip_and_silence() {
        let mut summary = blank_summary("galaxy32", "antelope");
        summary.id = "antelope:galaxy32:1".to_owned();
        let meters = DeviceMeters {
            live: true,
            readings: vec![
                MeterReading::from_peak("adat", 1, "ADAT 1".to_owned(), f64::NEG_INFINITY),
                MeterReading::from_peak("adat", 2, "ADAT 2".to_owned(), -12.0),
                MeterReading::from_peak("adat", 3, "ADAT 3".to_owned(), 0.0),
            ],
        };
        let v = view(&summary, Ok(meters));
        assert_eq!((v.signal, v.clipping), (2, 1));
        assert!(v.live && v.error.is_empty());
        assert_eq!(v.readings[0].peak_db, None);
        assert!(!v.readings[0].signal);
        assert!(v.readings[1].signal && !v.readings[1].clip);
        assert!(v.readings[2].clip);
        assert_eq!(v.id, "antelope:galaxy32:1");
    }

    #[test]
    fn a_device_without_meters_says_why() {
        let summary = blank_summary("tf1", "yamaha-tf");
        let v = view(
            &summary,
            Err(reason(&DeviceError::Unsupported("x".to_owned()))),
        );
        assert_eq!(v.error, "no meters");
        assert!(v.readings.is_empty() && !v.live);
        assert_eq!(reason(&DeviceError::Offline), "device is offline");
    }
}
