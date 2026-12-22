//! The panel beside the picture: find something, read its path in
//! words, name a source, and see what is broken.

use std::collections::BTreeMap;

use crate::proto::{Direction, FlowGraph, SignalSource, Trace, ends, faults};
use dioxus::core::spawn_forever;
use dioxus::prelude::*;

use super::{EDITING, ERROR, RIG, Rig, SELECTED, Selection, color_class, refresh, select};
use crate::ui::state;
use crate::ui::ui::ConfirmButton;

/// Lines a list shows before "+ n more".
const LIST: usize = 24;
/// The same for each reason something is broken: the reason is the news.
const BROKEN: usize = 6;

#[component]
pub(super) fn Side() -> Element {
    let mut query = use_signal(String::new);
    let rig = RIG.read();
    let q = query.read().trim().to_owned();
    let found: Vec<u32> = if q.is_empty() {
        Vec::new()
    } else {
        rig.graph.find(&q)
    };
    let sources: Vec<String> = if q.is_empty() {
        Vec::new()
    } else {
        rig.graph
            .sources
            .iter()
            .map(|s| s.name.clone())
            .filter(|n| n.to_lowercase().contains(&q.to_lowercase()))
            .collect()
    };
    let nothing = !q.is_empty() && found.is_empty() && sources.is_empty();
    let editing = EDITING.read().is_some();
    let selected = SELECTED.read().clone();
    rsx! {
        aside { class: "flow-side",
            input {
                class: "textfield flow-search", r#type: "search",
                placeholder: "find a channel, a source, a device…",
                value: "{query}",
                oninput: move |e| query.set(e.value()),
            }
            if !q.is_empty() {
                section { class: "flow-block",
                    if nothing { p { class: "dim-note", "nothing in the rig matches" } }
                    for name in sources {
                        {
                            let to = name.clone();
                            rsx! {
                                button { key: "{name}", class: "flow-hit",
                                    onclick: move |_| {
                                        *SELECTED.write() = Some(Selection::Source(to.clone()));
                                        query.set(String::new());
                                    },
                                    span { class: "flow-name", "{name}" }
                                    span { class: "flow-from", "source" }
                                }
                            }
                        }
                    }
                    PointList { points: found, on_pick: move |()| query.set(String::new()) }
                }
            } else if editing {
                SourceEditor {}
            } else if let Some(selection) = selected {
                PathInWords { selection }
            } else {
                Overview {}
            }
        }
    }
}

/// Channels as a list, each one a way to follow it (or to add it to the
/// source being edited).
#[component]
fn PointList(
    points: Vec<u32>,
    #[props(default = LIST)] limit: usize,
    on_pick: EventHandler<()>,
) -> Element {
    let rig = RIG.read();
    let more = points.len().saturating_sub(limit);
    let lines: Vec<(String, String, String)> = points
        .iter()
        .take(limit)
        .filter_map(|p| {
            let point = rig.graph.point(*p)?;
            let place = rig.graph.place(*p);
            let title = point.title();
            Some(if title.is_empty() {
                (point.id.clone(), place, String::new())
            } else {
                (point.id.clone(), title.to_owned(), place)
            })
        })
        .collect();
    rsx! {
        for (id, main, rest) in lines {
            {
                let to = id.clone();
                rsx! {
                    button { key: "{id}", class: "flow-hit", title: "{id}",
                        onclick: move |_| {
                            super::pick(&to);
                            on_pick.call(());
                        },
                        span { class: "flow-name", "{main}" }
                        span { class: "flow-from", "{rest}" }
                    }
                }
            }
        }
        if more > 0 { p { class: "dim-note", "+ {more} more" } }
    }
}

/// Nothing selected: what is wrong, and what the picture leaves out.
#[component]
fn Overview() -> Element {
    let rig = RIG.read();
    let broken = by_reason(&rig.graph);
    let total: usize = broken.values().map(Vec::len).sum();
    let blind: Vec<(String, String)> = rig
        .graph
        .devices
        .iter()
        .filter(|d| !d.note.is_empty())
        .map(|d| (d.name.clone(), d.note.clone()))
        .collect();
    let notes = rig.graph.notes.clone();
    rsx! {
        if rig.graph.sources.is_empty() {
            section { class: "flow-block",
                h3 { class: "section-label", "Sources" }
                p { class: "dim-note",
                    "Name what you're recording: \"Acoustic guitar\" is its two mics and its DI. "
                    "Its colour then follows them through the whole rig."
                }
            }
        }
        section { class: "flow-block",
            h3 { class: "section-label",
                if total == 0 { "Nothing broken" } else { "Broken connections ({total})" }
            }
            for (why, points) in broken {
                div { key: "{why}", class: "flow-why",
                    p { class: "flow-reason", "{why} ({points.len()})" }
                    PointList { points, limit: BROKEN, on_pick: move |()| {} }
                }
            }
        }
        if !blind.is_empty() || !notes.is_empty() {
            section { class: "flow-block",
                h3 { class: "section-label", "Not in the picture" }
                for n in notes { p { key: "{n}", class: "dim-note", "{n}" } }
                for (name, note) in blind {
                    p { key: "{name}", class: "dim-note", b { "{name}" } ": {note}" }
                }
            }
        }
    }
}

/// The broken connections, by what is wrong, with the channels each one
/// leaves silent.
fn by_reason(graph: &FlowGraph) -> BTreeMap<String, Vec<u32>> {
    let mut out: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for e in faults(graph) {
        out.entry(e.stopped.clone()).or_default().push(e.to);
    }
    out
}

/// What stops the signal on a path: `(channel, why)`, faults first.
fn stops(graph: &FlowGraph, path: &Trace) -> Vec<(u32, String, bool)> {
    let mut out: Vec<(u32, String, bool)> = path
        .edges
        .iter()
        .filter_map(|i| graph.edges.get(usize::try_from(*i).ok()?))
        .filter(|e| !e.stopped.is_empty())
        .map(|e| {
            (
                if e.broken { e.to } else { e.from },
                e.stopped.clone(),
                e.broken,
            )
        })
        .collect();
    out.sort_by_key(|(p, _, broken)| (!broken, *p));
    out.dedup();
    out
}

#[component]
fn PathInWords(selection: Selection) -> Element {
    let rig = RIG.read();
    let (up, down) = rig.follow(&selection);
    let starts = rig.starts(&selection);
    let ends_of = |t: &Trace, way| -> Vec<u32> {
        ends(&rig.index, t, way)
            .into_iter()
            .filter(|p| !starts.contains(p))
            .collect()
    };
    let from = ends_of(&up, Direction::Up);
    let to = ends_of(&down, Direction::Down);
    let stops = stops(&rig.graph, &up.clone().merged(down.clone()));
    rsx! {
        section { class: "flow-block",
            match &selection {
                Selection::Source(name) => rsx! { SourceHead { name: name.clone() } },
                Selection::Point(id) => rsx! { PointHead { id: id.clone() } },
            }
        }
        if !stops.is_empty() {
            section { class: "flow-block",
                h3 { class: "section-label", "Stops on the way ({stops.len()})" }
                for (p, why, broken) in stops.iter().take(LIST).cloned() {
                    p { key: "{p}{why}", class: if broken { "flow-stop broken" } else { "flow-stop" },
                        span { class: "flow-name", "{rig.graph.place(p)}" }
                        span { class: "flow-from", "{why}" }
                    }
                }
                if stops.len() > LIST { p { class: "dim-note", "+ {stops.len() - LIST} more" } }
            }
        }
        section { class: "flow-block",
            h3 { class: "section-label", "Starts at ({from.len()})" }
            if from.is_empty() { p { class: "dim-note", "here: nothing Patchbay can see feeds it" } }
            PointList { points: from, on_pick: move |()| {} }
        }
        section { class: "flow-block",
            h3 { class: "section-label", "Ends up at ({to.len()})" }
            if to.is_empty() { p { class: "dim-note", "nowhere: nothing takes it from here" } }
            PointList { points: to, on_pick: move |()| {} }
        }
    }
}

#[component]
fn PointHead(id: String) -> Element {
    let rig = RIG.read();
    let Some(at) = rig.graph.index_of(&id) else {
        return rsx! { p { class: "dim-note", "{id} is not in the rig right now" } };
    };
    let title = rig
        .graph
        .point(at)
        .map(|p| p.title().to_owned())
        .unwrap_or_default();
    let place = rig.graph.place(at);
    let carries: Vec<(String, String)> = carried_names(&rig, at);
    rsx! {
        h2 { class: "flow-heading", if title.is_empty() { "{place}" } else { "{title}" } }
        if !title.is_empty() { p { class: "dim-note", "{place}" } }
        for (color, name) in carries {
            {
                let to = name.clone();
                rsx! {
                    button { key: "{name}", class: "chip flow-carries {color}",
                        onclick: move |_| select(Selection::Source(to.clone())),
                        span { class: "flow-dot {color}" }
                        "{name}"
                    }
                }
            }
        }
    }
}

fn carried_names(rig: &Rig, at: u32) -> Vec<(String, String)> {
    rig.carried
        .get(&at)
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let source = rig.graph.sources.get(usize::try_from(*s).ok()?)?;
            Some((color_class(&rig.graph, *s), source.name.clone()))
        })
        .collect()
}

#[component]
fn SourceHead(name: String) -> Element {
    let handle = state::use_patchbay();
    let rig = RIG.read();
    let Some(source) = rig.graph.source(&name).cloned() else {
        return rsx! { p { class: "dim-note", "there is no source called {name} any more" } };
    };
    let n = source.members.len();
    let edit = source.clone();
    rsx! {
        h2 { class: "flow-heading", "{source.name}" }
        p { class: "dim-note", if n == 1 { "1 channel" } else { "{n} channels" } }
        div { class: "flow-actions",
            button { class: "chip",
                onclick: move |_| *EDITING.write() = Some((edit.clone(), edit.name.clone())),
                "edit"
            }
            ConfirmButton {
                label: "delete".to_owned(),
                armed_label: "sure?".to_owned(),
                on_confirm: move |()| {
                    let handle = handle.clone();
                    let name = name.clone();
                    spawn_forever(async move {
                        match handle.0.delete_source(name.clone()).await {
                            Ok(()) => *SELECTED.write() = None,
                            Err(e) => *ERROR.write() = format!("delete source '{name}': {e}"),
                        }
                        refresh(&handle, false).await;
                    });
                },
            }
        }
    }
}

/// Name a source, say what each of its channels is, save it.
#[component]
fn SourceEditor() -> Element {
    let handle = state::use_patchbay();
    let Some((source, was)) = EDITING.read().clone() else {
        return rsx! {};
    };
    let rig = RIG.read();
    let lines: Vec<(usize, String, String, String)> = source
        .members
        .iter()
        .enumerate()
        .map(|(n, m)| {
            let label = rig.graph.index_of(&m.point).map_or_else(
                || m.point.clone(),
                |p| {
                    let title = rig.graph.point(p).map_or("", |p| p.title());
                    let place = rig.graph.place(p);
                    if title.is_empty() {
                        place
                    } else {
                        format!("{title} · {place}")
                    }
                },
            );
            (n, m.point.clone(), m.role.clone(), label)
        })
        .collect();
    let ready = !source.name.trim().is_empty() && !source.members.is_empty();
    let save = move |_| {
        let Some((source, was)) = EDITING.peek().clone() else {
            return;
        };
        let handle = handle.clone();
        spawn_forever(async move {
            save_source(&handle, source, &was).await;
        });
    };
    rsx! {
        section { class: "flow-block",
            h3 { class: "section-label", if was.is_empty() { "New source" } else { "Edit source" } }
            input {
                class: "textfield", placeholder: "Acoustic guitar", value: "{source.name}",
                oninput: move |e| edit(|s| s.name = e.value()),
            }
            div { class: "flow-colors",
                for c in 0..SignalSource::COLORS {
                    button {
                        key: "{c}",
                        class: if source.color == c { "flow-color on src-{c}" } else { "flow-color src-{c}" },
                        title: "colour {c + 1}",
                        onclick: move |_| edit(|s| s.color = c),
                    }
                }
            }
            if lines.is_empty() {
                p { class: "dim-note",
                    "Click its channels in the picture: each mic and DI, where it enters the rig. "
                    "Open a card to see all of its channels."
                }
            }
            for (n, point, role, label) in lines {
                div { key: "{point}", class: "flow-member",
                    input {
                        class: "textfield flow-role", placeholder: "Mic L, DI…", value: "{role}",
                        oninput: move |e| edit(|s| {
                            if let Some(m) = s.members.get_mut(n) {
                                m.role = e.value();
                            }
                        }),
                    }
                    span { class: "flow-from", title: "{point}", "{label}" }
                    button { class: "chip", title: "take it out",
                        onclick: move |_| edit(|s| {
                            if n < s.members.len() {
                                s.members.remove(n);
                            }
                        }),
                        "✕"
                    }
                }
            }
            div { class: "flow-actions",
                button { class: "chip primary", disabled: !ready, onclick: save, "save" }
                button { class: "chip", onclick: move |_| *EDITING.write() = None, "cancel" }
            }
        }
    }
}

fn edit(change: impl FnOnce(&mut SignalSource)) {
    if let Some((source, _)) = EDITING.write().as_mut() {
        change(source);
    }
}

/// Save, and when it was renamed, drop it under its old name: only once
/// the new one is stored, so a failure never loses it.
async fn save_source(handle: &state::PatchbayHandle, source: SignalSource, was: &str) {
    match handle.0.save_source(source).await {
        Ok(saved) => {
            if !was.is_empty()
                && !was.eq_ignore_ascii_case(&saved.name)
                && let Err(e) = handle.0.delete_source(was.to_owned()).await
            {
                *ERROR.write() = format!("'{was}' is still there under its old name: {e}");
            }
            *EDITING.write() = None;
            *SELECTED.write() = Some(Selection::Source(saved.name));
        }
        Err(e) => *ERROR.write() = format!("save source: {e}"),
    }
    refresh(handle, false).await;
}
