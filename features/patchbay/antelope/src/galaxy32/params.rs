//! Galaxy32 ↔ generic parameter mapping: path grammar, descriptors, unit
//! conversions, and notification → [`DeviceEvent`] translation.
//!
//! Paths (1-based, like the panel):
//!
//! | path | kind |
//! |---|---|
//! | `mixer/{1-4}/strip/{1-32}/{level,pan,mute,solo,send}` | Level / Pan / Toggle |
//! | `mixer/{1-4}/master/{level,pan,mute,solo,send}` | same |
//! | `mixer/{1-4}/reverb/{room_size,…,on}` | Int 0..=255 (`on`: Toggle) |
//! | `monitor/{volume,mute,dim,mono}` | Int (raw) / Toggle |
//! | `trim/{line_in,line_out}/control` | Enum ALL/MANUAL |
//! | `trim/line_in/{1-32}` | Level (dBu, 22.0 = no attenuation) |
//! | `trim/line_out/{1-32}` | Level (dB of attenuation, 0 = none) |
//! | `clock/{sync_source,sample_rate}` | Enum, **disruptive** |
//! | `clock/{measured_rate,locked}` | read-only |
//! | `afx/strip/{1-32}/slot/{1-8}/effect` | Enum (index = effect type id) |
//! | `afx/strip/{1-32}/slot/{1-8}/bypass` | Toggle |
//! | `afx/strip/{1-32}/slot/{1-8}/{field}` | the effect's schema type (raw) |
//! | `link/{adat,spdif,mixer,afx}/{pair}` | Toggle (`mic_line`: read-only) |
//! | `mixer/panning_law` | Enum 0 / -6 / -3 / -4.5 dB |
//! | `mic_emu/{1-8}/{target,emu_model,ch_swap,pattern}` | Int (raw) |
//! | `surround/{1-16}/{delay,gain,invert}` | Int (raw, panel ranges) |
//! | `surround/{1-16}/eq/{1-16}/{freq,q,gain,type}` | Int (Hz, Q×100, dB×100, type) |
//! | `surround/global/…` | Int, read-only |
//! | `hdx/delays/{1-2}/{1-32}` | Int, read-only |
//! | cyclic-state params (`display/brightness`, `adat/gain/N`, …) | see cyclic.rs |

use patchbay::device::{ChannelRef, Crosspoint, DeviceEvent, ParamKind, ParamValue};
use serde_json::Value;

use super::afx::{AfxCatalog, AfxField, AfxFieldType};
use super::cyclic::CyclicParam;
use super::ops::{DeviceState, MonitorToggle, ReverbConfig, RouteSlot, TrimLevel};
use super::sections::{MicEmulation, SurroundBand, SurroundChannel, link_table};
use super::tables::{
    self, AFX_SLOTS, AFX_STRIPS, ATTENUATION_OFF, MIC_EMUS, MIXER_STRIPS, MIXERS, PAN_CENTER,
    PAN_LEFT, PAN_RIGHT, PANNING_LAWS, ROUTING_SLOTS, SAMPLE_RATES, SURROUND_BANDS,
    SURROUND_CHANNELS, SYNC_SOURCES, TRIM_CONTROL_OPTIONS, TRIM_LINE_IN, TRIM_LINE_OUT,
    TRIM_REFERENCE_DBU,
};
use crate::protocol::call::Call;

/// A trim bank (`get_trim_configs {ext3: id}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimBank {
    /// LINE IN, levels in dBu.
    LineIn,
    /// LINE OUT, levels in dB of attenuation.
    LineOut,
}

impl TrimBank {
    /// Both banks.
    pub const ALL: [Self; 2] = [Self::LineIn, Self::LineOut];

    /// `trim_id` on the wire.
    #[must_use]
    pub const fn id(self) -> u8 {
        match self {
            Self::LineIn => TRIM_LINE_IN,
            Self::LineOut => TRIM_LINE_OUT,
        }
    }

    /// Path segment.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::LineIn => "line_in",
            Self::LineOut => "line_out",
        }
    }

    fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.key() == key)
    }

    fn from_id(id: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|b| b.id() == id)
    }

    /// A level as the param reports it.
    #[must_use]
    pub fn value(self, l: TrimLevel) -> ParamValue {
        ParamValue::Level(match self {
            Self::LineIn => l.dbu(),
            Self::LineOut => l.dbu() - TRIM_REFERENCE_DBU,
        })
    }

    /// A param value back to the wire level.
    #[must_use]
    pub fn level(self, db: f64) -> Option<TrimLevel> {
        match self {
            Self::LineIn => dbu_trim(db),
            Self::LineOut => dbu_trim(db + TRIM_REFERENCE_DBU),
        }
    }

    fn kind(self) -> ParamKind {
        // TODO(trim-range): the bottom of both ranges is unconfirmed.
        match self {
            Self::LineIn => ParamKind::Level {
                min_db: 0.0,
                max_db: TRIM_REFERENCE_DBU,
            },
            Self::LineOut => ParamKind::Level {
                min_db: -TRIM_REFERENCE_DBU,
                max_db: 0.0,
            },
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::LineIn => "LINE IN",
            Self::LineOut => "LINE OUT",
        }
    }
}

/// What a param path is checked against besides its own grammar.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    /// AFX effect enum options (index = type id).
    pub afx_options: Vec<String>,
    /// The cyclic-state params.
    pub cyclic: Vec<CyclicParam>,
}

/// Mixer strip field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripField {
    Level,
    Pan,
    Mute,
    Solo,
    Send,
}

impl StripField {
    pub(crate) const ALL: [Self; 5] = [Self::Level, Self::Pan, Self::Mute, Self::Solo, Self::Send];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Level => "level",
            Self::Pan => "pan",
            Self::Mute => "mute",
            Self::Solo => "solo",
            Self::Send => "send",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.name() == s)
    }
}

/// A parsed parameter path (indices 0-based internally).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamPath {
    Strip {
        mixer: u8,
        ch: u8,
        field: StripField,
    },
    Reverb {
        mixer: u8,
        field: &'static str,
    },
    MonitorVolume,
    MonitorToggle(MonitorToggle),
    TrimControl(TrimBank),
    TrimLevel {
        bank: TrimBank,
        ch: u8,
    },
    SyncSource,
    SampleRate,
    MeasuredRate,
    Locked,
    AfxEffect {
        strip: u8,
        slot: u8,
    },
    AfxField {
        strip: u8,
        slot: u8,
        field: String,
    },
    AfxBypass {
        strip: u8,
        slot: u8,
    },
    /// A stereo link: `link/<table>/<pair>`, pair 1-based.
    Link {
        table: &'static tables::LinkTable,
        pair: u8,
    },
    PanningLaw,
    MicEmu {
        ch: u8,
        field: &'static str,
    },
    Surround {
        ch: u8,
        field: &'static str,
    },
    SurroundEq {
        ch: u8,
        band: u8,
        field: &'static str,
    },
    /// A `get_surround_global` field (read-only), path after `surround/global/`.
    SurroundGlobal(String),
    /// HDX compensation delay (read-only), bank and channel 0-based.
    HdxDelay {
        bank: u8,
        ch: u8,
    },
    /// Index into [`Catalog::cyclic`].
    Cyclic(usize),
}

/// Parse a 1-based index in `1..=max` into 0-based.
fn one_based(s: &str, max: u8) -> Option<u8> {
    let n: u8 = s.parse().ok()?;
    (1..=max).contains(&n).then(|| n.saturating_sub(1))
}

impl ParamPath {
    pub(crate) fn parse(path: &str, catalog: &Catalog) -> Option<Self> {
        if let Some(i) = catalog.cyclic.iter().position(|c| c.path == path) {
            return Some(Self::Cyclic(i));
        }
        let parts: Vec<&str> = path.split('/').collect();
        Self::parse_parts(&parts)
    }

    fn parse_parts(parts: &[&str]) -> Option<Self> {
        Some(match parts {
            ["mixer", m, "strip", ch, f] => Self::Strip {
                mixer: one_based(m, MIXERS)?,
                // Strips are 1-based on the wire too (0 = master).
                ch: one_based(ch, MIXER_STRIPS)?.saturating_add(1),
                field: StripField::parse(f)?,
            },
            ["mixer", m, "master", f] => Self::Strip {
                mixer: one_based(m, MIXERS)?,
                ch: tables::MIXER_MASTER,
                field: StripField::parse(f)?,
            },
            ["mixer", m, "reverb", f] => Self::Reverb {
                mixer: one_based(m, MIXERS)?,
                field: ReverbConfig::FIELDS.into_iter().find(|x| x == f)?,
            },
            ["monitor", "volume"] => Self::MonitorVolume,
            ["monitor", "dim"] => Self::MonitorToggle(MonitorToggle::Dim),
            ["monitor", "mute"] => Self::MonitorToggle(MonitorToggle::Mute),
            ["monitor", "mono"] => Self::MonitorToggle(MonitorToggle::Mono),
            ["trim", bank, "control"] => Self::TrimControl(TrimBank::from_key(bank)?),
            ["trim", bank, ch] => Self::TrimLevel {
                bank: TrimBank::from_key(bank)?,
                ch: one_based(ch, 32)?,
            },
            ["clock", "sync_source"] => Self::SyncSource,
            ["clock", "sample_rate"] => Self::SampleRate,
            ["clock", "measured_rate"] => Self::MeasuredRate,
            ["clock", "locked"] => Self::Locked,
            ["afx", "strip", s, "slot", k, "effect"] => Self::AfxEffect {
                strip: one_based(s, AFX_STRIPS)?,
                slot: one_based(k, u8::try_from(AFX_SLOTS).ok()?)?,
            },
            ["afx", "strip", s, "slot", k, "bypass"] => Self::AfxBypass {
                strip: one_based(s, AFX_STRIPS)?,
                slot: one_based(k, u8::try_from(AFX_SLOTS).ok()?)?,
            },
            ["afx", "strip", s, "slot", k, f] => Self::AfxField {
                strip: one_based(s, AFX_STRIPS)?,
                slot: one_based(k, u8::try_from(AFX_SLOTS).ok()?)?,
                field: (*f).to_owned(),
            },
            ["link", t, pair] => Self::Link {
                table: tables::LINK_TABLES.iter().find(|x| x.key == *t)?,
                pair: one_based(pair, u8::MAX)?,
            },
            ["mixer", "panning_law"] => Self::PanningLaw,
            ["mic_emu", ch, f] => Self::MicEmu {
                ch: one_based(ch, MIC_EMUS)?,
                field: MicEmulation::FIELDS.into_iter().find(|x| x == f)?,
            },
            ["surround", "global", rest @ ..] if !rest.is_empty() => {
                Self::SurroundGlobal(rest.join("/"))
            }
            ["surround", ch, "eq", band, f] => Self::SurroundEq {
                ch: one_based(ch, u8::try_from(SURROUND_CHANNELS).ok()?)?,
                band: one_based(band, SURROUND_BANDS)?,
                field: SurroundBand::FIELDS.iter().find(|x| x.name == *f)?.name,
            },
            ["surround", ch, f] => Self::Surround {
                ch: one_based(ch, u8::try_from(SURROUND_CHANNELS).ok()?)?,
                field: SurroundChannel::FIELDS.iter().find(|x| x.name == *f)?.name,
            },
            ["hdx", "delays", bank, ch] => Self::HdxDelay {
                bank: one_based(bank, 2)?,
                ch: one_based(ch, 32)?,
            },
            _ => return None,
        })
    }
}

// ── Path builders (1-based output) ────────────────────────────────────

pub fn strip_path(mixer: u8, ch: u8, f: StripField) -> String {
    let m = u16::from(mixer).saturating_add(1);
    if ch == tables::MIXER_MASTER {
        format!("mixer/{m}/master/{}", f.name())
    } else {
        format!("mixer/{m}/strip/{ch}/{}", f.name())
    }
}

pub fn reverb_path(mixer: u8, field: &str) -> String {
    format!(
        "mixer/{}/reverb/{field}",
        u16::from(mixer).saturating_add(1)
    )
}

pub fn trim_path(bank: TrimBank, ch: u8) -> String {
    format!("trim/{}/{}", bank.key(), u16::from(ch).saturating_add(1))
}

pub fn trim_control_path(bank: TrimBank) -> String {
    format!("trim/{}/control", bank.key())
}

/// 1-based path segment of a 0-based index.
fn n(i: u8) -> u16 {
    u16::from(i).saturating_add(1)
}

/// `afx/strip/S/slot/K/<leaf>` (0-based in, 1-based out).
pub fn afx_path(strip: u8, slot: u8, leaf: &str) -> String {
    format!("afx/strip/{}/slot/{}/{leaf}", n(strip), n(slot))
}

pub fn mic_emu_path(ch: u8, field: &str) -> String {
    format!("mic_emu/{}/{field}", n(ch))
}

pub fn surround_path(ch: u8, field: &str) -> String {
    format!("surround/{}/{field}", n(ch))
}

pub fn surround_eq_path(ch: u8, band: u8, field: &str) -> String {
    format!("surround/{}/eq/{}/{field}", n(ch), n(band))
}

pub fn afx_effect_path(strip: u8, slot: u8) -> String {
    afx_path(strip, slot, "effect")
}

/// `link/<table>/<pair>` (pair 0-based in, 1-based out).
pub fn link_path(table: &tables::LinkTable, pair: u8) -> String {
    format!("link/{}/{}", table.key, u16::from(pair).saturating_add(1))
}

pub fn monitor_path(t: MonitorToggle) -> String {
    format!("monitor/{}", t.state_key())
}

// ── Descriptors ───────────────────────────────────────────────────────

/// Static facts about a parameter.
pub struct Descriptor {
    pub(crate) label: String,
    pub(crate) kind: ParamKind,
    pub(crate) writable: bool,
    pub(crate) disruptive: bool,
}

const fn level_kind() -> ParamKind {
    ParamKind::Level {
        min_db: -96.0,
        max_db: 0.0,
    }
}

fn names(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| (*s).to_owned()).collect()
}

/// AFX effect enum options: index == effect type id (0 = none, gaps are
/// `type N`).
pub fn afx_options(cat: &AfxCatalog) -> Vec<String> {
    let max = cat
        .insertable()
        .filter_map(|e| e.type_id)
        .max()
        .unwrap_or(0);
    (0..=max)
        .map(|id| {
            if id == 0 {
                "none".to_owned()
            } else {
                cat.by_type(id)
                    .map_or_else(|| format!("type {id}"), |e| e.name.clone())
            }
        })
        .collect()
}

/// Clock params: writes interrupt audio, measured values are read-only.
fn clock_descriptor(p: &ParamPath) -> Descriptor {
    match p {
        ParamPath::SyncSource => Descriptor {
            label: "Clock source".into(),
            kind: ParamKind::Enum {
                options: names(&SYNC_SOURCES),
            },
            writable: true,
            disruptive: true,
        },
        ParamPath::SampleRate => Descriptor {
            label: "Sample rate".into(),
            kind: ParamKind::Enum {
                options: SAMPLE_RATES.iter().map(ToString::to_string).collect(),
            },
            writable: true,
            disruptive: true,
        },
        ParamPath::MeasuredRate => Descriptor {
            label: "Measured sample rate (Hz)".into(),
            kind: ParamKind::Int {
                min: 0,
                max: i64::from(u32::MAX),
            },
            writable: false,
            disruptive: false,
        },
        ParamPath::Locked => Descriptor {
            label: "Clock locked".into(),
            kind: ParamKind::Toggle,
            writable: false,
            disruptive: false,
        },
        _ => Descriptor {
            label: String::new(),
            kind: ParamKind::Text,
            writable: false,
            disruptive: false,
        },
    }
}

pub fn describe(p: &ParamPath, catalog: &Catalog) -> Descriptor {
    let d = |label: String, kind: ParamKind| Descriptor {
        label,
        kind,
        writable: true,
        disruptive: false,
    };
    match p {
        ParamPath::Strip { mixer, ch, field } => {
            let who = if *ch == tables::MIXER_MASTER {
                "master".to_owned()
            } else {
                format!("ch {ch}")
            };
            let label = format!(
                "MIX{} {who} {}",
                u16::from(*mixer).saturating_add(1),
                field.name()
            );
            let kind = match field {
                StripField::Level | StripField::Send => level_kind(),
                StripField::Pan => ParamKind::Pan,
                StripField::Mute | StripField::Solo => ParamKind::Toggle,
            };
            d(label, kind)
        }
        ParamPath::Reverb { mixer, field } => d(
            format!("MIX{} reverb {field}", u16::from(*mixer).saturating_add(1)),
            if *field == "on" {
                ParamKind::Toggle
            } else {
                ParamKind::Int { min: 0, max: 255 }
            },
        ),
        ParamPath::MonitorVolume => d(
            "Monitor volume (raw)".into(),
            ParamKind::Int {
                min: 0,
                max: i64::from(u16::MAX),
            },
        ),
        ParamPath::MonitorToggle(t) => d(format!("Monitor {}", t.state_key()), ParamKind::Toggle),
        ParamPath::TrimControl(bank) => d(
            format!("{} trim mode", bank.label()),
            ParamKind::Enum {
                options: names(&TRIM_CONTROL_OPTIONS),
            },
        ),
        ParamPath::TrimLevel { bank, ch } => d(
            match bank {
                TrimBank::LineIn => format!("LINE IN {} trim (dBu)", n(*ch)),
                TrimBank::LineOut => format!("LINE OUT {} trim (dB)", n(*ch)),
            },
            bank.kind(),
        ),
        ParamPath::SyncSource
        | ParamPath::SampleRate
        | ParamPath::MeasuredRate
        | ParamPath::Locked => clock_descriptor(p),
        ParamPath::AfxEffect { strip, slot } => d(
            format!(
                "AFX {} slot {} effect",
                u16::from(*strip).saturating_add(1),
                u16::from(*slot).saturating_add(1)
            ),
            ParamKind::Enum {
                options: catalog.afx_options.clone(),
            },
        ),
        ParamPath::AfxBypass { strip, slot } => d(
            format!("AFX {} slot {} bypass", n(*strip), n(*slot)),
            ParamKind::Toggle,
        ),
        ParamPath::Link { table, pair } => Descriptor {
            label: format!(
                "{} pair {} stereo link",
                table.key.to_ascii_uppercase(),
                u16::from(*pair).saturating_add(1)
            ),
            kind: ParamKind::Toggle,
            writable: table.writable,
            disruptive: false,
        },
        ParamPath::PanningLaw
        | ParamPath::MicEmu { .. }
        | ParamPath::Surround { .. }
        | ParamPath::SurroundEq { .. }
        | ParamPath::SurroundGlobal(_)
        | ParamPath::HdxDelay { .. }
        | ParamPath::Cyclic(_) => section_descriptor(p, catalog),
        ParamPath::AfxField { strip, slot, field } => d(
            format!(
                "AFX {} slot {} {field}",
                u16::from(*strip).saturating_add(1),
                u16::from(*slot).saturating_add(1)
            ),
            ParamKind::Int {
                min: i64::from(i32::MIN),
                max: i64::from(u32::MAX),
            },
        ),
    }
}

/// The sections outside the router and mixers (see `sections`, `cyclic`).
fn section_descriptor(p: &ParamPath, catalog: &Catalog) -> Descriptor {
    let rw = |label: String, kind: ParamKind| Descriptor {
        label,
        kind,
        writable: true,
        disruptive: false,
    };
    let ro = |label: String, kind: ParamKind| Descriptor {
        writable: false,
        ..rw(label, kind)
    };
    let int = |min: i64, max: i64| ParamKind::Int { min, max };
    match p {
        ParamPath::PanningLaw => rw(
            "Mixer panning law".into(),
            ParamKind::Enum {
                options: names(&PANNING_LAWS),
            },
        ),
        ParamPath::MicEmu { ch, field } => {
            rw(format!("Mic emulation {} {field}", n(*ch)), int(0, 255))
        }
        ParamPath::Surround { ch, field } => {
            let r = SurroundChannel::FIELDS.iter().find(|f| f.name == *field);
            rw(
                format!("Surround {} {field} (raw)", n(*ch)),
                int(r.map_or(0, |r| r.min), r.map_or(0, |r| r.max)),
            )
        }
        ParamPath::SurroundEq { ch, band, field } => {
            let r = SurroundBand::FIELDS.iter().find(|f| f.name == *field);
            let unit = match *field {
                "freq" => " (Hz)",
                "q" => " (Q × 100)",
                "gain" => " (dB × 100)",
                _ => "",
            };
            rw(
                format!("Surround {} EQ {} {field}{unit}", n(*ch), n(*band)),
                int(r.map_or(0, |r| r.min), r.map_or(0, |r| r.max)),
            )
        }
        ParamPath::SurroundGlobal(field) => ro(
            format!("Surround global {field}"),
            int(i64::from(i32::MIN), i64::from(u32::MAX)),
        ),
        ParamPath::HdxDelay { bank, ch } => ro(
            format!("HDX {} compensation delay {} (samples)", n(*bank), n(*ch)),
            int(0, 255),
        ),
        ParamPath::Cyclic(i) => catalog.cyclic.get(*i).map_or_else(
            || ro(String::new(), ParamKind::Text),
            |c| Descriptor {
                label: c.label.clone(),
                kind: c.kind.clone(),
                writable: c.target.is_some(),
                disruptive: c.disruptive,
            },
        ),
        _ => ro(String::new(), ParamKind::Text),
    }
}

/// The kind of one AFX field: its schema integer range, else text (floats
/// and arrays, written as JSON).
#[must_use]
pub fn afx_field_kind(f: &AfxField) -> ParamKind {
    f.ty.int_range()
        .map_or(ParamKind::Text, |(min, max)| ParamKind::Int { min, max })
}

/// An AFX field's wire value as a param value.
#[must_use]
pub fn afx_field_value(f: &AfxField, v: &Value) -> ParamValue {
    match (&f.ty, v.as_i64()) {
        (AfxFieldType::F32 | AfxFieldType::Other(_), _) | (_, None) => {
            ParamValue::Text(v.to_string())
        }
        (_, Some(n)) => ParamValue::Int(n),
    }
}

/// A param value as an AFX field's wire value.
#[must_use]
pub fn afx_wire_value(v: &ParamValue) -> Option<Value> {
    match v {
        ParamValue::Int(n) => Some(Value::from(*n)),
        ParamValue::Toggle(b) => Some(Value::from(u8::from(*b))),
        ParamValue::Enum(n) => Some(Value::from(*n)),
        ParamValue::Level(x) | ParamValue::Pan(x) => Some(Value::from(*x)),
        ParamValue::Text(t) => serde_json::from_str(t).ok(),
    }
}

// ── Unit conversions (no `as`: search-based float → int) ─────────────

/// Round a finite float to a `u8` in `lo..=hi` (clamped).
pub fn round_clamped_u8(x: f64, lo: u8, hi: u8) -> Option<u8> {
    if x.is_nan() {
        return None;
    }
    let r = x.round().clamp(f64::from(lo), f64::from(hi));
    (lo..=hi).find(|n| (f64::from(*n) - r).abs() < 0.5)
}

/// Round a finite, non-negative float to a `u16`.
pub fn round_u16(x: f64) -> Option<u16> {
    if !x.is_finite() || x < 0.0 || x > f64::from(u16::MAX) {
        return None;
    }
    // Binary search over the integer range: no lossy casts.
    let r = x.round();
    let (mut lo, mut hi) = (0u16, u16::MAX);
    while lo < hi {
        let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
        if f64::from(mid) < r {
            lo = mid.saturating_add(1);
        } else {
            hi = mid;
        }
    }
    Some(lo)
}

/// Wire attenuation → dB (0 → 0.0, 26 → -26.0).
pub fn attenuation_db(att: u8) -> f64 {
    -f64::from(att)
}

/// dB → wire attenuation, clamped to `0..=96` (-inf → 96).
pub fn db_attenuation(db: f64) -> Option<u8> {
    if db == f64::NEG_INFINITY {
        return Some(ATTENUATION_OFF);
    }
    round_clamped_u8(-db, 0, ATTENUATION_OFF)
}

/// Wire pan (2..=62, 32 centre) → -1.0..=1.0.
pub fn pan_f64(pan: u8) -> f64 {
    ((f64::from(pan) - f64::from(PAN_CENTER)) / 30.0).clamp(-1.0, 1.0)
}

/// -1.0..=1.0 → wire pan.
// Not `mul_add`: a fused multiply-add rounds differently, and this is
// the value the device is sent.
#[allow(clippy::suboptimal_flops)]
pub fn f64_pan(p: f64) -> Option<u8> {
    if !p.is_finite() {
        return None;
    }
    round_clamped_u8(
        f64::from(PAN_CENTER) + p.clamp(-1.0, 1.0) * 30.0,
        PAN_LEFT,
        PAN_RIGHT,
    )
}

/// dBu → trim level (tenths assumed for `fract`).
pub fn dbu_trim(dbu: f64) -> Option<TrimLevel> {
    if !dbu.is_finite() || dbu > TRIM_REFERENCE_DBU {
        return None;
    }
    let tenths = round_u16((TRIM_REFERENCE_DBU - dbu) * 10.0)?;
    Some(TrimLevel {
        whole: u8::try_from(tenths.checked_div(10)?).ok()?,
        fract: u8::try_from(tenths.checked_rem(10)?).ok()?,
    })
}

pub fn strip_value(field: StripField, s: super::ops::MixerStrip) -> ParamValue {
    match field {
        StripField::Level => ParamValue::Level(attenuation_db(s.level)),
        StripField::Send => ParamValue::Level(attenuation_db(s.send)),
        StripField::Pan => ParamValue::Pan(pan_f64(s.pan)),
        StripField::Mute => ParamValue::Toggle(s.mute != 0),
        StripField::Solo => ParamValue::Toggle(s.solo != 0),
    }
}

// ── Router mapping ────────────────────────────────────────────────────

/// Wire slot → generic source (`None` for type 18 / unknown types).
pub fn slot_source(slot: RouteSlot) -> Option<ChannelRef> {
    tables::source_type(slot.ty).map(|s| ChannelRef::new(s.id, u16::from(slot.ch)))
}

/// Crosspoints of one page (only its meaningful channels).
pub fn page_crosspoints(page: u8, slots: &[RouteSlot]) -> Vec<Crosspoint> {
    let Some(p) = tables::output_page(page) else {
        return Vec::new();
    };
    slots
        .iter()
        .zip(0..p.channels)
        .map(|(slot, ch)| Crosspoint {
            output: ChannelRef::new(p.id, ch),
            source: slot_source(*slot),
        })
        .collect()
}

// ── State / notification → events ────────────────────────────────────

const fn changed(path: String, value: ParamValue) -> DeviceEvent {
    DeviceEvent::ParamChanged { path, value }
}

/// Params derived from cyclic state (monitor + clock).
pub fn state_params(s: &DeviceState) -> Vec<(String, ParamValue)> {
    let mut v = vec![
        (
            "monitor/volume".to_owned(),
            ParamValue::Int(i64::from(s.monitor.volume)),
        ),
        (
            monitor_path(MonitorToggle::Mute),
            ParamValue::Toggle(s.monitor.mute),
        ),
        (
            monitor_path(MonitorToggle::Dim),
            ParamValue::Toggle(s.monitor.dim),
        ),
        (
            monitor_path(MonitorToggle::Mono),
            ParamValue::Toggle(s.monitor.mono),
        ),
        (
            "clock/sync_source".to_owned(),
            ParamValue::Enum(u32::from(s.sync_source)),
        ),
        (
            "clock/measured_rate".to_owned(),
            ParamValue::Int(i64::from(s.sample_rate)),
        ),
        ("clock/locked".to_owned(), ParamValue::Toggle(s.locked)),
    ];
    if let Some(i) = tables::sample_rate_index(s.sample_rate).and_then(|i| u32::try_from(i).ok()) {
        v.push(("clock/sample_rate".to_owned(), ParamValue::Enum(i)));
    }
    v
}

/// Events for params that differ between two cyclic states.
pub fn state_events(prev: Option<&DeviceState>, next: &DeviceState) -> Vec<DeviceEvent> {
    let old = prev.map(state_params).unwrap_or_default();
    state_params(next)
        .into_iter()
        .filter(|(p, v)| !old.iter().any(|(op, ov)| op == p && ov == v))
        .map(|(p, v)| changed(p, v))
        .collect()
}

fn arg_u8(call: &Call, i: usize) -> Option<u8> {
    call.args
        .get(i)?
        .as_u64()
        .and_then(|n| u8::try_from(n).ok())
}

fn cell_pair(v: &Value) -> Option<(u8, u8)> {
    let a = v.as_array()?;
    let x = u8::try_from(a.first()?.as_u64()?).ok()?;
    let y = u8::try_from(a.get(1)?.as_u64()?).ok()?;
    Some((x, y))
}

/// Translate a rebroadcast write (another client's `set_*`) into events.
pub fn notification_events(call: &Call) -> Vec<DeviceEvent> {
    let mut out = Vec::new();
    match call.method.as_str() {
        "set_mixer" => {
            let (Some(mixer), Some(ch)) = (arg_u8(call, 0), arg_u8(call, 1)) else {
                return out;
            };
            for f in StripField::ALL {
                let Some(raw) = call
                    .kwarg_value(f.name())
                    .and_then(Value::as_u64)
                    .and_then(|n| u8::try_from(n).ok())
                else {
                    continue;
                };
                let strip = super::ops::MixerStrip {
                    level: raw,
                    pan: raw,
                    mute: raw,
                    solo: raw,
                    send: raw,
                };
                out.push(changed(strip_path(mixer, ch, f), strip_value(f, strip)));
            }
        }
        "set_stereo_link" => {
            let (Some(periph), Some(pair), Some(linked)) =
                (arg_u8(call, 0), arg_u8(call, 1), arg_u8(call, 2))
            else {
                return out;
            };
            if let Some(table) = link_table(periph) {
                out.push(changed(
                    link_path(table, pair),
                    ParamValue::Toggle(linked != 0),
                ));
            }
        }
        "set_routing" => {
            let (Some(page), Some(cells)) =
                (arg_u8(call, 0), call.args.get(1).and_then(Value::as_array))
            else {
                return out;
            };
            let slots: Vec<RouteSlot> = cells
                .iter()
                .filter_map(cell_pair)
                .map(|(ty, ch)| RouteSlot { ty, ch })
                .collect();
            out.extend(
                page_crosspoints(page, &slots)
                    .into_iter()
                    .map(DeviceEvent::RouteChanged),
            );
        }
        "set_trim_config" => {
            let (Some(bank), Some(control), Some(cells)) = (
                arg_u8(call, 0).and_then(TrimBank::from_id),
                arg_u8(call, 1),
                call.args.get(2).and_then(Value::as_array),
            ) else {
                return out;
            };
            out.push(changed(
                trim_control_path(bank),
                ParamValue::Enum(u32::from(control)),
            ));
            for (ch, (whole, fract)) in
                (0..).zip(cells.iter().filter_map(cell_pair).take(ROUTING_SLOTS))
            {
                let l = TrimLevel { whole, fract };
                out.push(changed(trim_path(bank, ch), bank.value(l)));
            }
        }
        "set_panning_law" => {
            if let Some(i) = arg_u8(call, 0) {
                out.push(changed(
                    "mixer/panning_law".into(),
                    ParamValue::Enum(u32::from(i)),
                ));
            }
        }
        "set_afx_order" => {
            let (Some(strip), Some(slots)) =
                (arg_u8(call, 0), call.args.get(1).and_then(Value::as_array))
            else {
                return out;
            };
            let types: Vec<u8> = slots
                .iter()
                .filter_map(|s| s.get("type")?.as_u64().and_then(|n| u8::try_from(n).ok()))
                .collect();
            for slot in 0..u8::try_from(AFX_SLOTS).unwrap_or(u8::MAX) {
                let ty = types.get(usize::from(slot)).copied().unwrap_or(0);
                out.push(changed(
                    afx_effect_path(strip, slot),
                    ParamValue::Enum(u32::from(ty)),
                ));
            }
        }
        "set_reverb_config" => {
            let Some(mixer) = arg_u8(call, 0) else {
                return out;
            };
            for (i, f) in ReverbConfig::FIELDS.iter().enumerate() {
                let Some(v) = arg_u8(call, i.saturating_add(1)) else {
                    continue;
                };
                let value = if *f == "on" {
                    ParamValue::Toggle(v != 0)
                } else {
                    ParamValue::Int(i64::from(v))
                };
                out.push(changed(reverb_path(mixer, f), value));
            }
        }
        _ => {}
    }
    out
}
