//! Where everything on the Flow view goes: graph in, cards and wires
//! out. Pure, so what is drawn is tested without a window.
//!
//! Columns are the stages of the studio, left to right. A card is one
//! unit of one device (a bank of inputs, a mixer, an app); closed it is
//! one header, and its wires run as one, as thick as they are many. A
//! selection opens just the channels on its path.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::proto::{FlowEdge, FlowGraph, FlowStage, Trace};

pub const CARD_W: f64 = 212.0;
pub const HEADER_H: f64 = 38.0;
pub const ROW_H: f64 = 22.0;
const COL_GAP: f64 = 84.0;
const CARD_GAP: f64 = 12.0;
const MARGIN: f64 = 20.0;
const HEAD_H: f64 = 34.0;
/// Path rows a closed card shows before "+ n more".
const PATH_ROWS: usize = 12;

/// The card key of a source.
pub fn source_key(name: &str) -> String {
    format!("source/{}", name.to_lowercase())
}

/// One line of a card: the channel coming in on its left, the one going
/// out on its right. `joined` = the same channel on both sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    pub left: Option<u32>,
    pub right: Option<u32>,
    pub joined: bool,
}

/// A source's member line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberRow {
    pub role: String,
    pub id: String,
    /// `None` = not in the rig right now.
    pub point: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    /// Index into the graph's sources, and its members.
    Source(u32, Vec<MemberRow>),
    Unit {
        rows: Vec<Row>,
        /// Lines not shown.
        hidden: usize,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub key: String,
    pub title: String,
    pub sub: String,
    pub x: f64,
    pub y: f64,
    pub h: f64,
    pub open: bool,
    /// On the selected path, or nothing is selected.
    pub lit: bool,
    /// Broken connections arriving here.
    pub faults: usize,
    pub body: Body,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WireState {
    Live,
    Stopped,
    Broken,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wire {
    pub key: String,
    pub d: String,
    pub state: WireState,
    pub width: f64,
    pub lit: bool,
    /// The one source everything in it carries.
    pub source: Option<u32>,
    /// For the tooltip: how many channels, and why it stops.
    pub note: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Layout {
    /// Title and x of each column in use.
    pub columns: Vec<(&'static str, f64)>,
    pub cards: Vec<Card>,
    pub wires: Vec<Wire>,
    pub width: f64,
    pub height: f64,
}

/// What the picture depends on besides the graph.
pub struct Look<'a> {
    /// Cards the user opened.
    pub open: &'a BTreeSet<String>,
    /// The selected path.
    pub path: Option<&'a Trace>,
    /// The source selected, by index: its card is lit.
    pub source: Option<u32>,
    /// Leave out what isn't on the path.
    pub only_path: bool,
    /// Point → the sources it carries.
    pub carried: &'a BTreeMap<u32, Vec<u32>>,
}

/// One unit of one device, before it has a place.
struct Unit {
    key: String,
    title: String,
    sub: String,
    stage: FlowStage,
    through: bool,
    /// `(number, point)` on each side, by number.
    ins: BTreeMap<(u32, u32), u32>,
    outs: BTreeMap<(u32, u32), u32>,
}

fn index(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The graph's groups as units, in stage order then graph order.
fn units(graph: &FlowGraph) -> Vec<Unit> {
    let mut units: Vec<Unit> = Vec::new();
    let mut at: HashMap<(u32, FlowStage, &str), usize> = HashMap::new();
    for (p, point) in (0_u32..).zip(&graph.points) {
        let (Some(group), Some(device)) = (graph.group_of(p), graph.device_of(p)) else {
            continue;
        };
        let slot = *at
            .entry((group.device, group.stage, group.unit.as_str()))
            .or_insert_with(|| {
                units.push(Unit {
                    key: format!("{}/{}/{}", device.id, group.stage.label(), group.unit),
                    // A lone node is called by its label, not `node.name`.
                    title: if group.id.contains('#') && device.id == "host" {
                        group.name.clone()
                    } else {
                        group.unit.clone()
                    },
                    sub: device.name.clone(),
                    stage: group.stage,
                    through: group.through,
                    ins: BTreeMap::new(),
                    outs: BTreeMap::new(),
                });
                units.len().saturating_sub(1)
            });
        let number = point.channel.saturating_add(group.offset);
        // The driver's port and the interface's channel are the same
        // line; the group index keeps two of a kind apart.
        if let Some(u) = units.get_mut(slot) {
            let side = if group.out { &mut u.outs } else { &mut u.ins };
            side.insert((number, point.group), p);
        }
    }
    units.sort_by_key(|u| u.stage);
    units
}

/// A unit's lines: one per channel when it passes them through, else
/// what goes in beside what comes out.
fn rows(unit: &Unit) -> Vec<Row> {
    if !unit.through {
        let n = unit.ins.len().max(unit.outs.len());
        let (mut ins, mut outs) = (unit.ins.values(), unit.outs.values());
        return (0..n)
            .map(|_| Row {
                left: ins.next().copied(),
                right: outs.next().copied(),
                joined: false,
            })
            .collect();
    }
    let first = |side: &BTreeMap<(u32, u32), u32>, n: u32| {
        side.range((n, 0)..=(n, u32::MAX)).next().map(|(_, p)| *p)
    };
    let numbers: BTreeSet<u32> = unit
        .ins
        .keys()
        .chain(unit.outs.keys())
        .map(|(n, _)| *n)
        .collect();
    numbers
        .into_iter()
        .map(|n| Row {
            left: first(&unit.ins, n),
            right: first(&unit.outs, n),
            joined: true,
        })
        .collect()
}

fn on_path(path: Option<&Trace>, p: Option<u32>) -> bool {
    path.zip(p).is_some_and(|(t, p)| t.contains(p))
}

/// Which lines of a card show: all when open, the path's when closed.
fn shown(all: Vec<Row>, open: bool, path: Option<&Trace>) -> (Vec<Row>, usize) {
    let total = all.len();
    if open {
        return (all, 0);
    }
    let mut rows: Vec<Row> = all
        .into_iter()
        .filter_map(|r| {
            let row = Row {
                left: r.left.filter(|p| on_path(path, Some(*p))),
                right: r.right.filter(|p| on_path(path, Some(*p))),
                joined: r.joined,
            };
            (row.left.is_some() || row.right.is_some()).then_some(if r.joined { r } else { row })
        })
        .collect();
    rows.truncate(PATH_ROWS);
    let hidden = total.saturating_sub(rows.len());
    (rows, hidden)
}

/// Where a point's wires end: its line when it shows, else its card's
/// header. `(card, y)`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Anchor {
    card: usize,
    y: f64,
}

/// One bundle of wires as it fills.
struct Bundle {
    from: (f64, f64),
    to: (f64, f64),
    lit: bool,
    count: u32,
    state: WireState,
    why: String,
    source: Option<Option<u32>>,
}

fn state_of(e: &FlowEdge) -> WireState {
    match (e.stopped.is_empty(), e.broken) {
        (_, true) => WireState::Broken,
        (false, false) => WireState::Stopped,
        (true, false) => WireState::Live,
    }
}

fn curve((x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
    // Forward wires ease across the gap; one that goes back (a loop out
    // through Dante and in again) swings wide enough to be seen.
    let pull = ((x2 - x1) / 2.0).clamp(48.0, 160.0);
    format!(
        "M {x1:.1} {y1:.1} C {:.1} {y1:.1}, {:.1} {y2:.1}, {x2:.1} {y2:.1}",
        x1 + pull,
        x2 - pull
    )
}

fn rows_height(n: usize) -> f64 {
    f64::from(index(n)) * ROW_H
}

/// Place every card: columns in stage order, empty ones left out.
struct Placer {
    layout: Layout,
    x: f64,
    anchors: HashMap<u32, Anchor>,
}

impl Placer {
    /// Add `cards` as one column; nothing when there are none. Returns
    /// the index of its first card.
    fn column(&mut self, title: &'static str, mut cards: Vec<Card>) -> usize {
        let first = self.layout.cards.len();
        if cards.is_empty() {
            return first;
        }
        let mut y = HEAD_H + MARGIN;
        for c in &mut cards {
            c.x = self.x;
            c.y = y;
            y += c.h + CARD_GAP;
        }
        self.layout.columns.push((title, self.x));
        self.layout.height = self.layout.height.max(y + MARGIN);
        self.x += CARD_W + COL_GAP;
        self.layout.width = self.x - COL_GAP + MARGIN;
        self.layout.cards.append(&mut cards);
        first
    }
}

fn source_cards(graph: &FlowGraph, look: &Look<'_>) -> Vec<Card> {
    (0_u32..)
        .zip(&graph.sources)
        .map(|(i, s)| {
            let members: Vec<MemberRow> = s
                .members
                .iter()
                .map(|m| MemberRow {
                    role: m.role.clone(),
                    id: m.point.clone(),
                    point: graph.index_of(&m.point),
                })
                .collect();
            let lit = look.path.is_none()
                || look.source == Some(i)
                || (look.source.is_none() && members.iter().any(|m| on_path(look.path, m.point)));
            Card {
                key: source_key(&s.name),
                title: s.name.clone(),
                sub: String::new(),
                x: 0.0,
                y: 0.0,
                h: HEADER_H + rows_height(members.len()),
                open: true,
                lit,
                faults: 0,
                body: Body::Source(i, members),
            }
        })
        .filter(|c| c.lit || !look.only_path)
        .collect()
}

/// The whole picture.
pub fn layout(graph: &FlowGraph, look: &Look<'_>) -> Layout {
    let mut faults: HashMap<u32, usize> = HashMap::new();
    for e in graph.edges.iter().filter(|e| e.broken) {
        let n = faults.entry(e.to).or_default();
        *n = n.saturating_add(1);
    }
    let mut placer = Placer {
        layout: Layout::default(),
        x: MARGIN,
        anchors: HashMap::new(),
    };
    placer.column("Sources", source_cards(graph, look));
    let source_count = placer.layout.cards.len();

    let mut all = units(graph);
    for stage in FlowStage::ALL {
        let of_stage: Vec<Unit> = all.extract_if(.., |u| u.stage == stage).collect();
        let mut cards = Vec::new();
        let mut kept = Vec::new();
        for unit in of_stage {
            let points = || unit.ins.values().chain(unit.outs.values()).copied();
            let lit = look.path.is_none() || points().any(|p| on_path(look.path, Some(p)));
            if !lit && look.only_path {
                continue;
            }
            // Path-only shows the path: an opened card would bring the
            // rest of its channels back.
            let open = look.open.contains(&unit.key) && !(look.only_path && look.path.is_some());
            let (rows, hidden) = shown(rows(&unit), open, look.path);
            let extra = usize::from(hidden > 0 && !rows.is_empty());
            cards.push(Card {
                key: unit.key.clone(),
                title: unit.title.clone(),
                sub: unit.sub.clone(),
                x: 0.0,
                y: 0.0,
                h: HEADER_H + rows_height(rows.len().saturating_add(extra)),
                open,
                lit,
                faults: points().filter_map(|p| faults.get(&p)).sum(),
                body: Body::Unit { rows, hidden },
            });
            kept.push(unit);
        }
        let first = placer.column(stage.label(), cards);
        for (i, unit) in kept.iter().enumerate() {
            let at = first.saturating_add(i);
            let Some(card) = placer.layout.cards.get(at) else {
                continue;
            };
            let header = Anchor {
                card: at,
                y: card.y + HEADER_H / 2.0,
            };
            for p in unit.ins.values().chain(unit.outs.values()) {
                placer.anchors.insert(*p, header);
            }
            let Body::Unit { rows, .. } = &card.body else {
                continue;
            };
            for (n, row) in rows.iter().enumerate() {
                let line = Anchor {
                    card: at,
                    y: card.y + HEADER_H + rows_height(n) + ROW_H / 2.0,
                };
                for p in [row.left, row.right].into_iter().flatten() {
                    placer.anchors.insert(p, line);
                }
            }
        }
    }
    let Placer {
        mut layout,
        anchors,
        ..
    } = placer;
    layout.wires = wires(graph, look, &layout.cards, &anchors);
    layout.wires.extend(source_wires(
        graph,
        look,
        &layout.cards,
        source_count,
        &anchors,
    ));
    // Lit wires last, so they are drawn over the dimmed ones.
    layout.wires.sort_by_key(|w| (w.lit, w.state));
    layout
}

fn wires(
    graph: &FlowGraph,
    look: &Look<'_>,
    cards: &[Card],
    anchors: &HashMap<u32, Anchor>,
) -> Vec<Wire> {
    let mut bundles: BTreeMap<String, Bundle> = BTreeMap::new();
    for (i, e) in (0_u32..).zip(&graph.edges) {
        let (Some(from), Some(to)) = (anchors.get(&e.from), anchors.get(&e.to)) else {
            continue;
        };
        // Inside one card: the card itself says it.
        if from.card == to.card {
            continue;
        }
        let (Some(a), Some(z)) = (cards.get(from.card), cards.get(to.card)) else {
            continue;
        };
        let lit = look.path.is_none_or(|t| t.edges.contains(&i));
        let state = state_of(e);
        let back = z.x <= a.x;
        // Loops back across the picture would bury it; they show once
        // they are what is being followed, or wrong.
        if (look.path.is_none() || !lit) && back && state != WireState::Broken {
            continue;
        }
        if !lit && look.only_path {
            continue;
        }
        let start = (a.x + CARD_W, from.y);
        let end = (z.x, to.y);
        let source = match look.carried.get(&e.from).map(Vec::as_slice) {
            Some([one]) if state == WireState::Live => Some(*one),
            _ => None,
        };
        let key = format!(
            "{}:{:.0}>{}:{:.0}:{lit}:{state:?}",
            a.key, from.y, z.key, to.y
        );
        bundles
            .entry(key)
            .and_modify(|b| {
                b.count = b.count.saturating_add(1);
                if b.source != Some(source) {
                    b.source = Some(None);
                }
                if b.why != e.stopped && !b.why.ends_with('…') {
                    b.why.push('…');
                }
            })
            .or_insert_with(|| Bundle {
                from: start,
                to: end,
                lit,
                count: 1,
                state,
                why: e.stopped.clone(),
                source: Some(source),
            });
    }
    bundles
        .into_iter()
        .map(|(key, b)| Wire {
            key,
            d: curve(b.from, b.to),
            state: b.state,
            width: width(b.count),
            lit: b.lit,
            source: b.source.flatten(),
            note: note(b.count, &b.why),
        })
        .collect()
}

/// Thicker for more channels, slowly: 64 is not 64 times one.
fn width(count: u32) -> f64 {
    (1.5 + f64::from(count).log2() * 0.75).min(6.0)
}

fn note(count: u32, why: &str) -> String {
    let channels = if count == 1 {
        "1 channel".to_owned()
    } else {
        format!("{count} channels")
    };
    if why.is_empty() {
        channels
    } else {
        format!("{channels}: {why}")
    }
}

/// From a source's members to their channels.
fn source_wires(
    graph: &FlowGraph,
    look: &Look<'_>,
    cards: &[Card],
    sources: usize,
    anchors: &HashMap<u32, Anchor>,
) -> Vec<Wire> {
    let mut out = Vec::new();
    for card in cards.iter().take(sources) {
        let Body::Source(i, members) = &card.body else {
            continue;
        };
        for (n, m) in members.iter().enumerate() {
            let Some(to) = m.point.and_then(|p| anchors.get(&p)) else {
                continue;
            };
            let Some(z) = cards.get(to.card) else {
                continue;
            };
            let y = card.y + HEADER_H + rows_height(n) + ROW_H / 2.0;
            let lit = card.lit && (look.path.is_none() || on_path(look.path, m.point));
            if !lit && look.only_path {
                continue;
            }
            out.push(Wire {
                key: format!("{}#{n}", card.key),
                d: curve((card.x + CARD_W, y), (z.x, to.y)),
                state: WireState::Live,
                width: 1.5,
                lit,
                source: Some(*i),
                note: m.point.map(|p| graph.place(p)).unwrap_or_default(),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        Direction, FlowDevice, FlowEdgeKind, FlowGroup, FlowIndex, FlowPoint, SignalSource,
        SourceMember, carried_sources, trace,
    };

    /// Eight inputs; 1-3 patched to outputs 1-3, input 4 to output 4
    /// broken.
    fn rig() -> FlowGraph {
        let group = |id: &str, stage, out| FlowGroup {
            device: 0,
            id: id.into(),
            name: id.into(),
            unit: id.into(),
            stage,
            out,
            through: false,
            offset: 0,
        };
        let point = |g: u32, id: &str, n: u32| FlowPoint {
            id: format!("d/{id}:{n}"),
            group: g,
            channel: n,
            name: String::new(),
            carries: String::new(),
            problem: String::new(),
        };
        FlowGraph {
            devices: vec![FlowDevice {
                id: "d".into(),
                name: "Desk".into(),
                note: String::new(),
            }],
            groups: vec![
                group("IN", FlowStage::Input, true),
                group("OUT", FlowStage::Output, false),
            ],
            points: (1..=8)
                .map(|n| point(0, "IN", n))
                .chain((1..=4).map(|n| point(1, "OUT", n)))
                .collect(),
            edges: (0..4)
                .map(|n| FlowEdge {
                    from: n,
                    to: n + 8,
                    kind: FlowEdgeKind::Route,
                    stopped: if n == 3 { "gone".into() } else { String::new() },
                    broken: n == 3,
                })
                .collect(),
            sources: vec![SignalSource {
                name: "Acoustic guitar".into(),
                color: 0,
                members: ["d/IN:1", "d/IN:2", "d/IN:99"]
                    .map(|p| SourceMember {
                        role: String::new(),
                        point: p.into(),
                    })
                    .to_vec(),
            }],
            notes: Vec::new(),
        }
    }

    fn draw(g: &FlowGraph, open: &[&str], select: Option<&str>, only_path: bool) -> Layout {
        let ix = FlowIndex::new(g);
        let path = select.map(|q| {
            let starts = g.find(q);
            trace(g, &ix, &starts, Direction::Up).merged(trace(g, &ix, &starts, Direction::Down))
        });
        layout(
            g,
            &Look {
                open: &open.iter().map(|s| (*s).to_owned()).collect(),
                path: path.as_ref(),
                source: None,
                only_path,
                carried: &carried_sources(g, &ix),
            },
        )
    }

    fn card<'a>(l: &'a Layout, title: &str) -> &'a Card {
        l.cards.iter().find(|c| c.title == title).expect("card")
    }

    #[test]
    fn closed_cards_bundle_their_wires() {
        let l = draw(&rig(), &[], None, false);
        let titles: Vec<&str> = l.columns.iter().map(|c| c.0).collect();
        assert_eq!(titles, ["Sources", "Inputs", "Outputs"]);
        // Three live as one, the broken one on its own, two from the
        // source (its third member isn't in the rig).
        let unit: Vec<&Wire> = l
            .wires
            .iter()
            .filter(|w| !w.key.starts_with("source"))
            .collect();
        assert_eq!(unit.len(), 2, "{unit:?}");
        assert!(unit.iter().any(|w| w.note == "3 channels"));
        assert!(unit.iter().any(|w| w.note == "1 channel: gone"));
        assert_eq!(l.wires.len(), 4);
        assert_eq!(card(&l, "OUT").faults, 1);
    }

    #[test]
    fn a_selection_opens_just_its_channels_and_dims_the_rest() {
        let l = draw(&rig(), &[], Some("d/OUT:2"), false);
        let Body::Unit { rows, hidden } = &card(&l, "IN").body else {
            panic!("a unit")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].right, Some(1));
        assert_eq!(*hidden, 7);
        let lit: Vec<&Wire> = l
            .wires
            .iter()
            .filter(|w| w.lit && !w.key.starts_with("source"))
            .collect();
        assert_eq!(lit.len(), 1);
        assert_eq!(lit[0].source, Some(0), "it carries the guitar");
    }

    #[test]
    fn only_the_path_leaves_out_every_other_card() {
        let l = draw(&rig(), &["d/Inputs/IN"], Some("d/IN:7"), true);
        assert_eq!(l.cards.len(), 1);
        assert_eq!(l.cards[0].title, "IN");
        assert!(l.wires.is_empty());
    }

    #[test]
    fn an_open_card_shows_every_channel() {
        let l = draw(&rig(), &["d/Inputs/IN"], None, false);
        let Body::Unit { rows, hidden } = &card(&l, "IN").body else {
            panic!("a unit")
        };
        assert_eq!((rows.len(), *hidden), (8, 0));
        assert!(card(&l, "IN").h > card(&l, "OUT").h);
    }

    #[test]
    fn a_through_unit_has_one_line_per_channel() {
        let unit = Unit {
            key: String::new(),
            title: String::new(),
            sub: String::new(),
            stage: FlowStage::Capture,
            through: true,
            ins: [((1, 0), 10), ((33, 1), 11)].into(),
            outs: [((1, 2), 20), ((2, 2), 21)].into(),
        };
        let got: Vec<_> = rows(&unit).iter().map(|r| (r.left, r.right)).collect();
        assert_eq!(
            got,
            [(Some(10), Some(20)), (None, Some(21)), (Some(11), None)]
        );
    }
}
