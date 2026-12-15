//! The Apollo's derived port names.
//!
//! What a host-node channel carries comes from two places that should
//! agree:
//!
//! - the kernel's channel map, `/proc/asound/card<N>/io_map` (open-apollo's
//!   `ua_apollo` driver): `record:` / `play:` sections, `ch  N  slot S
//!   0xCODE  NAME`. This is what the driver actually streams on ALSA
//!   channel `N`, so **it wins**: the channel's name is its `io_map` name.
//! - the mixer daemon's matrix (`/inputroutes`, `DAW_IN` here) says which
//!   input strip (`IN.<IOType>` channel `k`) feeds it; that strip's name
//!   is added when the user renamed it (`In 1 · MIC/LINE/HIZ 1 · Guitar
//!   DI`), and its `Stereo` flag pairs it.
//!
//! When the two disagree (a matrix entry the driver's fixed layout does
//! not follow), the label still says what the kernel streams; the
//! matrix only contributes a user's strip name and the stereo flag.
//!
//! The card is found by model: the `io_map` whose `model` line names the
//! daemon's `device/model` (`Apollo x16D`), and its ALSA id
//! (`/proc/asound/card<N>/id`: `x16D`, `X`) is what the `PipeWire`
//! nodes carry. Card numbers move across reboots and hot-plug; the id
//! and model do not.

use std::path::{Path, PathBuf};

use patchbay::device::{ChannelRef, DeviceSnapshot, ParamKind, ParamValue};
use patchbay::naming::{Carried, ChannelSpec, Link, NamingInput, PortNamer, Side, build_side};
use patchbay::proto::{DerivedNames, PairBasis, PortSide};

use super::routes::{DAW_IN, DAW_OUT, IN_PREFIX};

/// One side of an `io_map`: ALSA channel → name.
pub type IoSide = Vec<(u32, String)>;

/// A parsed `/proc/asound/card<N>/io_map`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IoMap {
    /// `Apollo x16D` (the `model` line, without the device type).
    pub model: String,
    /// `record:` channels (captured by the computer).
    pub record: IoSide,
    /// `play:` channels.
    pub play: IoSide,
}

/// Parse an `io_map`. Only the `record:`/`playback:` channel tables are
/// read; the `… descriptor:` slot tables after them are not channels.
#[must_use]
pub fn parse_io_map(text: &str) -> IoMap {
    let mut map = IoMap::default();
    let mut section: Option<PortSide> = None;
    for line in text.lines() {
        let t = line.trim();
        if let Some(model) = t.strip_prefix("model") {
            let model = model.trim();
            model
                .split(" (")
                .next()
                .unwrap_or(model)
                .trim()
                .clone_into(&mut map.model);
            continue;
        }
        if t.starts_with("record:") {
            section = Some(PortSide::Capture);
            continue;
        }
        if t.starts_with("playback:") || t.starts_with("play:") {
            section = Some(PortSide::Playback);
            continue;
        }
        if t.contains("descriptor") {
            section = None;
            continue;
        }
        // `ch  0  slot  0  0x0d01  DANTE 1`
        let Some(rest) = t.strip_prefix("ch") else {
            continue;
        };
        let mut words = rest.split_whitespace();
        let Some(ch) = words.next().and_then(|w| w.parse::<u32>().ok()) else {
            continue;
        };
        // slot, its number, the code: then the name.
        let name: Vec<&str> = words.skip(3).collect();
        if name.is_empty() {
            continue;
        }
        let entry = (ch, name.join(" "));
        match section {
            Some(PortSide::Capture) => map.record.push(entry),
            Some(PortSide::Playback) => map.play.push(entry),
            None => {}
        }
    }
    map
}

/// `/proc/asound`, or `$PATCHBAY_PROC_ASOUND` (tests).
fn asound_root() -> PathBuf {
    std::env::var_os("PATCHBAY_PROC_ASOUND")
        .map_or_else(|| PathBuf::from("/proc/asound"), PathBuf::from)
}

/// The ALSA card whose `io_map` names `model`: its id and the map.
#[must_use]
pub fn find_card(root: &Path, model: &str) -> Option<(String, IoMap)> {
    let mut cards: Vec<PathBuf> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("card"))
        })
        .collect();
    cards.sort();
    cards.into_iter().find_map(|dir| {
        let map = parse_io_map(&std::fs::read_to_string(dir.join("io_map")).ok()?);
        if !map.model.eq_ignore_ascii_case(model.trim()) {
            return None;
        }
        let id = std::fs::read_to_string(dir.join("id")).ok()?;
        Some((id.trim().to_owned(), map))
    })
}

/// Lowercase letters and digits only: `S/PDIF` → `spdif`.
fn norm(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// One input strip, as the daemon describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Strip {
    /// 1-based strip number.
    n: u32,
    name: String,
    /// Normalized class (`miclinehiz`, `dante`, `spdif`, `aesebu`, …).
    class: String,
    stereo: bool,
}

/// The strip's class from its `io_type`: an analog strip's is a choice
/// (`Line`/`Mic`/`Dante` on a Twin's preamp), any other strip's a text
/// (`ADAT`, `S/PDIF`, `Virtual`, `TalkbackMic`).
fn strip_class(snapshot: &DeviceSnapshot, n: u32) -> String {
    let Some(p) = snapshot.param(&format!("input/{n}/io_type")) else {
        return String::new();
    };
    match (&p.value, &p.kind) {
        (ParamValue::Enum(i), ParamKind::Enum { options }) => {
            let chosen = usize::try_from(*i)
                .ok()
                .and_then(|i| options.get(i))
                .map(|o| norm(o))
                .unwrap_or_default();
            if chosen == "dante" {
                chosen
            } else {
                "miclinehiz".to_owned()
            }
        }
        (ParamValue::Text(t), _) => norm(t),
        _ => String::new(),
    }
}

fn strips(snapshot: &DeviceSnapshot) -> Vec<Strip> {
    (1_u32..)
        .map_while(|n| {
            let name = snapshot.param(&format!("input/{n}/name"))?;
            let name = match &name.value {
                ParamValue::Text(t) => t.clone(),
                _ => String::new(),
            };
            let stereo = matches!(
                snapshot
                    .param(&format!("input/{n}/stereo"))
                    .map(|p| &p.value),
                Some(ParamValue::Toggle(true))
            );
            Some(Strip {
                n,
                name,
                class: strip_class(snapshot, n),
                stereo,
            })
        })
        .collect()
}

/// Whether a strip name is the daemon's default (`ANALOG 1`, `DANTE 3`,
/// `S/PDIF L`, `VIRTUAL 2`, `TALKBACK`) rather than one the user gave.
fn is_default_strip_name(name: &str) -> bool {
    const DEFAULTS: [&str; 13] = [
        "ANALOG", "DANTE", "ADAT", "S/PDIF", "SPDIF", "VIRTUAL", "AES/EBU", "TALKBACK", "N/A",
        "MIC", "LINE", "HI-Z", "AUX",
    ];
    let n = name.trim();
    n.is_empty() || (n == n.to_ascii_uppercase() && DEFAULTS.iter().any(|d| n.starts_with(d)))
}

/// The `k`-th strip (0-based) of matrix source type `io_type`, and its
/// index within that type.
fn strip_for<'a>(strips: &'a [Strip], io_type: &str, k: u16) -> Option<(&'a Strip, usize)> {
    let t = norm(io_type);
    if t.is_empty() {
        return None;
    }
    let k = usize::from(k);
    strips
        .iter()
        .filter(|s| !s.class.is_empty() && (s.class.starts_with(&t) || t.starts_with(&s.class)))
        .nth(k)
        .map(|s| (s, k))
}

/// The matrix source feeding DAW input channel `ch`.
fn daw_in_source(snapshot: &DeviceSnapshot, ch: u32) -> Option<&ChannelRef> {
    snapshot
        .routes
        .iter()
        .find(|x| x.output.group == DAW_IN && u32::from(x.output.channel) == ch)
        .and_then(|x| x.source.as_ref())
}

fn capture(snapshot: &DeviceSnapshot, io: &IoMap) -> Vec<ChannelSpec> {
    let strips = strips(snapshot);
    io.record
        .iter()
        .map(|(ch, kernel)| {
            let src = daw_in_source(snapshot, *ch);
            let strip =
                src.and_then(|s| strip_for(&strips, s.group.strip_prefix(IN_PREFIX)?, s.channel));
            let mut name = kernel.clone();
            let mut link = None;
            if let Some((strip, k)) = strip {
                if !is_default_strip_name(&strip.name) {
                    name = format!("{kernel}{}{}", patchbay::naming::SEP, strip.name.trim());
                }
                if strip.stereo {
                    link = Some(Link {
                        key: format!("{}/{}", strip.class, k / 2),
                        side: if k.is_multiple_of(2) {
                            Side::Left
                        } else {
                            Side::Right
                        },
                        basis: PairBasis::Device,
                    });
                }
            }
            ChannelSpec {
                channel: *ch,
                carries: Some(Carried {
                    link,
                    map_name: kernel.clone(),
                    ..Carried::new(
                        name,
                        src.map_or_else(|| kernel.clone(), ToString::to_string),
                    )
                }),
            }
        })
        .collect()
}

fn playback(snapshot: &DeviceSnapshot, io: &IoMap) -> Vec<ChannelSpec> {
    io.play
        .iter()
        .map(|(ch, kernel)| {
            let feeds = snapshot
                .routes
                .iter()
                .filter(|x| {
                    x.source
                        .as_ref()
                        .is_some_and(|s| s.group == DAW_OUT && u32::from(s.channel) == *ch)
                })
                .map(|x| x.output.to_string())
                .collect();
            ChannelSpec {
                channel: *ch,
                carries: Some(Carried {
                    feeds,
                    map_name: kernel.clone(),
                    ..Carried::new(
                        kernel.clone(),
                        format!("{DAW_OUT}:{}", ch.saturating_add(1)),
                    )
                }),
            }
        })
        .collect()
}

/// The Apollo's derived names from its daemon state and its card's
/// `io_map`.
#[must_use]
pub fn derive(snapshot: &DeviceSnapshot, card: &str, io: &IoMap) -> DerivedNames {
    DerivedNames {
        card: card.to_owned(),
        sides: vec![
            build_side(PortSide::Capture, "In", capture(snapshot, io)),
            build_side(PortSide::Playback, "Out", playback(snapshot, io)),
        ],
    }
}

/// The Apollo family's [`PortNamer`].
#[derive(Debug, Default)]
pub struct ApolloNamer;

impl PortNamer for ApolloNamer {
    fn derive(
        &self,
        input: NamingInput,
    ) -> patchbay::device::BoxFuture<'_, Result<DerivedNames, String>> {
        Box::pin(async move {
            let model = match input.snapshot.param("device/model").map(|p| &p.value) {
                Some(ParamValue::Text(m)) if !m.is_empty() => m.clone(),
                _ => input.snapshot.info.model.clone(),
            };
            let root = asound_root();
            let found = tokio::task::spawn_blocking({
                let model = model.clone();
                move || find_card(&root, &model)
            })
            .await
            .map_err(|e| e.to_string())?;
            let (card, io) =
                found.ok_or_else(|| format!("no ALSA card with an io_map for {model}"))?;
            Ok(derive(&input.snapshot, &card, &io))
        })
    }

    fn relevant(&self, path: &str) -> bool {
        path.starts_with("device/")
            || (path.starts_with("input/")
                && ["/name", "/stereo", "/io_type", "/active"]
                    .iter()
                    .any(|s| path.ends_with(s)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use patchbay::device::{Crosspoint, DeviceId, DeviceInfo, Param, Transport};

    const X16D: &str = include_str!("../../tests/fixtures/io_map_x16d.txt");
    const TWIN_X: &str = include_str!("../../tests/fixtures/io_map_twin_x.txt");

    fn param(path: String, kind: ParamKind, value: ParamValue) -> Param {
        Param {
            path,
            label: String::new(),
            kind,
            value,
            writable: true,
            disruptive: false,
        }
    }

    /// A unit with input strips `(name, io_type, stereo)` (an `io_type` of
    /// `@<i>` is an analog strip's choice `i` of Line/Mic/Dante) and its
    /// DAW_IN matrix `(IOType, channel)`.
    fn unit(strips: &[(&str, &str, bool)], daw_in: &[(&str, u16)]) -> DeviceSnapshot {
        let mut params = Vec::new();
        for (n, (name, io, stereo)) in (1_u32..).zip(strips) {
            params.push(param(
                format!("input/{n}/name"),
                ParamKind::Text,
                ParamValue::Text((*name).into()),
            ));
            let (kind, value) = io.strip_prefix('@').map_or_else(
                || (ParamKind::Text, ParamValue::Text((*io).into())),
                |i| {
                    (
                        ParamKind::Enum {
                            options: vec!["Line".into(), "Mic".into(), "Dante".into()],
                        },
                        ParamValue::Enum(i.parse().unwrap()),
                    )
                },
            );
            params.push(param(format!("input/{n}/io_type"), kind, value));
            params.push(param(
                format!("input/{n}/stereo"),
                ParamKind::Toggle,
                ParamValue::Toggle(*stereo),
            ));
        }
        DeviceSnapshot {
            info: DeviceInfo {
                id: DeviceId::from_parts("uaudio", "apollo", "x"),
                vendor: "Universal Audio".into(),
                model: "Apollo".into(),
                serial: None,
                firmware: None,
                transport: Transport::Other {
                    description: String::new(),
                },
                online: true,
            },
            inputs: Vec::new(),
            outputs: Vec::new(),
            routes: (0_u16..)
                .zip(daw_in)
                .map(|(k, (t, c))| Crosspoint {
                    output: ChannelRef::new(DAW_IN, k),
                    source: Some(ChannelRef::new(format!("IN.{t}"), *c)),
                })
                .collect(),
            params,
        }
    }

    /// The live Twin X (2026-12-14): strips and matrix as its daemon
    /// reports them.
    fn twin_x(analog1: &str) -> DeviceSnapshot {
        let mut strips = vec![(analog1, "@1", false), ("ANALOG 2", "@0", false)];
        strips.extend((1..=8).map(|_| ("ADAT", "ADAT", false)));
        strips.extend([("S/PDIF L", "S/PDIF", true), ("S/PDIF R", "S/PDIF", true)]);
        strips.extend((1..=8).map(|_| ("VIRTUAL", "Virtual", false)));
        strips.extend([("TALKBACK", "TalkbackMic", false), ("N/A 1", "", false)]);
        let daw_in = [
            ("MicLineHiZ", 0),
            ("MicLineHiZ", 1),
            ("CtrlRoom", 0),
            ("CtrlRoom", 1),
            ("Virtual", 0),
            ("Virtual", 1),
            ("Virtual", 2),
            ("Virtual", 3),
            ("SPDIF", 0),
            ("SPDIF", 1),
            ("Aux", 0),
            ("Aux", 1),
            ("Aux", 2),
            ("Aux", 3),
            ("Talkback", 0),
            ("Talkback", 1),
        ];
        unit(&strips, &daw_in)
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
    fn io_map_parses_record_and_play_not_the_descriptors() {
        let x = parse_io_map(X16D);
        assert_eq!(x.model, "Apollo x16D");
        assert_eq!(x.record.len(), 34);
        assert_eq!(x.play.len(), 36);
        assert_eq!(x.record[16], (16, "AES/EBU L".to_owned()));
        assert_eq!(x.play[35], (35, "CUE4 R".to_owned()));
        let t = parse_io_map(TWIN_X);
        assert_eq!(t.model, "Apollo Twin X");
        assert_eq!(t.record.len(), 16);
        assert_eq!(t.record[0], (0, "MIC/LINE/HIZ 1".to_owned()));
        assert_eq!(t.play.len(), 10);
    }

    #[test]
    fn twin_x_capture_and_playback() {
        let d = derive(&twin_x("ANALOG 1"), "X", &parse_io_map(TWIN_X));
        assert_eq!(d.card, "X");
        assert_eq!(
            labels(&d, PortSide::Capture),
            [
                "In 1 · MIC/LINE/HIZ 1",
                "In 2 · MIC/LINE/HIZ 2",
                "In 3–4 · MON L",
                "In 3–4 · MON R",
                "In 5 · VIRTUAL 1",
                "In 6 · VIRTUAL 2",
                "In 7 · VIRTUAL 3",
                "In 8 · VIRTUAL 4",
                "In 9–10 · S/PDIF L",
                "In 9–10 · S/PDIF R",
                "In 11–12 · AUX1 L",
                "In 11–12 · AUX1 R",
                "In 13–14 · AUX2 L",
                "In 13–14 · AUX2 R",
                "In 15 · TALKBACK 1",
                "In 16 · TALKBACK 2",
            ]
        );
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
                ("In 3–4 · MON (L/R)".to_owned(), PairBasis::Map),
                ("In 9–10 · S/PDIF (L/R)".to_owned(), PairBasis::Device),
                ("In 11–12 · AUX1 (L/R)".to_owned(), PairBasis::Map),
                ("In 13–14 · AUX2 (L/R)".to_owned(), PairBasis::Map),
            ]
        );
        assert_eq!(
            labels(&d, PortSide::Playback)[..4],
            [
                "Out 1–2 · MON L",
                "Out 1–2 · MON R",
                "Out 3–4 · CUE2 L",
                "Out 3–4 · CUE2 R"
            ]
        );
    }

    #[test]
    fn a_renamed_strip_joins_the_label_and_a_rename_follows() {
        let d = derive(&twin_x("Guitar 1 DI"), "X", &parse_io_map(TWIN_X));
        assert_eq!(
            labels(&d, PortSide::Capture)[0],
            "In 1 · MIC/LINE/HIZ 1 · Guitar 1 DI"
        );
        // Linking ANALOG 1+2 as a stereo strip pairs In 1–2.
        let mut snap = twin_x("Keys L");
        for n in [1, 2] {
            snap.params
                .iter_mut()
                .find(|p| p.path == format!("input/{n}/stereo"))
                .unwrap()
                .value = ParamValue::Toggle(true);
        }
        snap.params
            .iter_mut()
            .find(|p| p.path == "input/2/name")
            .unwrap()
            .value = ParamValue::Text("Keys R".into());
        let d = derive(&snap, "X", &parse_io_map(TWIN_X));
        let cap = d.side(PortSide::Capture).unwrap();
        assert_eq!(
            cap.pairs.first().map(|p| (p.label.as_str(), p.basis)),
            Some(("In 1–2 · MIC/LINE/HIZ 1–2 · Keys (L/R)", PairBasis::Device))
        );
    }

    #[test]
    fn x16d_dante_aes_and_monitor() {
        let mut strips: Vec<(&str, &str, bool)> =
            (1..=16).map(|_| ("DANTE", "Dante", false)).collect();
        strips.extend([
            ("AES/EBU 1", "AES/EBU", true),
            ("AES/EBU 2", "AES/EBU", true),
        ]);
        strips.extend((1..=8).map(|_| ("VIRTUAL", "Virtual", false)));
        let mut daw_in: Vec<(&str, u16)> = (0..16).map(|c| ("Dante", c)).collect();
        daw_in.extend([("AES", 0), ("AES", 1)]);
        daw_in.extend((0..8).map(|c| ("Virtual", c)));
        daw_in.extend([("CtrlRoom", 0), ("CtrlRoom", 1)]);
        daw_in.extend((0..4).map(|c| ("Aux", c)));
        daw_in.extend([("Talkback", 0), ("Talkback", 1)]);
        let d = derive(&unit(&strips, &daw_in), "x16D", &parse_io_map(X16D));
        let cap = labels(&d, PortSide::Capture);
        assert_eq!(cap.len(), 34);
        assert_eq!(cap[0], "In 1 · DANTE 1");
        assert_eq!(cap[16], "In 17–18 · AES/EBU L");
        assert_eq!(cap[18], "In 19 · VIRTUAL 1");
        assert_eq!(cap[26], "In 27–28 · MON L");
        assert_eq!(cap[33], "In 34 · TALKBACK 2");
        let play = labels(&d, PortSide::Playback);
        assert_eq!(play.len(), 36);
        assert_eq!(play[0], "Out 1–2 · MON L");
        assert_eq!(play[2], "Out 3 · DANTE 1");
        assert_eq!(play[35], "Out 35–36 · CUE4 R");
    }

    #[test]
    fn the_card_is_found_by_model_wherever_it_is_numbered() {
        let root = std::env::temp_dir().join(format!("patchbay-asound-{}", std::process::id()));
        for (n, id, map) in [(3, "x16D", X16D), (11, "X", TWIN_X)] {
            let dir = root.join(format!("card{n}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("id"), format!("{id}\n")).unwrap();
            std::fs::write(dir.join("io_map"), map).unwrap();
        }
        assert_eq!(
            find_card(&root, "Apollo Twin X").map(|(id, _)| id),
            Some("X".into())
        );
        assert_eq!(
            find_card(&root, "Apollo x16D").map(|(id, _)| id),
            Some("x16D".into())
        );
        assert!(find_card(&root, "Apollo x4").is_none());
        drop(std::fs::remove_dir_all(&root));
    }
}
