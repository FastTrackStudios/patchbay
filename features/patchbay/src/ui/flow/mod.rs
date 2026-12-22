//! Flow: the whole studio's signal path in one picture.
//!
//! Route shows one router at a time; this joins them all
//! ([`crate::proto::FlowGraph`]). Pick anything (a channel, a card's
//! line, a named source) and its path lights up from where it starts to
//! everywhere it ends, with the mutes and broken connections on the way;
//! the rest dims.
//!
//! Sources are the left column: "Acoustic guitar" is its mics and its
//! DI, and its colour follows them through the rig.

mod layout;
mod side;

use std::collections::{BTreeMap, BTreeSet};

use crate::proto::{Direction, FlowGraph, FlowIndex, SignalSource, SourceMember, Trace, trace};
use dioxus::prelude::*;

use crate::ui::state::{self, PatchbayHandle};
use crate::ui::ui::ErrorBar;
use layout::{Body, CARD_W, Card, HEADER_H, Look, MemberRow, ROW_H, Row, WireState};

/// What is being followed. By name and id, not index: the graph is
/// re-read while it is on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Selection {
    Source(String),
    Point(String),
}

/// The graph with what is worked out once per read of it.
#[derive(Debug, Clone, Default, PartialEq)]
struct Rig {
    graph: FlowGraph,
    index: FlowIndex,
    carried: BTreeMap<u32, Vec<u32>>,
}

impl Rig {
    fn new(graph: FlowGraph) -> Self {
        let index = FlowIndex::new(&graph);
        let carried = crate::proto::carried_sources(&graph, &index);
        Self {
            graph,
            index,
            carried,
        }
    }

    fn starts(&self, selection: &Selection) -> Vec<u32> {
        match selection {
            Selection::Source(name) => self
                .graph
                .source(name)
                .map(|s| self.graph.members_of(s))
                .unwrap_or_default(),
            Selection::Point(id) => self.graph.index_of(id).into_iter().collect(),
        }
    }

    /// The selection's path, each way.
    fn follow(&self, selection: &Selection) -> (Trace, Trace) {
        let starts = self.starts(selection);
        let way = |w| trace(&self.graph, &self.index, &starts, w);
        (way(Direction::Up), way(Direction::Down))
    }
}

static RIG: GlobalSignal<Rig> = Signal::global(Rig::default);
/// The graph has been read at least once.
static LOADED: GlobalSignal<bool> = Signal::global(|| false);
static ERROR: GlobalSignal<String> = Signal::global(String::new);
static SELECTED: GlobalSignal<Option<Selection>> = Signal::global(|| None);
/// Cards opened to all their channels.
static OPEN: GlobalSignal<BTreeSet<String>> = Signal::global(BTreeSet::new);
/// Leave out everything the selection doesn't touch: the path then fits
/// one screen. Off, the rest stays and dims.
static ONLY_PATH: GlobalSignal<bool> = Signal::global(|| true);
/// The source being made or changed: clicking a channel puts it in or
/// takes it out. With the name it had, when it is an old one.
static EDITING: GlobalSignal<Option<(SignalSource, String)>> = Signal::global(|| None);
static SCANNING: GlobalSignal<bool> = Signal::global(|| false);
static FLOW_ZOOM: GlobalSignal<f64> = Signal::global(|| 1.0);

/// Forget the previous engine's rig (see `hosts::reset`).
pub fn reset() {
    *RIG.write() = Rig::default();
    *LOADED.write() = false;
    ERROR.write().clear();
    *SELECTED.write() = None;
    OPEN.write().clear();
    *EDITING.write() = None;
    *SCANNING.write() = false;
}

async fn refresh(handle: &PatchbayHandle, rescan: bool) {
    match handle.0.flow_graph(rescan).await {
        Ok(graph) => {
            if RIG.peek().graph != graph {
                *RIG.write() = Rig::new(graph);
            }
            if !*LOADED.peek() {
                *LOADED.write() = true;
            }
        }
        Err(e) => *ERROR.write() = format!("reading the signal flow: {e}"),
    }
}

/// Open Flow following `target`: a point id (`galaxy32/ADAT_IN0:1`) or a
/// source's name.
pub fn follow(target: &str) {
    *SELECTED.write() = Some(if target.contains('/') {
        Selection::Point(target.to_owned())
    } else {
        Selection::Source(target.to_owned())
    });
    *state::VIEW.write() = state::View::Flow;
}

/// Follow `selection`, or stop following it when it already is.
fn select(selection: Selection) {
    let same = SELECTED.peek().as_ref() == Some(&selection);
    *SELECTED.write() = (!same).then_some(selection);
}

/// A channel was clicked: into the source being edited, else follow it.
fn pick(id: &str) {
    let mut editing = EDITING.write();
    let Some((source, _)) = editing.as_mut() else {
        drop(editing);
        select(Selection::Point(id.to_owned()));
        return;
    };
    let before = source.members.len();
    source.members.retain(|m| !m.point.eq_ignore_ascii_case(id));
    if source.members.len() == before {
        source.members.push(SourceMember {
            role: String::new(),
            point: id.to_owned(),
        });
    }
}

/// Start a new source, holding what is selected when that is a channel.
fn start_source() {
    let members = match SELECTED.peek().as_ref() {
        Some(Selection::Point(id)) => vec![SourceMember {
            role: String::new(),
            point: id.clone(),
        }],
        _ => Vec::new(),
    };
    let color = crate::proto::next_source_color(&RIG.peek().graph.sources);
    *EDITING.write() = Some((
        SignalSource {
            name: String::new(),
            color,
            members,
        },
        String::new(),
    ));
}

/// The CSS class that sets a source's colour.
fn color_class(graph: &FlowGraph, source: u32) -> String {
    let color = usize::try_from(source)
        .ok()
        .and_then(|i| graph.sources.get(i))
        .map_or(0, |s| s.color);
    format!("src-{color}")
}

/// The same colours as the stylesheet's `.src-n`, for SVG attributes:
/// Blitz draws an inline SVG without the page's rules.
const SOURCE_HEX: [&str; 8] = [
    "#ff9f43", "#4fc3f7", "#81c784", "#f06292", "#ffd54f", "#ba68c8", "#4dd0b8", "#a1887f",
];

fn source_hex(graph: &FlowGraph, source: u32) -> &'static str {
    usize::try_from(source)
        .ok()
        .and_then(|i| graph.sources.get(i))
        .and_then(|s| SOURCE_HEX.get(usize::try_from(s.color).ok()?))
        .copied()
        .unwrap_or("#7d8898")
}

#[component]
pub fn FlowView() -> Element {
    let handle = state::use_patchbay();
    let load = handle.clone();
    use_future(move || {
        let handle = load.clone();
        async move {
            loop {
                refresh(&handle, false).await;
                state::sleep_secs(4).await;
            }
        }
    });

    let picture = use_memo(move || {
        let rig = RIG.read();
        let selection = SELECTED.read().clone();
        let path = selection.as_ref().map(|s| {
            let (up, down) = rig.follow(s);
            up.merged(down)
        });
        let source = match &selection {
            Some(Selection::Source(name)) => rig
                .graph
                .sources
                .iter()
                .position(|s| s.name.eq_ignore_ascii_case(name))
                .and_then(|i| u32::try_from(i).ok()),
            _ => None,
        };
        layout::layout(
            &rig.graph,
            &Look {
                open: &OPEN.read(),
                path: path.as_ref(),
                source,
                only_path: *ONLY_PATH.read(),
                carried: &rig.carried,
            },
        )
    });

    let error = ERROR.read().clone();
    let loaded = *LOADED.read();
    let selected = SELECTED.read().is_some();
    let only = *ONLY_PATH.read();
    let editing = EDITING.read().is_some();
    let scanning = *SCANNING.read();
    let zoom = *FLOW_ZOOM.read();

    let rescan = move |_| {
        let handle = handle.clone();
        *SCANNING.write() = true;
        spawn(async move {
            refresh(&handle, true).await;
            *SCANNING.write() = false;
        });
    };

    rsx! {
        div { class: "view-head",
            span { class: "view-title", "Flow" }
            span { class: "view-sub",
                if editing { "click the channels that belong to the source" }
                else { "click anything to follow its signal, both ways" }
            }
            div { class: "view-head-actions",
                if selected {
                    button {
                        class: if only { "chip on" } else { "chip" },
                        title: "leave out everything this signal doesn't touch",
                        onclick: move |_| { let on = *ONLY_PATH.peek(); *ONLY_PATH.write() = !on; },
                        "only this path"
                    }
                    button { class: "chip", onclick: move |_| *SELECTED.write() = None, "clear" }
                }
                button { class: "chip", title: "zoom out",
                    onclick: move |_| { let z = *FLOW_ZOOM.peek(); *FLOW_ZOOM.write() = (z / 1.2).max(0.3); },
                    "−"
                }
                button { class: "chip", title: "actual size",
                    onclick: move |_| *FLOW_ZOOM.write() = 1.0,
                    "{(zoom * 100.0).round() as i32}%"
                }
                button { class: "chip", title: "zoom in",
                    onclick: move |_| { let z = *FLOW_ZOOM.peek(); *FLOW_ZOOM.write() = (z * 1.2).min(2.0); },
                    "+"
                }
                button { class: "chip", disabled: scanning, title: "look at the Dante network again (seconds)",
                    onclick: rescan,
                    if scanning { "scanning…" } else { "rescan Dante" }
                }
                if !editing {
                    button { class: "chip primary", onclick: move |_| start_source(), "new source" }
                }
            }
        }
        ErrorBar { message: error, on_dismiss: move |()| ERROR.write().clear() }
        div { class: "flow-split",
            div { class: "view-body flow-scroll",
                if !loaded {
                    p { class: "dim-note flow-wait", "Reading every router and the Dante network…" }
                }
                Picture { picture: picture(), zoom }
            }
            side::Side {}
        }
    }
}

#[component]
fn Picture(picture: layout::Layout, zoom: f64) -> Element {
    let (w, h) = (picture.width, picture.height);
    let rig = RIG.read();
    let following = SELECTED.read().is_some();
    rsx! {
        div { style: "width:{w * zoom}px;height:{h * zoom}px;",
            div {
                class: if following { "flow-world following" } else { "flow-world" },
                style: "width:{w}px;height:{h}px;transform:scale({zoom});transform-origin:0 0;",
                for (title, x) in picture.columns.iter() {
                    div { key: "{title}", class: "flow-col", style: "left:{x}px;width:{CARD_W}px;", "{title}" }
                }
                svg {
                    class: "flow-wires", width: "{w}", height: "{h}", view_box: "0 0 {w} {h}",
                    for wire in picture.wires.iter() {
                        {
                            let (state, base) = match wire.state {
                                WireState::Live => ("", "#5b6b80"),
                                WireState::Stopped => (" stopped", "#5d6775"),
                                WireState::Broken => (" broken", "#ec6257"),
                            };
                            let base = if following && wire.lit && wire.state == WireState::Live { "#7cc4ff" } else { base };
                            let (colored, stroke) = match wire.source {
                                Some(s) => (format!(" {}", color_class(&rig.graph, s)), source_hex(&rig.graph, s)),
                                None => (String::new(), base),
                            };
                            let dash = match wire.state {
                                WireState::Live => "none",
                                WireState::Stopped => "2 6",
                                WireState::Broken => "7 5",
                            };
                            let opacity = match (following, wire.lit) {
                                (true, false) => "0.08",
                                (true, true) => "1",
                                (false, _) => "0.6",
                            };
                            rsx! {
                                path {
                                    key: "{wire.key}",
                                    class: "flow-wire{state}{colored}",
                                    d: "{wire.d}",
                                    fill: "none",
                                    stroke: "{stroke}",
                                    stroke_width: "{wire.width:.1}",
                                    stroke_dasharray: "{dash}",
                                    opacity: "{opacity}",
                                    title { "{wire.note}" }
                                }
                            }
                        }
                    }
                }
                for card in picture.cards.iter() {
                    FlowCard { key: "{card.key}", card: card.clone() }
                }
            }
        }
    }
}

#[component]
fn FlowCard(card: Card) -> Element {
    let rig = RIG.read();
    let style = format!(
        "left:{}px;top:{}px;width:{CARD_W}px;height:{}px;",
        card.x, card.y, card.h
    );
    let dim = if card.lit { "" } else { " dim" };
    match card.body {
        Body::Source(i, members) => {
            let color = color_class(&rig.graph, i);
            let name = card.title.clone();
            let on = *SELECTED.read() == Some(Selection::Source(name.clone()));
            let on = if on { " on" } else { "" };
            rsx! {
                div { class: "flow-card source {color}{dim}{on}", style,
                    div {
                        class: "flow-head", style: "height:{HEADER_H}px;",
                        title: "follow every channel of {name}",
                        onclick: move |_| select(Selection::Source(name.clone())),
                        span { class: "flow-swatch" }
                        span { class: "flow-title", "{card.title}" }
                        span { class: "flow-count", "{members.len()}" }
                    }
                    for m in members {
                        MemberLine { key: "{m.id}", member: m }
                    }
                }
            }
        }
        Body::Unit { rows, hidden } => {
            let key = card.key.clone();
            let open = card.open;
            let more = hidden > 0 && !rows.is_empty();
            let total = rows.len().saturating_add(hidden);
            let open_all = key.clone();
            rsx! {
                div { class: "flow-card{dim}", style,
                    div {
                        class: "flow-head", style: "height:{HEADER_H}px;",
                        title: if open { "show less" } else { "show every channel" },
                        onclick: move |_| {
                            let mut open = OPEN.write();
                            if !open.remove(&key) {
                                open.insert(key.clone());
                            }
                        },
                        div { class: "flow-titles",
                            span { class: "flow-title", "{card.title}" }
                            span { class: "flow-sub", "{card.sub}" }
                        }
                        if card.faults > 0 {
                            span { class: "flow-fault", title: "broken connections arriving here", "{card.faults}" }
                        }
                        span { class: "flow-count", "{total}" }
                    }
                    for (n, row) in rows.into_iter().enumerate() {
                        ChannelLine { key: "{n}", row }
                    }
                    if more {
                        div {
                            class: "flow-more", style: "height:{ROW_H}px;",
                            onclick: move |_| { OPEN.write().insert(open_all.clone()); },
                            "+ {hidden} more"
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn MemberLine(member: MemberRow) -> Element {
    let rig = RIG.read();
    let title = member
        .point
        .and_then(|p| rig.graph.point(p))
        .map(|p| p.title().to_owned())
        .unwrap_or_default();
    let place = member.point.map_or_else(
        || "not in the rig right now".to_owned(),
        |p| rig.graph.place(p),
    );
    let (main, rest) = match (member.role.is_empty(), title.is_empty()) {
        (false, _) => (member.role.clone(), title),
        (true, false) => (title, String::new()),
        (true, true) => (member.id.clone(), String::new()),
    };
    let on = *SELECTED.read() == Some(Selection::Point(member.id.clone()));
    let mut class = String::from("flow-row member");
    if member.point.is_none() {
        class.push_str(" missing");
    }
    if on {
        class.push_str(" on");
    }
    let id = member.id;
    rsx! {
        div {
            class, style: "height:{ROW_H}px;", title: "{place}",
            onclick: move |_| pick(&id),
            span { class: "flow-name", "{main}" }
            span { class: "flow-from", "{rest}" }
        }
    }
}

/// One line of a unit: the channel in, the channel out, or both as one.
#[component]
fn ChannelLine(row: Row) -> Element {
    rsx! {
        div { class: "flow-line", style: "height:{ROW_H}px;",
            if row.joined {
                // The interface's own channel over the driver's port: it
                // is what has a name.
                if let Some(p) = row.left.or(row.right) {
                    Channel { point: p, also: row.left.and(row.right), side: "both" }
                }
            } else {
                if let Some(p) = row.left {
                    Channel { point: p, side: if row.right.is_some() { "left" } else { "both" } }
                }
                if let Some(p) = row.right {
                    Channel { point: p, side: if row.left.is_some() { "right" } else { "both" } }
                }
            }
        }
    }
}

#[component]
fn Channel(point: u32, #[props(default)] also: Option<u32>, side: String) -> Element {
    let rig = RIG.read();
    let graph = &rig.graph;
    let Some(p) = graph.point(point) else {
        return rsx! {};
    };
    let other = also.and_then(|a| graph.point(a));
    let title = [Some(p), other]
        .into_iter()
        .flatten()
        .map(crate::proto::FlowPoint::title)
        .find(|t| !t.is_empty())
        .unwrap_or_default()
        .to_owned();
    let named = !p.name.is_empty();
    let number = graph.number(point);
    // Why it is silent: nothing arrives, or it stops here.
    let into = |at: u32| {
        rig.index
            .next(at, Direction::Up)
            .iter()
            .filter_map(|i| graph.edges.get(usize::try_from(*i).ok()?))
            .find(|e| e.broken)
            .map(|e| e.stopped.clone())
    };
    let onward: Vec<_> = rig
        .index
        .next(point, Direction::Down)
        .iter()
        .filter_map(|i| graph.edges.get(usize::try_from(*i).ok()?))
        .collect();
    let stopped = onward
        .first()
        .filter(|_| onward.iter().all(|e| !e.stopped.is_empty() && !e.broken))
        .map(|e| e.stopped.clone());
    let fault = into(point).or_else(|| (!p.problem.is_empty()).then(|| p.problem.clone()));

    let is = |id: &str| *SELECTED.read() == Some(Selection::Point(id.to_owned()));
    let picked = EDITING.read().as_ref().is_some_and(|(s, _)| {
        s.members
            .iter()
            .any(|m| m.point.eq_ignore_ascii_case(&p.id))
    });
    let mut class = format!("flow-row {side}");
    for (on, name) in [
        (is(&p.id), " on"),
        (picked, " picked"),
        (named, " named"),
        (fault.is_some(), " fault"),
        (stopped.is_some(), " muted"),
    ] {
        if on {
            class.push_str(name);
        }
    }
    let place = graph.place(point);
    let hover = fault
        .clone()
        .or_else(|| stopped.clone())
        .map_or_else(|| place.clone(), |why| format!("{place}\n{why}"));
    let carried: Vec<(String, String)> = rig
        .carried
        .get(&point)
        .into_iter()
        .flatten()
        .take(4)
        .filter_map(|s| {
            let name = graph.sources.get(usize::try_from(*s).ok()?)?.name.clone();
            Some((color_class(graph, *s), name))
        })
        .collect();
    let id = p.id.clone();
    rsx! {
        div {
            class, title: "{hover}",
            onclick: move |_| pick(&id),
            span { class: "flow-num", "{number}" }
            span { class: "flow-name", "{title}" }
            if stopped.is_some() {
                span { class: "flow-mute", "muted" }
            }
            for (color, name) in carried {
                span { key: "{name}", class: "flow-dot {color}", title: "{name}" }
            }
        }
    }
}
