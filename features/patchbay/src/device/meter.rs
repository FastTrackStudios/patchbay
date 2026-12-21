//! Level meters: what a device measures on its channels, in one shape
//! for every family.
//!
//! A meter is a **measurement**, not a param: it is read at the reader's
//! pace, never saved, never written, and never sent as a
//! [`crate::device::DeviceEvent`]. Each family reads its own protocol
//! (the Galaxy32's cyclic `peaks_*` arrays, the UA Mixer Engine's
//! `…/meters/<n>/MeterPeakLevel`, the TF's `mtr` frames) and answers
//! [`crate::device::DeviceAdapter::meters`] with a [`DeviceMeters`].
//!
//! Meters are **on demand**: where reading them costs the device
//! anything (a subscription, a stream), a call to `meters` keeps them on
//! for a hold the family chooses, and they stop by themselves once nobody
//! has asked for that long. Polling `meters` is how a watcher keeps them
//! on.

/// At or above this peak a channel counts as clipping, whatever the
/// device's own clip flag says (0 dBFS is full scale).
pub const CLIP_DBFS: f64 = 0.0;

/// Above this peak a channel counts as carrying signal.
pub const SIGNAL_DBFS: f64 = -60.0;

/// One channel's reading.
#[derive(Debug, Clone, PartialEq)]
pub struct MeterReading {
    /// Which meter bank the channel belongs to, in the family's words
    /// (`in`, `bank_a`, `inputs`), stable across reads.
    pub group: String,
    /// 1-based channel within `group`.
    pub channel: u16,
    /// What a person calls the channel (`MIC/LINE 3`, `InCh 3 prefader`).
    pub label: String,
    /// Peak in dBFS; `f64::NEG_INFINITY` below the device's floor.
    pub peak_db: f64,
    /// The device says this channel clipped (its own flag, or a peak at
    /// [`CLIP_DBFS`]).
    pub clip: bool,
}

impl MeterReading {
    /// A reading whose clip flag is the peak alone (`peak_db >=`
    /// [`CLIP_DBFS`]): for devices with no clip flag of their own.
    #[must_use]
    pub fn from_peak(group: impl Into<String>, channel: u16, label: String, peak_db: f64) -> Self {
        Self {
            group: group.into(),
            channel,
            label,
            peak_db,
            clip: peak_db >= CLIP_DBFS,
        }
    }

    /// Whether the channel carries signal (peak above [`SIGNAL_DBFS`]).
    #[must_use]
    pub fn has_signal(&self) -> bool {
        self.peak_db > SIGNAL_DBFS
    }

    /// Whether the channel is clipping: the device's flag, or a peak at
    /// full scale.
    #[must_use]
    pub fn is_clipping(&self) -> bool {
        self.clip || self.peak_db >= CLIP_DBFS
    }
}

/// Every meter a device has, read now.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DeviceMeters {
    /// Whether the readings come from a running meter stream. `false`
    /// right after a call started one (its first values are still on
    /// their way, so the readings show the floor), or when the device
    /// has stopped sending.
    pub live: bool,
    /// The readings, in the device's order.
    pub readings: Vec<MeterReading>,
}

impl DeviceMeters {
    /// How many channels carry signal, and how many are clipping.
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        self.readings.iter().fold((0, 0), |(s, c), r| {
            (
                s.saturating_add(usize::from(r.has_signal())),
                c.saturating_add(usize::from(r.is_clipping())),
            )
        })
    }
}

/// A peak given as attenuation below full scale in whole dB (`0` = full
/// scale, `floor` and above = silence): the Antelope scale, and the
/// shape most hardware sends.
#[must_use]
pub fn attenuation_to_dbfs(att: u32, floor: u32) -> f64 {
    if att >= floor {
        f64::NEG_INFINITY
    } else {
        // `0.0 - x`, not `-x`: full scale reads 0 dB, never "-0 dB".
        0.0 - f64::from(att)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signal_and_clip_follow_the_peak() {
        let quiet = MeterReading::from_peak("in", 1, String::new(), f64::NEG_INFINITY);
        let low = MeterReading::from_peak("in", 2, String::new(), -61.0);
        let on = MeterReading::from_peak("in", 3, String::new(), -18.0);
        let hot = MeterReading::from_peak("in", 4, String::new(), 0.0);
        assert!(!quiet.has_signal() && !quiet.is_clipping());
        assert!(!low.has_signal());
        assert!(on.has_signal() && !on.is_clipping());
        assert!(hot.has_signal() && hot.is_clipping() && hot.clip);
    }

    #[test]
    fn a_device_clip_flag_counts_below_full_scale() {
        let r = MeterReading {
            clip: true,
            ..MeterReading::from_peak("in", 1, String::new(), -3.0)
        };
        assert!(r.is_clipping());
        let m = DeviceMeters {
            live: true,
            readings: vec![r, MeterReading::from_peak("in", 2, String::new(), -90.0)],
        };
        assert_eq!(m.counts(), (1, 1));
    }

    /// Bit-exact, so `-0.0` and `0.0` differ.
    fn same(a: f64, b: f64) -> bool {
        a.to_bits() == b.to_bits()
    }

    #[test]
    fn attenuation_floor_is_silence() {
        assert!(same(attenuation_to_dbfs(0, 96), 0.0));
        assert!(same(attenuation_to_dbfs(18, 96), -18.0));
        assert!(same(attenuation_to_dbfs(96, 96), f64::NEG_INFINITY));
        assert!(same(attenuation_to_dbfs(200, 96), f64::NEG_INFINITY));
    }
}
