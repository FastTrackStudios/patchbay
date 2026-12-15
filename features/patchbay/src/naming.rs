//! Derived port names, the family side: what a device family implements
//! ([`PortNamer`]) and the one builder every family labels its channels
//! with ([`build_side`]), so every interface reads the same way.
//!
//! A family answers, for its host-audio node, "what does each capture
//! and playback channel carry right now", from the device's live routing
//! and the channel names patchbay owns. The engine re-asks whenever the
//! device reports a routing or name change and applies the answer as
//! aliases on the matching `PipeWire` ports (`server::naming`); user
//! aliases always win. The label format is documented on
//! [`crate::proto::DerivedNames`]'s module.

use std::collections::BTreeMap;

use crate::device::{BoxFuture, DeviceSnapshot};
use crate::proto::{
    DerivedChannel, DerivedNames, DerivedPair, DerivedSide, DeviceConfig, PairBasis, PortSide,
};

/// Between the channel number and what it carries.
pub const SEP: &str = " · ";
/// What an unrouted channel carries.
pub const UNROUTED: &str = "—";

/// What a family's [`PortNamer::derive`] gets.
#[derive(Debug, Clone)]
pub struct NamingInput {
    /// The device's config entry.
    pub config: DeviceConfig,
    /// The device's state (its adapter's `current()`).
    pub snapshot: DeviceSnapshot,
    /// Patchbay-owned channel names for this device, `<GROUP>:<1-based
    /// channel>` → name (the config's `channel_names`).
    pub names: BTreeMap<String, String>,
}

/// A family's port naming: given the device's state, what each channel
/// of its host node carries.
pub trait PortNamer: Send + Sync + 'static {
    /// Channel names to import into patchbay's config, `<GROUP>:<1-based
    /// channel>` → name, from wherever the vendor keeps them (the
    /// Antelope panel's persistence file). Called (off the async
    /// executor) when the config holds no names for the device yet, and
    /// on an explicit import; only names the config lacks are added. May
    /// block; must never write the vendor's files.
    fn import_names(&self, _config: &DeviceConfig) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Derive the names. Read only: never write to the device.
    ///
    /// # Errors
    /// Why nothing could be derived (the interface's ALSA card is not
    /// on this machine, a read failed).
    fn derive(&self, input: NamingInput) -> BoxFuture<'_, Result<DerivedNames, String>>;

    /// Whether a change of the param at `path` can change the names
    /// (routing changes and `SnapshotReplaced` always re-derive). The
    /// default says yes to everything.
    fn relevant(&self, _path: &str) -> bool {
        true
    }
}

/// Left or right of a stereo pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
}

impl Side {
    const fn letter(self) -> &'static str {
        match self {
            Self::Left => "L",
            Self::Right => "R",
        }
    }
}

/// The stereo membership a channel's source has on the device: the two
/// halves of one link share `key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// Identifies the pair on the device (`adat/2`, `MIXER_OUT1`).
    pub key: String,
    pub side: Side,
    /// [`PairBasis::Device`] or [`PairBasis::Inherent`].
    pub basis: PairBasis,
}

/// What a channel carries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carried {
    /// Display name (`Evo DI 1`, `Line In 9`, `Mix 2 L`); empty = nothing
    /// to say beyond the channel number.
    pub name: String,
    /// The device-side source, for the JSON (`ADAT_IN0:1`).
    pub source: String,
    /// Where a playback channel goes (`LINE_OUT0:5`).
    pub feeds: Vec<String>,
    /// Explicit stereo membership, when the device gives one.
    pub link: Option<Link>,
    /// The interface's own channel-map name (`MON L`), for
    /// [`PairBasis::Map`]; empty when none.
    pub map_name: String,
}

impl Carried {
    /// A source called `name` at `source`.
    #[must_use]
    pub fn new(name: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            source: source.into(),
            ..Self::default()
        }
    }
}

/// One host-node channel and what it carries (`None` = unrouted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelSpec {
    /// 0-based host-node channel.
    pub channel: u32,
    pub carries: Option<Carried>,
}

/// `name` split into its base and L/R side: `Sphere L` → (`Sphere`, L),
/// `GTR 1R` → (`GTR 1`, R), `OH Left` → (`OH`, L). The side letter must
/// follow a separator or a digit, so `Vocal`, `TALL` and `Bass DI` never
/// match.
#[must_use]
pub fn lr_split(name: &str) -> Option<(String, Side)> {
    let name = name.trim();
    let lower = name.to_ascii_lowercase();
    for (word, side) in [("left", Side::Left), ("right", Side::Right)] {
        if lower.ends_with(word) {
            let cut = name.len().checked_sub(word.len())?;
            let base = name.get(..cut)?;
            if base.ends_with([' ', '_', '-', '.', '/']) {
                return clean_base(base).map(|b| (b, side));
            }
        }
    }
    let mut chars = name.chars().rev();
    let side = match chars.next()? {
        'L' => Side::Left,
        'R' => Side::Right,
        _ => return None,
    };
    let before = chars.next()?;
    if !(before.is_ascii_digit() || matches!(before, ' ' | '_' | '-' | '.' | '/')) {
        return None;
    }
    let base = name.get(..name.len().checked_sub(1)?)?;
    clean_base(base).map(|b| (b, side))
}

fn clean_base(base: &str) -> Option<String> {
    let b = base.trim_end_matches([' ', '_', '-', '.', '/']).trim();
    (!b.is_empty()).then(|| b.to_owned())
}

/// What a pair of names reads as one thing: the shared base of an L/R
/// pair, a range for consecutive numbers (`Evo DI 1`/`Evo DI 2` →
/// `Evo DI 1–2`), the one name when both match or one is empty, else
/// `a / b`.
#[must_use]
pub fn pair_name(left: &str, right: &str) -> String {
    // Part by part when both have the same parts: `MIC/LINE/HIZ 1 ·
    // Keys L` + `MIC/LINE/HIZ 2 · Keys R` → `MIC/LINE/HIZ 1–2 · Keys`.
    let (lp, rp): (Vec<&str>, Vec<&str>) = (left.split(SEP).collect(), right.split(SEP).collect());
    if lp.len() > 1 && lp.len() == rp.len() {
        return lp
            .iter()
            .zip(&rp)
            .map(|(l, r)| pair_name(l, r))
            .collect::<Vec<_>>()
            .join(SEP);
    }
    if let (Some((a, Side::Left)), Some((b, Side::Right))) = (lr_split(left), lr_split(right))
        && a == b
    {
        return a;
    }
    if let (Some((pa, na)), Some((pb, nb))) = (
        crate::proto::split_port_number(left.trim()),
        crate::proto::split_port_number(right.trim()),
    ) && pa == pb
        && na.checked_add(1) == Some(nb)
    {
        return format!("{pa}{na}–{nb}");
    }
    match (left.trim(), right.trim()) {
        (a, b) if a == b => a.to_owned(),
        ("", b) => b.to_owned(),
        (a, "") => a.to_owned(),
        (a, b) => format!("{a} / {b}"),
    }
}

/// Whether `a` (on an even channel) and `b` (the next) are one stereo
/// signal, and why. An explicit link decides alone: two linked halves of
/// the same link pair; a channel linked elsewhere never pairs by name.
fn pair_basis(a: &Carried, b: &Carried) -> Option<PairBasis> {
    match (&a.link, &b.link) {
        (Some(la), Some(lb)) => {
            return (la.key == lb.key && la.side == Side::Left && lb.side == Side::Right)
                .then_some(la.basis);
        }
        (Some(_), None) | (None, Some(_)) => return None,
        (None, None) => {}
    }
    let lr = |l: &str, r: &str| match (lr_split(l), lr_split(r)) {
        (Some((x, Side::Left)), Some((y, Side::Right))) => x == y,
        _ => false,
    };
    if lr(&a.map_name, &b.map_name) {
        return Some(PairBasis::Map);
    }
    lr(&a.name, &b.name).then_some(PairBasis::Name)
}

const fn number(channel: u32) -> u32 {
    channel.saturating_add(1)
}

/// Label one side of an interface, pairing what is stereo.
///
/// Every channel gets `<prefix> <n> · <name>`. Adjacent channels that
/// are one stereo signal (left on an even channel) become a pair,
/// `<prefix> <n>–<n+1> · <name> (L/R)`, whose ports read `<prefix>
/// <n>–<n+1> · <name> L|R` (so the canvas, which joins `… L`/`… R` rows,
/// shows them as one row).
#[must_use]
pub fn build_side(side: PortSide, prefix: &str, mut specs: Vec<ChannelSpec>) -> DerivedSide {
    specs.sort_by_key(|s| s.channel);
    let mut channels = Vec::with_capacity(specs.len());
    let mut pairs = Vec::new();
    let mut idx = 0_usize;
    while let Some(spec) = specs.get(idx) {
        if let Some(pair) = specs
            .get(idx.saturating_add(1))
            .and_then(|next| as_pair(spec, next))
        {
            push_pair(prefix, &pair, &mut channels, &mut pairs);
            idx = idx.saturating_add(2);
            continue;
        }
        channels.push(single(prefix, spec));
        idx = idx.saturating_add(1);
    }
    DerivedSide {
        side,
        prefix: prefix.to_owned(),
        channels,
        pairs,
    }
}

/// Two adjacent specs that are one stereo signal.
struct Pair<'a> {
    left: u32,
    right: u32,
    left_src: &'a Carried,
    right_src: &'a Carried,
    basis: PairBasis,
}

fn as_pair<'a>(left: &'a ChannelSpec, right: &'a ChannelSpec) -> Option<Pair<'a>> {
    let (Some(left_src), Some(right_src)) = (&left.carries, &right.carries) else {
        return None;
    };
    if !left.channel.is_multiple_of(2) || left.channel.checked_add(1) != Some(right.channel) {
        return None;
    }
    pair_basis(left_src, right_src).map(|basis| Pair {
        left: left.channel,
        right: right.channel,
        left_src,
        right_src,
        basis,
    })
}

fn push_pair(
    prefix: &str,
    pair: &Pair<'_>,
    channels: &mut Vec<DerivedChannel>,
    pairs: &mut Vec<DerivedPair>,
) {
    let name = pair_name(&pair.left_src.name, &pair.right_src.name);
    let range = format!("{prefix} {}–{}", number(pair.left), number(pair.right));
    let body = if name.is_empty() {
        range
    } else {
        format!("{range}{SEP}{name}")
    };
    pairs.push(DerivedPair {
        left: pair.left,
        right: pair.right,
        label: format!("{body} (L/R)"),
        name,
        basis: pair.basis,
    });
    for (channel, carried, side) in [
        (pair.left, pair.left_src, Side::Left),
        (pair.right, pair.right_src, Side::Right),
    ] {
        channels.push(DerivedChannel {
            channel,
            label: format!("{body} {}", side.letter()),
            name: carried.name.clone(),
            source: carried.source.clone(),
            feeds: carried.feeds.clone(),
            pair: Some(pair.left),
            side: side.letter().to_owned(),
        });
    }
}

fn single(prefix: &str, spec: &ChannelSpec) -> DerivedChannel {
    let n = number(spec.channel);
    let blank = Carried::default();
    let carried = spec.carries.as_ref().unwrap_or(&blank);
    let label = match &spec.carries {
        None => format!("{prefix} {n}{SEP}{UNROUTED}"),
        Some(c) if c.name.is_empty() => format!("{prefix} {n}"),
        Some(c) => format!("{prefix} {n}{SEP}{}", c.name),
    };
    DerivedChannel {
        channel: spec.channel,
        label,
        name: carried.name.clone(),
        source: carried.source.clone(),
        feeds: carried.feeds.clone(),
        pair: None,
        side: String::new(),
    }
}

/// The 0-based host-node channel of an ALSA node's port, in either
/// naming the card's profile gives: a multichannel profile's positions
/// (`capture_AUX5` → 5, `monitor_AUX0` → 0) or the `pro-audio` profile's
/// 1-based numbers (`capture_6` → 5, `playback_1` → 0). The same card
/// switches between them across a profile change or a hot-plug, so both
/// are read. `None` for any other name (`capture_FL`).
#[must_use]
pub fn aux_channel(port_name: &str) -> Option<u32> {
    let (_, tail) = port_name.rsplit_once('_')?;
    if let Some(n) = tail.strip_prefix("AUX") {
        return n.parse().ok();
    }
    tail.parse::<u32>().ok()?.checked_sub(1)
}

/// The ALSA card id in a node's `object.path` (`alsa:acp:Galaxy32:2:capture`
/// → `Galaxy32`, `alsa:pcm:x16D:…` → `x16D`). `None` for non-ALSA paths.
#[must_use]
pub fn card_of_object_path(path: &str) -> Option<&str> {
    let mut parts = path.split(':');
    if parts.next()? != "alsa" {
        return None;
    }
    let _api = parts.next()?;
    parts.next().filter(|c| !c.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carried(name: &str) -> Option<Carried> {
        Some(Carried::new(name, ""))
    }

    fn spec(channel: u32, carries: Option<Carried>) -> ChannelSpec {
        ChannelSpec { channel, carries }
    }

    fn labels(side: &DerivedSide) -> Vec<&str> {
        side.channels.iter().map(|c| c.label.as_str()).collect()
    }

    #[test]
    fn lr_split_needs_a_separator_or_digit() {
        assert_eq!(lr_split("Sphere L"), Some(("Sphere".into(), Side::Left)));
        assert_eq!(lr_split("GTR 1R"), Some(("GTR 1".into(), Side::Right)));
        assert_eq!(lr_split("OH Left"), Some(("OH".into(), Side::Left)));
        assert_eq!(lr_split("AES/EBU R"), Some(("AES/EBU".into(), Side::Right)));
        assert_eq!(lr_split("Vocal"), None);
        assert_eq!(lr_split("TALL"), None);
        assert_eq!(lr_split("L"), None);
        assert_eq!(lr_split("Bass DI"), None);
    }

    #[test]
    fn pair_name_reads_as_one_thing() {
        assert_eq!(pair_name("Sphere L", "Sphere R"), "Sphere");
        assert_eq!(pair_name("Mix 2 L", "Mix 2 R"), "Mix 2");
        assert_eq!(pair_name("TB Bass", "TB Engineer"), "TB Bass / TB Engineer");
        assert_eq!(pair_name("Synth", "Synth"), "Synth");
        assert_eq!(pair_name("AFX Out 7", "AFX Out 8"), "AFX Out 7–8");
        assert_eq!(pair_name("Evo DI 1", "Evo DI 2"), "Evo DI 1–2");
        assert_eq!(pair_name("Evo DI 1", "Evo DI 3"), "Evo DI 1 / Evo DI 3");
        assert_eq!(
            pair_name("MIC/LINE/HIZ 1 · Keys L", "MIC/LINE/HIZ 2 · Keys R"),
            "MIC/LINE/HIZ 1–2 · Keys"
        );
    }

    #[test]
    fn unrouted_unnamed_and_named_channels() {
        let side = build_side(
            PortSide::Capture,
            "DAW In",
            vec![
                spec(4, carried("Evo DI 1")),
                spec(5, carried("Line In 9")),
                spec(15, None),
            ],
        );
        assert_eq!(
            labels(&side),
            [
                "DAW In 5 · Evo DI 1",
                "DAW In 6 · Line In 9",
                "DAW In 16 · —"
            ]
        );
        assert!(side.pairs.is_empty());
        let play = build_side(PortSide::Playback, "DAW Out", vec![spec(3, carried(""))]);
        assert_eq!(labels(&play), ["DAW Out 4"]);
    }

    #[test]
    fn names_ending_in_l_r_pair_on_an_even_channel_only() {
        let side = build_side(
            PortSide::Capture,
            "DAW In",
            vec![
                spec(6, carried("Sphere L")),
                spec(7, carried("Sphere R")),
                // Odd-aligned L/R never pairs.
                spec(9, carried("Room L")),
                spec(10, carried("Room R")),
            ],
        );
        assert_eq!(
            labels(&side),
            [
                "DAW In 7–8 · Sphere L",
                "DAW In 7–8 · Sphere R",
                "DAW In 10 · Room L",
                "DAW In 11 · Room R"
            ]
        );
        assert_eq!(side.pairs.len(), 1);
        let pair = side.pairs.first().cloned();
        assert_eq!(
            pair.map(|p| (p.label, p.basis)),
            Some(("DAW In 7–8 · Sphere (L/R)".to_owned(), PairBasis::Name))
        );
        let first = side.channels.first();
        assert_eq!(first.and_then(|c| c.pair), Some(6));
        assert_eq!(first.map(|c| c.side.as_str()), Some("L"));
    }

    fn linked(name: &str, key: &str, side: Side, basis: PairBasis) -> Option<Carried> {
        Some(Carried {
            link: Some(Link {
                key: key.into(),
                side,
                basis,
            }),
            ..Carried::new(name, "")
        })
    }

    #[test]
    fn an_explicit_link_decides_over_names() {
        let side = build_side(
            PortSide::Capture,
            "DAW In",
            vec![
                linked("TB Bass", "afx/16", Side::Left, PairBasis::Device),
                linked("TB Engineer", "afx/16", Side::Right, PairBasis::Device),
                linked("Mix 2 L", "MIXER_OUT1", Side::Left, PairBasis::Inherent),
                linked("Mix 2 R", "MIXER_OUT1", Side::Right, PairBasis::Inherent),
                // L/R names but each linked to something else: not a pair.
                linked("Keys L", "adat/1", Side::Left, PairBasis::Device),
                linked("Keys R", "adat/3", Side::Right, PairBasis::Device),
            ]
            .into_iter()
            .zip(0..)
            .map(|(c, ch)| spec(ch, c))
            .collect(),
        );
        let pairs: Vec<_> = side
            .pairs
            .iter()
            .map(|p| (p.label.as_str(), p.basis))
            .collect();
        assert_eq!(
            pairs,
            [
                (
                    "DAW In 1–2 · TB Bass / TB Engineer (L/R)",
                    PairBasis::Device
                ),
                ("DAW In 3–4 · Mix 2 (L/R)", PairBasis::Inherent),
            ]
        );
        assert_eq!(
            labels(&side).get(2..4),
            Some(&["DAW In 3–4 · Mix 2 L", "DAW In 3–4 · Mix 2 R"][..])
        );
    }

    #[test]
    fn a_channel_map_pair_beats_unrelated_names() {
        let mon = |name: &str, map: &str| {
            Some(Carried {
                map_name: map.into(),
                ..Carried::new(name, "")
            })
        };
        let side = build_side(
            PortSide::Capture,
            "In",
            vec![
                spec(2, mon("MON L", "MON L")),
                spec(3, mon("MON R", "MON R")),
            ],
        );
        assert_eq!(side.pairs.first().map(|p| p.basis), Some(PairBasis::Map));
        assert_eq!(labels(&side), ["In 3–4 · MON L", "In 3–4 · MON R"]);
    }

    #[test]
    fn port_and_object_path_parsing() {
        assert_eq!(aux_channel("capture_AUX63"), Some(63));
        assert_eq!(aux_channel("monitor_AUX0"), Some(0));
        assert_eq!(aux_channel("capture_FL"), None);
        // The pro-audio profile numbers ports from 1.
        assert_eq!(aux_channel("capture_1"), Some(0));
        assert_eq!(aux_channel("playback_64"), Some(63));
        assert_eq!(aux_channel("monitor_3"), Some(2));
        assert_eq!(aux_channel("capture_0"), None);
        assert_eq!(aux_channel("out1"), None);
        assert_eq!(
            card_of_object_path("alsa:acp:Galaxy32:2:capture"),
            Some("Galaxy32")
        );
        assert_eq!(card_of_object_path("alsa:pcm:x16D:0"), Some("x16D"));
        assert_eq!(card_of_object_path("v4l2:/dev/video0"), None);
    }
}
