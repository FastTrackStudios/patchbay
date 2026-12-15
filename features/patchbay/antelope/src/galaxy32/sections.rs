//! The Galaxy32 sections beyond the router and the mixers: panning law,
//! mic emulation, surround, HDX compensation, stereo links, AFX bypass and
//! per-instance AFX configs, and the cyclic-state setters (brightness,
//! hard mute, ADAT/S/PDIF input gains).
//!
//! Every read here is one the Antelope panel itself sends on a Galaxy32
//! (`~/.local/state/open-antelope/selectors.jsonl`); every write is the
//! call the panel sends, decoded from its `galaxy32.app` bytecode. Writes
//! are fire-and-forget like the rest of `ops`; the adapter reads back.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::afx::{AfxConfig, AfxEffect};
use super::ops::{AfxSlot, Galaxy32};
use super::tables::{
    self, ADAT_GAINS, LinkTable, MIC_EMUS, PANNING_LAWS, SPDIF_GAINS, SURROUND_BANDS,
    SURROUND_CHANNELS, ext2,
};
use crate::error::{AntelopeError, Result};
use crate::protocol::call::Call;

/// One mic emulation channel (`get_mic_emulations` entry,
/// `set_mic_emulation [preamp_ch] {target, emu_model, ch_swap, pattern}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicEmulation {
    /// Target microphone model.
    pub target: u8,
    /// Emulated microphone model.
    pub emu_model: u8,
    /// 1 = channels swapped.
    pub ch_swap: u8,
    /// Polar pattern (50 = the panel's default).
    pub pattern: u8,
}

impl MicEmulation {
    /// Field names, wire order.
    pub const FIELDS: [&'static str; 4] = ["target", "emu_model", "ch_swap", "pattern"];

    /// Field value by name.
    #[must_use]
    pub fn get(&self, field: &str) -> Option<u8> {
        Some(match field {
            "target" => self.target,
            "emu_model" => self.emu_model,
            "ch_swap" => self.ch_swap,
            "pattern" => self.pattern,
            _ => return None,
        })
    }

    /// Set a field by name; `false` if unknown.
    pub fn set(&mut self, field: &str, v: u8) -> bool {
        let slot = match field {
            "target" => &mut self.target,
            "emu_model" => &mut self.emu_model,
            "ch_swap" => &mut self.ch_swap,
            "pattern" => &mut self.pattern,
            _ => return false,
        };
        *slot = v;
        true
    }
}

/// One surround channel's EQ band.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurroundBand {
    /// Hz, 20..=20000.
    pub eq_freq: u16,
    /// Q × 100, 10..=1800.
    pub eq_qual: u16,
    /// Hundredths of a dB, -2400..=1200.
    pub eq_gain: i16,
    /// Filter type 0..=4.
    pub eq_ftype: u8,
}

/// A surround field and its range (the panel's `surr_descriptions`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldRange {
    /// Path segment.
    pub name: &'static str,
    /// Lowest value.
    pub min: i64,
    /// Highest value.
    pub max: i64,
}

const fn range(name: &'static str, min: i64, max: i64) -> FieldRange {
    FieldRange { name, min, max }
}

impl SurroundBand {
    /// Fields with their ranges, wire order (`eq_` prefix dropped).
    pub const FIELDS: [FieldRange; 4] = [
        range("freq", 20, 20_000),
        range("q", 10, 1800),
        range("gain", -2400, 1200),
        range("type", 0, 4),
    ];

    /// Field value by name.
    #[must_use]
    pub fn get(&self, field: &str) -> Option<i64> {
        Some(match field {
            "freq" => i64::from(self.eq_freq),
            "q" => i64::from(self.eq_qual),
            "gain" => i64::from(self.eq_gain),
            "type" => i64::from(self.eq_ftype),
            _ => return None,
        })
    }

    /// Set a field by name; `None` if unknown or out of the wire type.
    pub fn set(&mut self, field: &str, v: i64) -> Option<()> {
        match field {
            "freq" => self.eq_freq = u16::try_from(v).ok()?,
            "q" => self.eq_qual = u16::try_from(v).ok()?,
            "gain" => self.eq_gain = i16::try_from(v).ok()?,
            "type" => self.eq_ftype = u8::try_from(v).ok()?,
            _ => return None,
        }
        Some(())
    }
}

/// One surround channel (`get_surround {ext3: channel}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurroundChannel {
    /// Delay, 0..=1000.
    pub delay: u16,
    /// Gain, 0..=760 (600 = the panel's default, unity).
    pub gain: u16,
    /// 1 = polarity inverted.
    pub invert: u16,
    /// Exactly [`SURROUND_BANDS`] EQ bands.
    pub strips: Vec<SurroundBand>,
}

impl SurroundChannel {
    /// Scalar fields with their ranges, wire order.
    pub const FIELDS: [FieldRange; 3] = [
        range("delay", 0, 1000),
        range("gain", 0, 760),
        range("invert", 0, 1),
    ];

    /// Scalar field value by name.
    #[must_use]
    pub fn get(&self, field: &str) -> Option<i64> {
        Some(i64::from(match field {
            "delay" => self.delay,
            "gain" => self.gain,
            "invert" => self.invert,
            _ => return None,
        }))
    }

    /// Set a scalar field by name; `None` if unknown or out of range.
    pub fn set(&mut self, field: &str, v: i64) -> Option<()> {
        let v = u16::try_from(v).ok()?;
        match field {
            "delay" => self.delay = v,
            "gain" => self.gain = v,
            "invert" => self.invert = v,
            _ => return None,
        }
        Some(())
    }
}

/// The cyclic-state values patchbay writes, each with its own `set_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CyclicWrite {
    /// `set_brightness [0..=100]`: front-panel brightness.
    Brightness,
    /// `set_hard_mute [0|1]`: mutes every output.
    HardMute,
    /// `set_adat_gain [id, gain]`.
    AdatGain(u8),
    /// `set_spdif_gain [id, gain]`.
    SpdifGain(u8),
}

fn check(cond: bool, what: impl FnOnce() -> String) -> Result<()> {
    if cond {
        Ok(())
    } else {
        Err(AntelopeError::Invalid(what()))
    }
}

/// The call that writes a [`CyclicWrite`].
///
/// # Errors
/// An input index past the device's inputs, a value outside the wire
/// type.
pub fn cyclic_call(w: CyclicWrite, value: i64) -> Result<Call> {
    let within = |lo: i64, hi: i64| {
        check((lo..=hi).contains(&value), || {
            format!("{w:?}: {value} outside {lo}..={hi}")
        })
        .map(|()| value)
    };
    Ok(match w {
        CyclicWrite::Brightness => Call::new("set_brightness").arg(within(0, 100)?),
        CyclicWrite::HardMute => Call::new("set_hard_mute").arg(within(0, 1)?),
        CyclicWrite::AdatGain(id) => {
            check(id < ADAT_GAINS, || format!("ADAT gain {id}"))?;
            Call::new("set_adat_gain").arg(id).arg(within(-128, 127)?)
        }
        CyclicWrite::SpdifGain(id) => {
            check(id < SPDIF_GAINS, || format!("S/PDIF gain {id}"))?;
            Call::new("set_spdif_gain").arg(id).arg(within(-128, 127)?)
        }
    })
}

/// `["set_panning_law", [index], {}]`.
///
/// # Errors
/// Index outside [`PANNING_LAWS`].
pub fn panning_law_call(index: u8) -> Result<Call> {
    check(usize::from(index) < PANNING_LAWS.len(), || {
        format!("panning law {index}")
    })?;
    Ok(Call::new("set_panning_law").arg(index))
}

/// `["set_mic_emulation", [ch], {target, emu_model, ch_swap, pattern}]`,
/// as the panel sends it.
///
/// # Errors
/// Channel ≥ [`MIC_EMUS`].
pub fn mic_emulation_call(ch: u8, e: &MicEmulation) -> Result<Call> {
    check(ch < MIC_EMUS, || format!("mic emulation {ch}"))?;
    Ok(Call::new("set_mic_emulation")
        .arg(ch)
        .kwarg("target", e.target)
        .kwarg("emu_model", e.emu_model)
        .kwarg("ch_swap", e.ch_swap)
        .kwarg("pattern", e.pattern))
}

/// `["set_surround", [], {ext3: ch, delay, gain, invert, strips}]`: the
/// schema's first field is named `ext3`, and an `ext3` kwarg fills it and
/// the report header both.
///
/// # Errors
/// Channel ≥ 16, or not exactly 16 EQ bands.
pub fn surround_call(ch: u8, s: &SurroundChannel) -> Result<Call> {
    check(u16::from(ch) < SURROUND_CHANNELS, || {
        format!("surround channel {ch}")
    })?;
    check(s.strips.len() == usize::from(SURROUND_BANDS), || {
        format!(
            "surround needs {SURROUND_BANDS} bands, got {}",
            s.strips.len()
        )
    })?;
    Ok(Call::new("set_surround")
        .kwarg("ext3", ch)
        .kwarg("delay", s.delay)
        .kwarg("gain", s.gain)
        .kwarg("invert", s.invert)
        .kwarg("strips", serde_json::to_value(&s.strips)?))
}

/// `["set_stereo_link", [periph_id, pair, 0|1], {}]`.
///
/// # Errors
/// A table patchbay doesn't write.
pub fn stereo_link_call(table: &LinkTable, pair: u8, linked: bool) -> Result<Call> {
    check(table.writable, || {
        format!("{} links are read-only", table.key)
    })?;
    Ok(Call::new("set_stereo_link")
        .arg(table.ext3)
        .arg(pair)
        .arg(u8::from(linked)))
}

/// `["set_afx_bypass", [inst_id, type_id, enabled], {}]` (`enabled` 0 =
/// bypassed), as the panel's `Effect.bind_bypass` sends it.
#[must_use]
pub fn afx_bypass_call(ins: AfxSlot, enabled: bool) -> Call {
    Call::new("set_afx_bypass")
        .arg(ins.inst)
        .arg(ins.effect)
        .arg(u8::from(enabled))
}

/// The surround global section as flat `(field, value)` pairs: its
/// integer scalars, then `crossover/<n>/<field>` per crossover band.
#[must_use]
pub fn surround_global_fields(v: &Value) -> Vec<(String, i64)> {
    let Some(obj) = v.as_object() else {
        return Vec::new();
    };
    let scalars = obj
        .iter()
        .filter_map(|(k, x)| Some((k.clone(), x.as_i64()?)));
    let crossover = obj
        .get("crossover")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .zip(1_u32..)
        .flat_map(|(band, n)| {
            band.as_object()
                .into_iter()
                .flatten()
                .filter_map(move |(k, x)| Some((format!("crossover/{n}/{k}"), x.as_i64()?)))
        });
    scalars.chain(crossover).collect()
}

/// The link table a `set_stereo_link`'s `periph_id` names.
#[must_use]
pub fn link_table(periph: u8) -> Option<&'static LinkTable> {
    tables::LINK_TABLES.iter().find(|t| t.ext3 == periph)
}

impl Galaxy32 {
    async fn read(&self, method: &str, ext2: u64, index: u8) -> Result<Value> {
        self.client()
            .request(
                method,
                Vec::new(),
                vec![("ext3".to_owned(), json!(index))],
                (ext2, u64::from(index)),
            )
            .await
    }

    /// `get_panning_law`: index into [`PANNING_LAWS`].
    ///
    /// # Errors
    /// Request failure or shape mismatch.
    pub async fn get_panning_law(&self) -> Result<u8> {
        #[derive(Deserialize)]
        struct Reply {
            panning: u8,
        }
        let v = self.read("get_panning_law", ext2::PANNING_LAW, 0).await?;
        Ok(serde_json::from_value::<Reply>(v)?.panning)
    }

    /// `get_mic_emulations`: [`MIC_EMUS`] channels.
    ///
    /// # Errors
    /// Request failure or shape mismatch.
    pub async fn get_mic_emulations(&self) -> Result<Vec<MicEmulation>> {
        let v = self
            .read("get_mic_emulations", ext2::MIC_EMULATIONS, 0)
            .await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `get_surround {ext3: ch}`.
    ///
    /// # Errors
    /// Request failure or shape mismatch.
    pub async fn get_surround(&self, ch: u8) -> Result<SurroundChannel> {
        let v = self.read("get_surround", ext2::SURROUND, ch).await?;
        Ok(serde_json::from_value(v)?)
    }

    /// `get_surround_global`, as the device reports it.
    ///
    /// # Errors
    /// Request failure.
    pub async fn get_surround_global(&self) -> Result<Value> {
        self.read("get_surround_global", ext2::SURROUND_GLOBAL, 0)
            .await
    }

    /// `get_hdx_compensation_delays`: two banks of 32 delays.
    ///
    /// # Errors
    /// Request failure or shape mismatch.
    pub async fn get_hdx_delays(&self) -> Result<Vec<Vec<u8>>> {
        #[derive(Deserialize)]
        struct Bank {
            delays: Vec<u8>,
        }
        let v = self
            .read("get_hdx_compensation_delays", ext2::HDX_DELAYS, 0)
            .await?;
        let banks: Vec<Bank> = serde_json::from_value(v)?;
        Ok(banks.into_iter().map(|b| b.delays).collect())
    }

    /// One AFX instance's config and bypass state.
    ///
    /// # Errors
    /// The effect has no per-instance read, request failure, or a reply
    /// that isn't the effect's layout.
    pub async fn get_afx_config(&self, effect: &AfxEffect, inst: u8) -> Result<AfxConfig> {
        let (call, key) = effect.read_call(inst).ok_or_else(|| {
            AntelopeError::Invalid(format!("AFX `{}` has no per-instance read", effect.name))
        })?;
        let v = self.client().request_call(&call, key).await?;
        effect.parse_read(&v)
    }

    /// Send a prepared write (fire-and-forget).
    ///
    /// # Errors
    /// Socket failure.
    pub async fn send(&self, call: &Call) -> Result<()> {
        self.client().send(call).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn json_of(c: &Call) -> Value {
        serde_json::from_str(&c.to_json().unwrap()).unwrap()
    }

    #[test]
    fn writes_encode_as_the_panel_sends_them() {
        assert_eq!(
            json_of(&panning_law_call(3).unwrap()),
            json!(["set_panning_law", [3], {}])
        );
        assert!(panning_law_call(4).is_err());
        let e = MicEmulation {
            target: 1,
            emu_model: 2,
            ch_swap: 0,
            pattern: 50,
        };
        assert_eq!(
            json_of(&mic_emulation_call(7, &e).unwrap()),
            json!(["set_mic_emulation", [7], {"target": 1, "emu_model": 2, "ch_swap": 0, "pattern": 50}])
        );
        assert!(mic_emulation_call(8, &e).is_err());
        let ins = AfxSlot {
            effect: 39,
            inst: 3,
        };
        assert_eq!(
            json_of(&afx_bypass_call(ins, false)),
            json!(["set_afx_bypass", [3, 39, 0], {}])
        );
        assert_eq!(
            json_of(&cyclic_call(CyclicWrite::AdatGain(7), -3).unwrap()),
            json!(["set_adat_gain", [7, -3], {}])
        );
        assert_eq!(
            json_of(&cyclic_call(CyclicWrite::Brightness, 80).unwrap()),
            json!(["set_brightness", [80], {}])
        );
        assert!(cyclic_call(CyclicWrite::Brightness, 101).is_err());
        assert!(cyclic_call(CyclicWrite::HardMute, 2).is_err());
        assert!(cyclic_call(CyclicWrite::SpdifGain(2), 0).is_err());
    }

    #[test]
    fn stereo_links_write_only_the_panels_tables() {
        let adat = &tables::LINK_TABLES[0];
        assert_eq!(
            json_of(&stereo_link_call(adat, 2, true).unwrap()),
            json!(["set_stereo_link", [1, 2, 1], {}])
        );
        let mic_line = link_table(7).unwrap();
        assert!(stereo_link_call(mic_line, 0, true).is_err());
        assert!(
            tables::LINK_TABLES.iter().all(|t| t.ext3 != 0),
            "ext3 0 (get_preamps_links) wedges the device"
        );
    }

    #[test]
    fn surround_round_trips_through_its_reply() {
        let bands: Vec<Value> = (0..16)
            .map(|_| json!({"eq_freq": 30, "eq_ftype": 0, "eq_gain": -120, "eq_qual": 71}))
            .collect();
        let reply = json!({"delay": 0, "gain": 600, "invert": 0, "strips": bands});
        let mut s: SurroundChannel = serde_json::from_value(reply).unwrap();
        assert_eq!(s.get("gain"), Some(600));
        assert_eq!(s.strips[0].get("gain"), Some(-120));
        s.set("gain", 599).unwrap();
        s.strips[15].set("type", 1).unwrap();
        assert!(s.strips[0].set("gain", 40_000).is_none());
        let c = json_of(&surround_call(15, &s).unwrap());
        assert_eq!(c[0], "set_surround");
        assert_eq!(c[2]["ext3"], 15);
        assert_eq!(c[2]["gain"], 599);
        assert_eq!(c[2]["strips"][15]["eq_ftype"], 1);
        assert!(surround_call(16, &s).is_err());
    }

    #[test]
    fn surround_global_flattens_its_crossover_bands() {
        let v = json!({"channels_count": 16, "channel_order": [0, 1],
            "crossover": [{"hp_freq": 80, "level": 600}, {"hp_freq": 90, "level": 600}]});
        let f = surround_global_fields(&v);
        assert!(f.contains(&("channels_count".to_owned(), 16)));
        assert!(f.contains(&("crossover/2/hp_freq".to_owned(), 90)));
        assert!(!f.iter().any(|(k, _)| k == "channel_order"));
    }
}
