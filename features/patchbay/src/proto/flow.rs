//! The whole rig as one signal graph.
//!
//! Every router Patchbay knows shows its own part of the path: a device's
//! crosspoints, the Dante subscriptions, the `PipeWire` links. A
//! [`FlowGraph`] joins them, so one question has one answer: where does
//! this channel come from, and where does it end up?
//!
//! [`trace`] walks it and is the same function in the CLI and the app.
//! What stops a signal (a muted strip, a Dante subscription to a device
//! that is gone) is an edge with a reason, never a missing edge: the
//! trace shows the path *and* where it breaks.
//!
//! A [`SignalSource`] is the semantic layer: "Acoustic guitar" is two
//! mics and a DI. Its members are points of the graph, and everything
//! they reach carries its name ([`carried_sources`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use facet::Facet;
use serde::{Deserialize, Serialize};

/// Where in the studio a group of channels sits, left to right.
#[repr(u8)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Facet,
)]
#[serde(rename_all = "snake_case")]
pub enum FlowStage {
    /// Sent by a Dante device Patchbay doesn't route (a console, a stage
    /// box).
    Network,
    /// Signal arrives on a device (line in, ADAT in, Dante in).
    Input,
    /// Processing a channel goes through one to one (AFX, mic modelling).
    Insert,
    /// Into the computer (the interface's DAW inputs).
    Capture,
    /// Buses apps record from (Studio Inputs).
    RecordBus,
    /// Apps.
    Computer,
    /// Buses apps play into (DAW, System Audio).
    PlayBus,
    /// Out of the computer (the interface's DAW outputs).
    Playback,
    /// Many channels into few (a device's mixers).
    Mix,
    /// Signal leaves a device (line out, monitors, Dante out).
    Output,
    /// Received by a Dante device Patchbay doesn't route.
    Receiver,
}

impl FlowStage {
    /// Every stage, left to right.
    pub const ALL: [Self; 11] = [
        Self::Network,
        Self::Input,
        Self::Insert,
        Self::Capture,
        Self::RecordBus,
        Self::Computer,
        Self::PlayBus,
        Self::Playback,
        Self::Mix,
        Self::Output,
        Self::Receiver,
    ];

    /// The column heading.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Network => "From the Dante network",
            Self::Input => "Inputs",
            Self::Insert => "Processing",
            Self::Capture => "Into the computer",
            Self::RecordBus => "Recording buses",
            Self::Computer => "Apps",
            Self::PlayBus => "Playback buses",
            Self::Playback => "Out of the computer",
            Self::Mix => "Mixes",
            Self::Output => "Outputs",
            Self::Receiver => "To the Dante network",
        }
    }
}

/// What carries a signal from one point to the next.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum FlowEdgeKind {
    /// A crosspoint of a device's router.
    Route,
    /// Inside a device or node (an insert, a mix, a loopback).
    Internal,
    /// A Dante subscription.
    Dante,
    /// Between an interface and this computer.
    Host,
    /// A `PipeWire` link.
    Link,
}

impl FlowEdgeKind {
    /// The word shown on a hop.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Route => "route",
            Self::Internal => "internal",
            Self::Dante => "dante",
            Self::Host => "driver",
            Self::Link => "link",
        }
    }
}

/// One machine or network device in the graph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct FlowDevice {
    /// How ids address it (`galaxy32`, a Dante device's name, `host`).
    pub id: String,
    /// `Galaxy32`, `Apollo x16D`, `This computer`.
    pub name: String,
    /// What Patchbay can't see or read of it; empty = all of it.
    pub note: String,
}

/// A bank of channels, drawn as (one side of) one card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct FlowGroup {
    /// Index into [`FlowGraph::devices`].
    pub device: u32,
    /// `LINE_IN0`, `rx`, a `PipeWire` node name.
    pub id: String,
    /// `LINE IN 1-32`.
    pub name: String,
    /// The card it belongs to: groups of a device with the same unit are
    /// the two sides of one thing (`AFX IN` and `AFX OUT`).
    pub unit: String,
    pub stage: FlowStage,
    /// Signal comes out of the unit here (as opposed to going in).
    pub out: bool,
    /// Channel `n` in is channel `n` out of the unit, so they share a row.
    pub through: bool,
    /// Channels before this group in a run of several (`DANTE IN 33-64`
    /// starts after 32): its channel 1 is number `offset + 1`.
    pub offset: u32,
}

/// One channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct FlowPoint {
    /// Stable address: `galaxy32/ADAT_IN0:1`, `host/REAPER:in1`.
    pub id: String,
    /// Index into [`FlowGraph::groups`].
    pub group: u32,
    /// 1-based position in its group.
    pub channel: u32,
    /// Its own name (`Evo DI 1`), empty when nobody named it.
    pub name: String,
    /// The name of the one signal it carries, followed back to the first
    /// named point; empty when unnamed or a mix.
    pub carries: String,
    /// Why nothing can come from here (a Dante device that is gone);
    /// empty when fine.
    pub problem: String,
}

impl FlowPoint {
    /// What to call it: its name, else what it carries, else empty.
    #[must_use]
    pub fn title(&self) -> &str {
        if self.name.is_empty() {
            &self.carries
        } else {
            &self.name
        }
    }
}

/// Signal goes from one point to another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct FlowEdge {
    /// Index into [`FlowGraph::points`].
    pub from: u32,
    /// Index into [`FlowGraph::points`].
    pub to: u32,
    pub kind: FlowEdgeKind,
    /// Why no signal passes (`muted`, `fader down`); empty = it passes.
    pub stopped: String,
    /// The stop is a fault (a subscription to something missing), not a
    /// choice someone made on a mixer.
    pub broken: bool,
}

/// One channel of a [`SignalSource`] and what it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SourceMember {
    /// `Mic L`, `DI`; empty = the channel's own name.
    #[serde(default)]
    #[facet(default)]
    pub role: String,
    /// A [`FlowPoint::id`].
    pub point: String,
}

/// Something being recorded, and the channels that are it.
///
/// "Acoustic guitar" is a stereo pair and a DI. Saved in the config;
/// members are point ids, so a source keeps its members when a device is
/// off or a cable is out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SignalSource {
    pub name: String,
    /// Which of the palette's colours it is drawn in ([`Self::COLORS`]).
    #[serde(default)]
    #[facet(default)]
    pub color: u32,
    #[serde(default)]
    #[facet(default)]
    pub members: Vec<SourceMember>,
}

impl SignalSource {
    /// How many colours a source can have.
    pub const COLORS: u32 = 8;
}

/// The first colour none of `sources` has, else round again.
#[must_use]
pub fn next_source_color(sources: &[SignalSource]) -> u32 {
    (0..SignalSource::COLORS)
        .find(|c| sources.iter().all(|s| s.color != *c))
        .unwrap_or_else(|| {
            u32::try_from(sources.len())
                .unwrap_or(0)
                .checked_rem(SignalSource::COLORS)
                .unwrap_or(0)
        })
}

/// The rig's signal flow.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct FlowGraph {
    pub devices: Vec<FlowDevice>,
    pub groups: Vec<FlowGroup>,
    pub points: Vec<FlowPoint>,
    pub edges: Vec<FlowEdge>,
    pub sources: Vec<SignalSource>,
    /// What is missing from the picture (the Dante scan failed, a device
    /// is offline), one line each.
    pub notes: Vec<String>,
}

impl FlowGraph {
    /// The point at index `at`.
    #[must_use]
    pub fn point(&self, at: u32) -> Option<&FlowPoint> {
        self.points.get(usize::try_from(at).ok()?)
    }

    /// The group point `at` is in.
    #[must_use]
    pub fn group_of(&self, at: u32) -> Option<&FlowGroup> {
        self.groups
            .get(usize::try_from(self.point(at)?.group).ok()?)
    }

    /// The device point `at` is on.
    #[must_use]
    pub fn device_of(&self, at: u32) -> Option<&FlowDevice> {
        self.devices
            .get(usize::try_from(self.group_of(at)?.device).ok()?)
    }

    /// The number point `at` goes by in its unit (`DANTE IN 33-64`
    /// channel 1 is 33).
    #[must_use]
    pub fn number(&self, at: u32) -> u32 {
        let offset = self.group_of(at).map_or(0, |g| g.offset);
        self.point(at)
            .map_or(0, |p| p.channel.saturating_add(offset))
    }

    /// `Galaxy32 · ADAT IN 1-8 · 1`: where point `at` is, in words.
    #[must_use]
    pub fn place(&self, at: u32) -> String {
        let (Some(p), Some(g), Some(d)) = (self.point(at), self.group_of(at), self.device_of(at))
        else {
            return String::new();
        };
        format!(
            "{} · {} · {}",
            d.name,
            g.name,
            p.channel.saturating_add(g.offset)
        )
    }

    /// The index of the point with id `id` (case-insensitive).
    #[must_use]
    pub fn index_of(&self, id: &str) -> Option<u32> {
        self.points
            .iter()
            .position(|p| p.id.eq_ignore_ascii_case(id))
            .and_then(|i| u32::try_from(i).ok())
    }

    /// The source called `name` (case-insensitive).
    #[must_use]
    pub fn source(&self, name: &str) -> Option<&SignalSource> {
        self.sources
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name.trim()))
    }

    /// The points of a source's members that are in the graph.
    #[must_use]
    pub fn members_of(&self, source: &SignalSource) -> Vec<u32> {
        source
            .members
            .iter()
            .filter_map(|m| self.index_of(&m.point))
            .collect()
    }

    /// Every point `query` could mean: a source's members, the point with
    /// that id, else every point whose id, name or place contains it.
    #[must_use]
    pub fn find(&self, query: &str) -> Vec<u32> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        if let Some(s) = self.source(&q) {
            return self.members_of(s);
        }
        if let Some(at) = self.index_of(&q) {
            return vec![at];
        }
        let indexes = || (0_u32..).zip(&self.points);
        let exact: Vec<u32> = indexes()
            .filter(|(_, p)| p.name.to_lowercase() == q)
            .map(|(i, _)| i)
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        indexes()
            .filter(|(i, p)| {
                p.id.to_lowercase().contains(&q)
                    || p.name.to_lowercase().contains(&q)
                    || self.place(*i).to_lowercase().contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }
}

/// Which way to follow a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// To what feeds it.
    Up,
    /// To where it goes.
    Down,
}

/// Every edge by the end a walk arrives at: built once per graph, so
/// each trace costs only what it visits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FlowIndex {
    /// Point → indexes of the edges leaving it.
    pub down: Vec<Vec<u32>>,
    /// Point → indexes of the edges arriving at it.
    pub up: Vec<Vec<u32>>,
}

impl FlowIndex {
    #[must_use]
    pub fn new(graph: &FlowGraph) -> Self {
        let mut index = Self {
            down: vec![Vec::new(); graph.points.len()],
            up: vec![Vec::new(); graph.points.len()],
        };
        for (i, e) in (0_u32..).zip(&graph.edges) {
            if let Some(v) = index.down.get_mut(e.from as usize) {
                v.push(i);
            }
            if let Some(v) = index.up.get_mut(e.to as usize) {
                v.push(i);
            }
        }
        index
    }

    /// The edges to follow from `at`, going `way`.
    #[must_use]
    pub fn next(&self, at: u32, way: Direction) -> &[u32] {
        let side = match way {
            Direction::Up => &self.up,
            Direction::Down => &self.down,
        };
        side.get(at as usize).map_or(&[], Vec::as_slice)
    }
}

/// What a walk reached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trace {
    /// Points signal passes to or from, the start included.
    pub live: BTreeSet<u32>,
    /// Points only reachable past a stop (a mute, a broken subscription).
    pub stopped: BTreeSet<u32>,
    /// Every edge on the way, by index.
    pub edges: BTreeSet<u32>,
}

impl Trace {
    /// Whether `at` is on the path at all.
    #[must_use]
    pub fn contains(&self, at: u32) -> bool {
        self.live.contains(&at) || self.stopped.contains(&at)
    }

    /// This trace and `other` as one.
    #[must_use]
    pub fn merged(mut self, other: Self) -> Self {
        self.live.extend(other.live);
        self.stopped.extend(other.stopped);
        self.stopped.retain(|p| !self.live.contains(p));
        self.edges.extend(other.edges);
        self
    }
}

/// Follow the signal from `starts`, `way`, to everything it touches.
///
/// Passing edges are walked first, so a point reachable both past a mute
/// and around it counts as live.
#[must_use]
pub fn trace(graph: &FlowGraph, index: &FlowIndex, starts: &[u32], way: Direction) -> Trace {
    let mut out = Trace::default();
    let mut queue: VecDeque<u32> = VecDeque::new();
    for s in starts {
        if graph.point(*s).is_some() && out.live.insert(*s) {
            queue.push_back(*s);
        }
    }
    // Where a stop was met: walked after everything live is known.
    let mut held: Vec<u32> = Vec::new();
    for past_stop in [false, true] {
        while let Some(at) = queue.pop_front() {
            for i in index.next(at, way) {
                let Some(e) = graph.edges.get(*i as usize) else {
                    continue;
                };
                out.edges.insert(*i);
                let to = match way {
                    Direction::Up => e.from,
                    Direction::Down => e.to,
                };
                if !past_stop && !e.stopped.is_empty() {
                    held.push(to);
                } else if past_stop {
                    if !out.live.contains(&to) && out.stopped.insert(to) {
                        queue.push_back(to);
                    }
                } else if out.live.insert(to) {
                    queue.push_back(to);
                }
            }
        }
        for at in std::mem::take(&mut held) {
            if !out.live.contains(&at) && out.stopped.insert(at) {
                queue.push_back(at);
            }
        }
    }
    out
}

/// The points of `trace` where the walk ends: the origins going up, the
/// destinations going down.
#[must_use]
pub fn ends(index: &FlowIndex, trace: &Trace, way: Direction) -> Vec<u32> {
    trace
        .live
        .iter()
        .chain(&trace.stopped)
        .copied()
        .filter(|p| index.next(*p, way).is_empty())
        .collect()
}

/// Which sources each point carries (indexes into
/// [`FlowGraph::sources`]), following only what passes.
#[must_use]
pub fn carried_sources(graph: &FlowGraph, index: &FlowIndex) -> BTreeMap<u32, Vec<u32>> {
    let mut out: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (i, source) in (0_u32..).zip(&graph.sources) {
        let reached = trace(graph, index, &graph.members_of(source), Direction::Down);
        for p in reached.live {
            out.entry(p).or_default().push(i);
        }
    }
    out
}

/// Every edge of the graph that is a fault.
pub fn faults(graph: &FlowGraph) -> impl Iterator<Item = &FlowEdge> {
    graph.edges.iter().filter(|e| e.broken)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` points in one group, named `p0…`, and edges between them;
    /// `true` = stopped.
    fn graph(n: u32, edges: &[(u32, u32, bool)]) -> FlowGraph {
        FlowGraph {
            devices: vec![FlowDevice {
                id: "d".into(),
                name: "Desk".into(),
                note: String::new(),
            }],
            groups: vec![FlowGroup {
                device: 0,
                id: "G".into(),
                name: "Group".into(),
                unit: "G".into(),
                stage: FlowStage::Input,
                out: true,
                through: false,
                offset: 0,
            }],
            points: (0..n)
                .map(|i| FlowPoint {
                    id: format!("d/G:{i}"),
                    group: 0,
                    channel: i,
                    name: format!("p{i}"),
                    carries: String::new(),
                    problem: String::new(),
                })
                .collect(),
            edges: edges
                .iter()
                .map(|(from, to, stop)| FlowEdge {
                    from: *from,
                    to: *to,
                    kind: FlowEdgeKind::Route,
                    stopped: if *stop { "muted".into() } else { String::new() },
                    broken: false,
                })
                .collect(),
            ..FlowGraph::default()
        }
    }

    fn set(v: &[u32]) -> BTreeSet<u32> {
        v.iter().copied().collect()
    }

    #[test]
    fn traces_both_ways() {
        let g = graph(
            5,
            &[(0, 1, false), (1, 2, false), (3, 1, false), (1, 4, false)],
        );
        let ix = FlowIndex::new(&g);
        let down = trace(&g, &ix, &[0], Direction::Down);
        assert_eq!(down.live, set(&[0, 1, 2, 4]));
        assert_eq!(ends(&ix, &down, Direction::Down), vec![2, 4]);
        let up = trace(&g, &ix, &[2], Direction::Up);
        assert_eq!(up.live, set(&[0, 1, 2, 3]));
        assert_eq!(ends(&ix, &up, Direction::Up), vec![0, 3]);
    }

    #[test]
    fn a_stop_is_shown_and_marks_what_is_past_it() {
        let g = graph(4, &[(0, 1, true), (1, 2, false), (0, 3, false)]);
        let ix = FlowIndex::new(&g);
        let t = trace(&g, &ix, &[0], Direction::Down);
        assert_eq!(t.live, set(&[0, 3]));
        assert_eq!(t.stopped, set(&[1, 2]));
        assert_eq!(t.edges.len(), 3);
    }

    #[test]
    fn a_way_round_a_stop_is_live() {
        let g = graph(
            4,
            &[(0, 1, true), (0, 2, false), (2, 1, false), (1, 3, false)],
        );
        let ix = FlowIndex::new(&g);
        let t = trace(&g, &ix, &[0], Direction::Down);
        assert_eq!(t.live, set(&[0, 1, 2, 3]));
        assert!(t.stopped.is_empty());
    }

    #[test]
    fn a_loop_ends() {
        let g = graph(3, &[(0, 1, false), (1, 2, false), (2, 0, false)]);
        let ix = FlowIndex::new(&g);
        assert_eq!(trace(&g, &ix, &[1], Direction::Up).live, set(&[0, 1, 2]));
    }

    #[test]
    fn a_source_is_found_by_name_and_carried_downstream() {
        let mut g = graph(4, &[(0, 2, false), (1, 2, false), (2, 3, true)]);
        g.sources = vec![SignalSource {
            name: "Acoustic guitar".into(),
            color: 0,
            members: ["d/G:0", "d/G:1", "gone/X:1"]
                .map(|p| SourceMember {
                    role: String::new(),
                    point: p.into(),
                })
                .to_vec(),
        }];
        assert_eq!(g.find("acoustic GUITAR"), vec![0, 1]);
        let carried = carried_sources(&g, &FlowIndex::new(&g));
        assert_eq!(carried.keys().copied().collect::<Vec<_>>(), vec![0, 1, 2]);
    }

    #[test]
    fn find_prefers_an_exact_id_then_an_exact_name() {
        let g = graph(12, &[]);
        assert_eq!(g.find("d/g:1"), vec![1]);
        assert_eq!(g.find("p1"), vec![1]);
        assert_eq!(g.find("G:1"), vec![1, 10, 11]);
        assert!(g.find(" ").is_empty());
    }
}
