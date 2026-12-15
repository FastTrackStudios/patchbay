//! The Galaxy32's derived port names.
//!
//! The PCIe/Thunderbolt node's capture channel `n` (`capture_AUX<n>`) is
//! DAW IN `n + 1`: routing page `COM_REC0` (DAW IN 1-32) or `COM_REC1`
//! (33-64), slot `n mod 32`. It is named after the source that page
//! routes to it. Playback channel `n` is DAW OUT `n + 1` (`COM_PLAY0/1`
//! as a source), named after the user's name for it, else where the
//! device sends it.
//!
//! Names: the Galaxy stores no channel names. Antelope's panel keeps them
//! host-side in its persistence file (`TMP_ROUTING.routing_matrix[].
//! channels[]`, `uniqueid` like `ADAT_IN0CH1`); patchbay imports them
//! once into its own config (`channel_names`, keyed `ADAT_IN0:1`, the
//! group id and the 1-based channel within the group) and owns them
//! after that. The panel's file is only ever read.
//!
//! Pairs: a source pair is stereo when its link table says so
//! (`link/adat|spdif|afx/<pair>`, read from `get_*_links`), a mixer
//! bus's L/R outputs always are, and otherwise channel names ending in
//! L/R are a weak hint.

use std::collections::BTreeMap;
use std::path::PathBuf;

use patchbay::device::{ChannelRef, DeviceSnapshot, ParamValue};
use patchbay::naming::{Carried, ChannelSpec, Link, NamingInput, PortNamer, Side, build_side};
use patchbay::proto::{DerivedNames, DeviceConfig, PairBasis, PortSide};
use serde_json::Value;

use super::tables::{ROUTING_SLOTS, link_table_for};

/// The Galaxy's ALSA card id (`/proc/asound/cards`: `Galaxy32`), which
/// its `PipeWire` nodes carry as `alsa.id`.
pub const CARD: &str = "Galaxy32";

/// Capture pages in channel order.
const DAW_IN_PAGES: [&str; 2] = ["COM_REC0", "COM_REC1"];
/// Playback source groups in channel order.
const DAW_OUT_GROUPS: [&str; 2] = ["COM_PLAY0", "COM_PLAY1"];

/// Where the panel keeps its state: `$PATCHBAY_ANTELOPE_PERSISTENCE`,
/// else `$XDG_DATA_HOME` (or `~/.local/share`)
/// `/open-antelope/.AntelopeAudio/galaxy32/persistence.JSON`.
#[must_use]
pub fn persistence_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PATCHBAY_ANTELOPE_PERSISTENCE") {
        return Some(PathBuf::from(p));
    }
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
    Some(data.join("open-antelope/.AntelopeAudio/galaxy32/persistence.JSON"))
}

/// A name the panel gave a channel, as opposed to its placeholder: the
/// panel fills unnamed channels with their number (`9`, `33`), `M`
/// (mute) or `O1` (oscillator).
fn is_real_name(name: &str) -> bool {
    let n = name.trim();
    !n.is_empty() && !n.chars().all(|c| c.is_ascii_digit())
}

/// The user's channel names in the panel's persistence file, as
/// `<GROUP>:<1-based channel>` → name. Placeholders and the pseudo
/// groups (`MUTE0`, `OSCILLATOR0`) are skipped.
#[must_use]
pub fn parse_persistence(json: &str) -> Vec<(String, String)> {
    let Ok(doc) = serde_json::from_str::<Value>(json) else {
        return Vec::new();
    };
    let Some(groups) = doc
        .pointer("/TMP_ROUTING/routing_matrix")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for g in groups {
        let Some(id) = g.get("group_id").and_then(Value::as_str) else {
            continue;
        };
        if id.starts_with("MUTE") || id.starts_with("OSCILLATOR") {
            continue;
        }
        let channels = g.get("channels").and_then(Value::as_array);
        for (n, ch) in (1_u32..).zip(channels.into_iter().flatten()) {
            let Some(name) = ch.get("name").and_then(Value::as_str) else {
                continue;
            };
            if is_real_name(name) {
                out.push((format!("{id}:{n}"), name.trim().to_owned()));
            }
        }
    }
    out
}

/// A group id split into its base and bank: `DANTE_IN1` → (`DANTE_IN`, 1).
fn bank(group: &str) -> (&str, u32) {
    let digits = group.chars().rev().take_while(char::is_ascii_digit).count();
    let cut = group.len().saturating_sub(digits);
    let (base, n) = group.split_at(cut);
    (base, n.parse().unwrap_or(0))
}

/// The panel's own name for a channel nobody named: `Line In 9`,
/// `DAW Out 33`, `Mix 2 L`, `S/PDIF R`, `Mix 4 In 22`.
#[must_use]
pub fn vendor_name(group: &str, channel: u16) -> String {
    let (base, b) = bank(group);
    let ch = u32::from(channel);
    let lr = if ch.is_multiple_of(2) { "L" } else { "R" };
    // Two 32-channel banks count on: DANTE_IN1 ch 0 is Dante In 33.
    let n = b
        .saturating_mul(u32::try_from(ROUTING_SLOTS).unwrap_or(32))
        .saturating_add(ch)
        .saturating_add(1);
    let one = ch.saturating_add(1);
    let mix = b.saturating_add(1);
    match base {
        "LINE_IN" => format!("Line In {n}"),
        "LINE_OUT" => format!("Line Out {n}"),
        "COM_PLAY" => format!("DAW Out {n}"),
        "COM_REC" => format!("DAW In {n}"),
        "DANTE_IN" => format!("Dante In {n}"),
        "DANTE_OUT" => format!("Dante Out {n}"),
        "DIGI_IN" => format!("HDX In {n}"),
        "DIGI_OUT" => format!("HDX Out {n}"),
        "MADI_IN" => format!("MADI In {n}"),
        "MADI_OUT" => format!("MADI Out {n}"),
        "ADAT_IN" => format!("ADAT In {one}"),
        "ADAT_OUT" => format!("ADAT Out {one}"),
        "SPDIF_IN" => format!("S/PDIF {lr}"),
        "SPDIF_OUT" => format!("S/PDIF Out {lr}"),
        "AFX_OUT" => format!("AFX Out {one}"),
        "AFX_IN" => format!("AFX In {one}"),
        "MIXER_OUT" => format!("Mix {mix} {lr}"),
        "MIXER_IN" => format!("Mix {mix} In {one}"),
        "MIC_OUT" => format!("Mic Emu {one}"),
        "MIC_IN" => format!("Mic Emu In {one}"),
        "SURROUND_OUT" => format!("Surround {one}"),
        "SURROUND_IN" => format!("Surround In {one}"),
        "MONITOR" => format!("Monitor {lr}"),
        _ => format!("{group} {one}"),
    }
}

/// What a source channel is called: the user's name, else the vendor's.
fn source_name(src: &ChannelRef, names: &BTreeMap<String, String>) -> String {
    names
        .get(&src.to_string())
        .filter(|n| is_real_name(n))
        .cloned()
        .unwrap_or_else(|| vendor_name(&src.group, src.channel))
}

/// The stereo link a source channel is part of, if the device says so.
fn source_link(src: &ChannelRef, snapshot: &DeviceSnapshot) -> Option<Link> {
    let side = if src.channel.is_multiple_of(2) {
        Side::Left
    } else {
        Side::Right
    };
    if bank(&src.group).0 == "MIXER_OUT" {
        return Some(Link {
            key: src.group.clone(),
            side,
            basis: PairBasis::Inherent,
        });
    }
    let table = link_table_for(&src.group)?;
    let pair = src.channel / 2;
    let path = format!("link/{}/{}", table.key, u32::from(pair).saturating_add(1));
    match snapshot.param(&path).map(|p| &p.value) {
        Some(ParamValue::Toggle(true)) => Some(Link {
            key: path,
            side,
            basis: PairBasis::Device,
        }),
        _ => None,
    }
}

/// `DAW IN`: one spec per capture channel, from the two COM_REC pages.
fn capture(snapshot: &DeviceSnapshot, names: &BTreeMap<String, String>) -> Vec<ChannelSpec> {
    let mut specs = Vec::new();
    for (page, group) in (0_u32..).zip(DAW_IN_PAGES) {
        for x in snapshot.routes.iter().filter(|x| x.output.group == group) {
            let channel = page
                .saturating_mul(u32::try_from(ROUTING_SLOTS).unwrap_or(32))
                .saturating_add(u32::from(x.output.channel));
            let carries = x.source.as_ref().map(|src| Carried {
                link: source_link(src, snapshot),
                ..Carried::new(source_name(src, names), src.to_string())
            });
            specs.push(ChannelSpec { channel, carries });
        }
    }
    specs
}

/// `DAW OUT`: one spec per playback channel, named by the user, else by
/// where the device sends it (`→ Mix 4 In 22`).
fn playback(snapshot: &DeviceSnapshot, names: &BTreeMap<String, String>) -> Vec<ChannelSpec> {
    let mut specs = Vec::new();
    for (bank_n, group) in (0_u32..).zip(DAW_OUT_GROUPS) {
        let Some(g) = snapshot.input(group) else {
            continue;
        };
        for ch in 0..g.channels {
            let src = ChannelRef::new(group, ch);
            let feeds: Vec<&ChannelRef> = snapshot
                .routes
                .iter()
                .filter(|x| x.source.as_ref() == Some(&src))
                .map(|x| &x.output)
                .collect();
            let name = names
                .get(&src.to_string())
                .filter(|n| is_real_name(n))
                .cloned()
                .or_else(|| {
                    let first = feeds.first()?;
                    let to = vendor_name(&first.group, first.channel);
                    Some(match feeds.len().saturating_sub(1) {
                        0 => format!("→ {to}"),
                        more => format!("→ {to} +{more}"),
                    })
                })
                .unwrap_or_default();
            specs.push(ChannelSpec {
                channel: bank_n
                    .saturating_mul(u32::try_from(ROUTING_SLOTS).unwrap_or(32))
                    .saturating_add(u32::from(ch)),
                carries: Some(Carried {
                    feeds: feeds.iter().map(ToString::to_string).collect(),
                    ..Carried::new(name, src.to_string())
                }),
            });
        }
    }
    specs
}

/// The Galaxy's derived names from its state and patchbay's channel
/// names.
#[must_use]
pub fn derive(snapshot: &DeviceSnapshot, names: &BTreeMap<String, String>) -> DerivedNames {
    DerivedNames {
        card: CARD.to_owned(),
        sides: vec![
            build_side(PortSide::Capture, "DAW In", capture(snapshot, names)),
            build_side(PortSide::Playback, "DAW Out", playback(snapshot, names)),
        ],
    }
}

/// The Galaxy32 family's [`PortNamer`].
#[derive(Debug, Default)]
pub struct GalaxyNamer;

impl PortNamer for GalaxyNamer {
    fn import_names(&self, _config: &DeviceConfig) -> Vec<(String, String)> {
        let Some(path) = persistence_path() else {
            return Vec::new();
        };
        match std::fs::read_to_string(&path) {
            Ok(json) => parse_persistence(&json),
            Err(e) => {
                tracing::debug!(path = %path.display(), error = %e, "no Antelope panel names to import");
                Vec::new()
            }
        }
    }

    fn derive(
        &self,
        input: NamingInput,
    ) -> patchbay::device::BoxFuture<'_, Result<DerivedNames, String>> {
        Box::pin(async move { Ok(derive(&input.snapshot, &input.names)) })
    }

    fn relevant(&self, path: &str) -> bool {
        path.starts_with("link/")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use patchbay::device::{
        Crosspoint, DeviceId, DeviceInfo, Param, ParamKind, PortGroup, Transport,
    };

    const PERSISTENCE: &str = include_str!("../../tests/fixtures/antelope/persistence_names.json");

    /// Source type index → group id, as `tables::SOURCE_TYPES`.
    fn group(ty: u8) -> Option<&'static str> {
        super::super::tables::source_type(ty).map(|s| s.id)
    }

    /// The live Galaxy's DAW IN pages and links (2026-12-14, read with
    /// `examples/galaxy_links.rs`).
    fn live() -> DeviceSnapshot {
        let page2: [(u8, u16); 32] = [
            (11, 30),
            (11, 31),
            (13, 0),
            (13, 1),
            (9, 0),
            (0, 8),
            (9, 2),
            (9, 3),
            (9, 4),
            (0, 11),
            (0, 12),
            (0, 13),
            (0, 15),
            (0, 14),
            (0, 3),
            (18, 0),
            (0, 0),
            (0, 1),
            (0, 9),
            (0, 5),
            (0, 16),
            (0, 17),
            (0, 6),
            (0, 7),
            (10, 0),
            (10, 1),
            (0, 18),
            (0, 19),
            (0, 20),
            (0, 21),
            (0, 22),
            (18, 0),
        ];
        let mut page3 = [(18_u8, 0_u16); 32];
        page3[6] = (11, 6);
        page3[7] = (11, 7);
        page3[8] = (11, 8);
        page3[22] = (4, 22);
        page3[23] = (4, 23);
        let mut routes = Vec::new();
        for (page, slots) in [("COM_REC0", page2), ("COM_REC1", page3)] {
            for (ch, (ty, c)) in (0_u16..).zip(slots) {
                routes.push(Crosspoint {
                    output: ChannelRef::new(page, ch),
                    source: group(ty).map(|g| ChannelRef::new(g, c)),
                });
            }
        }
        // DAW Out 26 → Mix 4 In 22 (the change made from the panel), and
        // DAW Out 1 → HDX Out 1 + AFX In 1.
        for (out, ch, from) in [
            ("MIXER_IN3", 21, 25),
            ("DIGI_OUT0", 0, 0),
            ("AFX_IN0", 0, 0),
        ] {
            routes.push(Crosspoint {
                output: ChannelRef::new(out, ch),
                source: Some(ChannelRef::new("COM_PLAY0", from)),
            });
        }
        let link = |key: &str, pair: u16, on: bool| Param {
            path: format!("link/{key}/{}", pair + 1),
            label: String::new(),
            kind: ParamKind::Toggle,
            value: ParamValue::Toggle(on),
            writable: false,
            disruptive: false,
        };
        let mut params: Vec<Param> = (0..16)
            .map(|p| link("afx", p, [0, 3, 8, 10, 11, 12, 13, 14, 15].contains(&p)))
            .collect();
        params.extend((0..4).map(|p| link("adat", p, false)));
        params.push(link("spdif", 0, false));
        DeviceSnapshot {
            info: DeviceInfo {
                id: DeviceId::from_parts("antelope", "galaxy32", "4202524000109"),
                vendor: "Antelope Audio".into(),
                model: "Galaxy32".into(),
                serial: None,
                firmware: None,
                transport: Transport::Other {
                    description: String::new(),
                },
                online: true,
            },
            inputs: super::super::tables::SOURCE_TYPES
                .iter()
                .map(|s| PortGroup {
                    id: s.id.into(),
                    name: s.name.into(),
                    channels: s.channels,
                })
                .collect(),
            outputs: Vec::new(),
            routes,
            params,
        }
    }

    fn names() -> BTreeMap<String, String> {
        parse_persistence(PERSISTENCE).into_iter().collect()
    }

    fn labels(d: &DerivedNames, side: PortSide) -> Vec<String> {
        d.side(side)
            .unwrap()
            .channels
            .iter()
            .map(|c| c.label.clone())
            .collect()
    }

    #[test]
    fn the_panels_names_import_without_placeholders() {
        let n = names();
        assert_eq!(n.get("ADAT_IN0:1").map(String::as_str), Some("Evo DI 1"));
        assert_eq!(n.get("ADAT_IN0:3").map(String::as_str), Some("Sphere L"));
        assert_eq!(n.get("COM_PLAY0:1").map(String::as_str), Some("G32 Daw L"));
        assert_eq!(n.get("COM_PLAY0:3").map(String::as_str), Some("Click"));
        assert_eq!(n.get("AFX_OUT0:31").map(String::as_str), Some("TB Bass"));
        assert_eq!(n.get("DANTE_IN0:21").map(String::as_str), Some("GTR 1L"));
        assert!(!n.contains_key("LINE_IN0:9"), "a number is a placeholder");
        assert!(
            !n.keys()
                .any(|k| k.starts_with("MUTE") || k.starts_with("OSC"))
        );
    }

    #[test]
    fn the_live_daw_in_pages_name_all_64_capture_channels() {
        let d = derive(&live(), &names());
        let cap = labels(&d, PortSide::Capture);
        assert_eq!(cap.len(), 64);
        assert_eq!(
            cap[..10],
            [
                "DAW In 1–2 · TB Bass / TB Engineer L",
                "DAW In 1–2 · TB Bass / TB Engineer R",
                "DAW In 3–4 · Mix 2 L",
                "DAW In 3–4 · Mix 2 R",
                "DAW In 5 · Evo DI 1",
                "DAW In 6 · Line In 9",
                "DAW In 7–8 · Sphere L",
                "DAW In 7–8 · Sphere R",
                "DAW In 9 · ADAT In 5",
                "DAW In 10 · Line In 12",
            ]
        );
        assert_eq!(cap[15], "DAW In 16 · —");
        // S/PDIF: the link table says unlinked, the vendor names say L/R.
        assert_eq!(cap[24], "DAW In 25–26 · S/PDIF L");
        // Page 2: AFX OUT 7/8 are linked (AFX pair 4), Dante 55/56 not.
        assert_eq!(cap[38], "DAW In 39–40 · AFX Out 7–8 L");
        assert_eq!(cap[40], "DAW In 41 · AFX Out 9");
        assert_eq!(cap[54], "DAW In 55 · Dante In 55");
        assert_eq!(cap[63], "DAW In 64 · —");

        let pairs: Vec<(String, PairBasis)> = d
            .side(PortSide::Capture)
            .unwrap()
            .pairs
            .iter()
            .map(|p| (p.label.clone(), p.basis))
            .collect();
        assert_eq!(
            pairs,
            [
                (
                    "DAW In 1–2 · TB Bass / TB Engineer (L/R)".to_owned(),
                    PairBasis::Device
                ),
                ("DAW In 3–4 · Mix 2 (L/R)".to_owned(), PairBasis::Inherent),
                ("DAW In 7–8 · Sphere (L/R)".to_owned(), PairBasis::Name),
                ("DAW In 25–26 · S/PDIF (L/R)".to_owned(), PairBasis::Name),
                (
                    "DAW In 39–40 · AFX Out 7–8 (L/R)".to_owned(),
                    PairBasis::Device
                ),
            ]
        );
    }

    #[test]
    fn daw_out_is_named_by_the_user_else_by_where_it_goes() {
        let d = derive(&live(), &names());
        let play = labels(&d, PortSide::Playback);
        assert_eq!(play.len(), 64);
        assert_eq!(play[0], "DAW Out 1–2 · G32 Daw L");
        assert_eq!(play[2], "DAW Out 3 · Click");
        assert_eq!(play[3], "DAW Out 4");
        assert_eq!(play[25], "DAW Out 26 · → Mix 4 In 22");
        let ch0 = &d.side(PortSide::Playback).unwrap().channels[0];
        assert_eq!(ch0.feeds, ["DIGI_OUT0:1", "AFX_IN0:1"]);
    }

    #[test]
    fn a_routing_change_renames_the_channel() {
        let mut snap = live();
        // DAW IN 5 ← LINE IN 1 instead of ADAT IN 1.
        let x = snap
            .routes
            .iter_mut()
            .find(|x| x.output == ChannelRef::new("COM_REC0", 4))
            .unwrap();
        x.source = Some(ChannelRef::new("LINE_IN0", 0));
        let cap = labels(&derive(&snap, &names()), PortSide::Capture);
        assert_eq!(cap[4], "DAW In 5 · Line In 1");
        // A link turned on pairs the ADAT channels even without names.
        let mut snap = live();
        for (slot, ch) in [(4, 0), (5, 1)] {
            snap.routes
                .iter_mut()
                .find(|x| x.output == ChannelRef::new("COM_REC0", slot))
                .unwrap()
                .source = Some(ChannelRef::new("ADAT_IN0", ch));
        }
        snap.params
            .iter_mut()
            .find(|p| p.path == "link/adat/1")
            .unwrap()
            .value = ParamValue::Toggle(true);
        let d = derive(&snap, &names());
        let cap = labels(&d, PortSide::Capture);
        assert_eq!(cap[4], "DAW In 5–6 · Evo DI 1–2 L");
    }

    #[test]
    fn vendor_names_count_across_banks() {
        assert_eq!(vendor_name("DANTE_IN1", 22), "Dante In 55");
        assert_eq!(vendor_name("COM_PLAY1", 0), "DAW Out 33");
        assert_eq!(vendor_name("MIXER_OUT3", 1), "Mix 4 R");
        assert_eq!(vendor_name("MIXER_IN3", 21), "Mix 4 In 22");
        assert_eq!(vendor_name("SPDIF_IN0", 0), "S/PDIF L");
    }
}
