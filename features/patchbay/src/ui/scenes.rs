//! Scenes — everything Patchbay can save and put back, in one place.
//!
//! The rig's state lives in four different places, each with its own
//! store and its own restore rules, and they were each buried in the
//! view that happened to own them:
//!
//! - **routing presets** — `PipeWire` links, by name
//! - **device snapshots** — a console's writable params and crosspoints
//! - **the Dante snapshot** — every reachable device's subscriptions
//! - **mixes** — saved and supervised continuously, so they need no
//!   restore button; they are listed here for completeness and edited
//!   in Mixes.
//!
//! - **rig scenes** — all of the above (bar Dante and mixes) plus the
//!   clock, buses and routes under one name, recalled in order
//!
//! Restores that write to hardware are never automatic and never
//! one-click: a device snapshot is diffed first and shows exactly what
//! it would change, and a rig scene is recalled only from its diff.

use std::collections::BTreeSet;

use crate::proto::{
    DanteDeviceConfig, DeviceLinkState, DeviceSnapshotInfo, DeviceSummary, MixView,
    SceneChangeStatus, SceneInfo, SceneRecall, SceneReport, SceneSave,
};
use dioxus::core::spawn_forever;
use dioxus::prelude::*;

use crate::ui::state::{self, PatchbayHandle};
use crate::ui::ui::{ConfirmButton, ErrorBar};

static SCENES: GlobalSignal<Vec<SceneInfo>> = Signal::global(Vec::new);
/// Devices a scene can capture (online, not the `PipeWire` graph itself).
static CAPTURABLE: GlobalSignal<Vec<DeviceSummary>> = Signal::global(Vec::new);
/// The last scene diff (or recall) and whether it planned disruptive
/// changes as allowed — the confirmation shows exactly this.
static PENDING: GlobalSignal<Option<(SceneReport, bool)>> = Signal::global(|| None);
static SNAPSHOTS: GlobalSignal<Vec<DeviceSnapshotInfo>> = Signal::global(Vec::new);
static DANTE_SAVED: GlobalSignal<Vec<DanteDeviceConfig>> = Signal::global(Vec::new);
static MIXES: GlobalSignal<Vec<MixView>> = Signal::global(Vec::new);
static ERROR: GlobalSignal<String> = Signal::global(String::new);
/// Last thing that happened, for the line under the buttons.
static NOTE: GlobalSignal<String> = Signal::global(String::new);
/// A hardware write is running — the Dante buttons take seconds.
static BUSY: GlobalSignal<bool> = Signal::global(|| false);

/// Forget the previous engine's saved states (see `hosts::reset`).
pub fn reset() {
    SCENES.write().clear();
    CAPTURABLE.write().clear();
    *PENDING.write() = None;
    SNAPSHOTS.write().clear();
    DANTE_SAVED.write().clear();
    MIXES.write().clear();
    ERROR.write().clear();
    NOTE.write().clear();
    *BUSY.write() = false;
}

async fn refresh(handle: &PatchbayHandle) {
    let (snaps, dante, mixes, scenes, devices) = futures_util::join!(
        handle.0.list_device_snapshots(),
        handle.0.dante_config(),
        handle.0.list_mixes(),
        handle.0.list_scenes(),
        handle.0.list_devices(),
    );
    if let Ok(s) = scenes
        && *SCENES.peek() != s
    {
        *SCENES.write() = s;
    }
    if let Ok(d) = devices {
        let d: Vec<DeviceSummary> = d.into_iter().filter(capturable).collect();
        if *CAPTURABLE.peek() != d {
            *CAPTURABLE.write() = d;
        }
    }
    if let Ok(s) = snaps
        && *SNAPSHOTS.peek() != s
    {
        *SNAPSHOTS.write() = s;
    }
    if let Ok(d) = dante
        && *DANTE_SAVED.peek() != d
    {
        *DANTE_SAVED.write() = d;
    }
    if let Ok(m) = mixes
        && *MIXES.peek() != m
    {
        *MIXES.write() = m;
    }
}

/// Whether a scene can snapshot `device`: online, and a console rather
/// than the graph itself (whose state is the scene's links).
fn capturable(device: &DeviceSummary) -> bool {
    device.state == DeviceLinkState::Online && device.kind != "system-audio"
}

/// When a snapshot was taken, in words.
fn taken_ago(created: u64, now: u64) -> String {
    let secs = now.saturating_sub(created);
    if created == 0 {
        return String::new();
    }
    let mins = secs / 60;
    let hours = mins / 60;
    let days = hours / 24;
    if days > 0 {
        format!("{days}d ago")
    } else if hours > 0 {
        format!("{hours}h ago")
    } else if mins > 0 {
        format!("{mins}m ago")
    } else {
        "just now".to_owned()
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[component]
pub fn ScenesView() -> Element {
    let handle = state::use_patchbay();
    let load = handle;
    use_future(move || {
        let handle = load.clone();
        async move {
            loop {
                refresh(&handle).await;
                state::sleep_secs(5).await;
            }
        }
    });

    let error = ERROR.read().clone();
    let note = NOTE.read().clone();

    rsx! {
        div { class: "view-head",
            span { class: "view-title", "Scenes" }
            span { class: "view-sub",
                if crate::ui::hosts::multi_host() {
                    "what {crate::ui::hosts::live_name()} can save and put back — every device on it"
                } else {
                    "what Patchbay can save and put back — every device"
                }
            }
        }
        ErrorBar { message: error, on_dismiss: move |()| ERROR.write().clear() }
        div { class: "view-body scenes-body",
            if !note.is_empty() {
                p { class: "scenes-note", "{note}" }
            }
            RigScenes {}
            DeviceSnapshots {}
            DanteSnapshot {}
            section { class: "settings-section",
                h3 { class: "section-label", "Routing presets" }
                p { class: "dim-note",
                    "Saved sets of graph connections, matched by name so they survive the "
                    "devices being renumbered."
                }
                crate::ui::panels::PresetsPanel {}
            }
            MixList {}
        }
    }
}

/// Diff `name` (dry run) and keep the report for the confirmation.
fn diff_scene(handle: PatchbayHandle, name: String, allow_disruptive: bool) {
    spawn_forever(async move {
        let recall = SceneRecall {
            only: Vec::new(),
            dry_run: true,
            allow_disruptive,
        };
        match handle.0.recall_scene(name.clone(), recall).await {
            Ok(r) => *PENDING.write() = Some((r, allow_disruptive)),
            Err(e) => *ERROR.write() = format!("diff scene '{name}': {e}"),
        }
    });
}

/// Rig scenes: save the whole rig, diff a scene, recall it from its diff.
#[component]
fn RigScenes() -> Element {
    let handle = state::use_patchbay();
    let scenes = SCENES.read().clone();
    let devices = CAPTURABLE.read().clone();
    let busy = *BUSY.read();
    let mut name = use_signal(String::new);
    let mut picked = use_signal(BTreeSet::<String>::new);

    let save = {
        let handle = handle.clone();
        move |_| {
            let scene = name.peek().trim().to_owned();
            if scene.is_empty() {
                return;
            }
            let req = SceneSave {
                name: scene.clone(),
                capture: picked.peek().iter().cloned().collect(),
                ..SceneSave::default()
            };
            let handle = handle.clone();
            *BUSY.write() = true;
            spawn_forever(async move {
                match handle.0.save_scene(req).await {
                    Ok(info) => {
                        *NOTE.write() = format!(
                            "saved scene '{}' ({} device snapshot(s))",
                            info.name,
                            info.devices.len()
                        );
                    }
                    Err(e) => *ERROR.write() = format!("save scene '{scene}': {e}"),
                }
                *BUSY.write() = false;
                refresh(&handle).await;
            });
            name.set(String::new());
        }
    };

    rsx! {
        section { class: "settings-section",
            h3 { class: "section-label", "Rig scenes" }
            p { class: "dim-note",
                "The graph clock, a snapshot of each chosen device, the input buses, the named "
                "routes and the links, under one name. Recall puts them back in that order and "
                "writes only what differs; diff first, and confirm from the diff. Disruptive "
                "params (phantom power, hard mutes, line-out master) and removing links are "
                "skipped unless you include them."
            }
            div { class: "setting-row",
                input {
                    placeholder: "scene name…",
                    value: "{name}",
                    oninput: move |e| name.set(e.value()),
                }
                for d in devices {
                    {
                        let id = d.name.clone();
                        let on = picked.read().contains(&id);
                        rsx! {
                            button {
                                key: "{d.id}",
                                class: if on { "chip active" } else { "chip" },
                                title: "capture a snapshot of {d.name} into the scene",
                                onclick: move |_| {
                                    let mut set = picked.write();
                                    if !set.remove(&id) {
                                        set.insert(id.clone());
                                    }
                                },
                                "{d.name}"
                            }
                        }
                    }
                }
                button { class: "chip", disabled: busy, onclick: save,
                    if busy { "working…" } else { "save rig" }
                }
            }
            if scenes.is_empty() {
                p { class: "dim-note",
                    "None yet. Name one above, or `patchbay scene save <name> --devices galaxy32`."
                }
            }
            for s in scenes {
                {
                    let handle = handle.clone();
                    let del_handle = handle.clone();
                    let scene = s.name.clone();
                    let del_name = s.name.clone();
                    let sections: Vec<&str> = s.sections.iter().map(|x| x.as_str()).collect();
                    let sections = sections.join(" · ");
                    rsx! {
                        div { class: "setting-row", key: "{s.name}",
                            div { class: "setting-text",
                                span { class: "setting-title", "{s.name}" }
                                span { class: "dim-note",
                                    "{sections}"
                                    if !s.devices.is_empty() { " · devices: {s.devices.join(\", \")}" }
                                }
                            }
                            button { class: "chip", disabled: busy,
                                onclick: move |_| diff_scene(handle.clone(), scene.clone(), false),
                                "diff"
                            }
                            ConfirmButton {
                                label: "delete".to_owned(),
                                armed_label: "sure?".to_owned(),
                                on_confirm: move |()| {
                                    let handle = del_handle.clone();
                                    let name = del_name.clone();
                                    spawn_forever(async move {
                                        match handle.0.delete_scene(name.clone()).await {
                                            Ok(()) => {
                                                *NOTE.write() = format!("deleted scene '{name}'");
                                                if PENDING.peek().as_ref().is_some_and(|(r, _)| r.scene == name) {
                                                    *PENDING.write() = None;
                                                }
                                                refresh(&handle).await;
                                            }
                                            Err(e) => *ERROR.write() = format!("delete scene '{name}': {e}"),
                                        }
                                    });
                                },
                            }
                        }
                    }
                }
            }
            SceneDiff {}
        }
    }
}

/// The last diff, and the recall it confirms. Recall sends exactly the
/// options the diff was planned with.
#[component]
fn SceneDiff() -> Element {
    let handle = state::use_patchbay();
    let Some((report, allowed)) = PENDING.read().clone() else {
        return rsx! {};
    };
    let busy = *BUSY.read();
    let planned = report.count(SceneChangeStatus::Planned);
    let skipped = report.count(SceneChangeStatus::SkippedDisruptive);
    let scene = report.scene.clone();
    let title = if report.dry_run {
        format!("Recalling '{scene}' would change {planned} thing(s)")
    } else {
        format!("Recalled '{scene}'")
    };
    let recall = {
        let handle = handle.clone();
        let scene = scene.clone();
        move |()| {
            let handle = handle.clone();
            let scene = scene.clone();
            *BUSY.write() = true;
            spawn_forever(async move {
                let recall = SceneRecall {
                    only: Vec::new(),
                    dry_run: false,
                    allow_disruptive: allowed,
                };
                match handle.0.recall_scene(scene.clone(), recall).await {
                    Ok(r) => {
                        *NOTE.write() = r.failed().map_or_else(
                            || format!("recalled '{scene}'"),
                            |f| format!("recall of '{scene}' stopped at {}", f.section),
                        );
                        *PENDING.write() = Some((r, allowed));
                    }
                    Err(e) => *ERROR.write() = format!("recall scene '{scene}': {e}"),
                }
                *BUSY.write() = false;
                refresh(&handle).await;
            });
        }
    };

    rsx! {
        div { class: "scene-diff",
            div { class: "setting-row",
                div { class: "setting-text",
                    span { class: "setting-title", "{title}" }
                    if skipped > 0 {
                        span { class: "dim-note", "{skipped} disruptive change(s) skipped" }
                    }
                }
                if report.dry_run && (skipped > 0 || allowed) {
                    button { class: "chip",
                        onclick: {
                            let handle = handle.clone();
                            let scene = scene.clone();
                            move |_| diff_scene(handle.clone(), scene.clone(), !allowed)
                        },
                        if allowed { "leave disruptive out" } else { "include disruptive" }
                    }
                }
                if report.dry_run && planned > 0 {
                    ConfirmButton {
                        label: "recall".to_owned(),
                        armed_label: if busy { "working…".to_owned() } else { "write to rig?".to_owned() },
                        on_confirm: recall,
                    }
                }
                button { class: "chip", onclick: move |_| *PENDING.write() = None, "close" }
            }
            for s in report.sections {
                div { class: "scene-section", key: "{s.section}",
                    span { class: "setting-title",
                        "{s.section}: {s.state.label()} · {s.unchanged} unchanged"
                    }
                    for (i, c) in s.changes.iter().enumerate() {
                        p { class: "dim-note", key: "{i}",
                            "{c.status.label()} {c.item}: {c.current} → {c.target}"
                            if !c.error.is_empty() { " ({c.error})" }
                        }
                    }
                    if !s.error.is_empty() {
                        p { class: "dim-note", "error: {s.error}" }
                    }
                    if !s.note.is_empty() {
                        p { class: "dim-note", "{s.note}" }
                    }
                }
            }
        }
    }
}

/// Saved console states: diff first, then write only the differences.
#[component]
fn DeviceSnapshots() -> Element {
    let handle = state::use_patchbay();
    let snapshots = SNAPSHOTS.read().clone();
    let now = now_secs();
    rsx! {
        section { class: "settings-section",
            h3 { class: "section-label", "Device snapshots" }
            p { class: "dim-note",
                "A console's writable parameters and crosspoints, saved by path. Restoring "
                "reads the device first and writes only what differs — preview it on the "
                "device's own page, where the planned changes are listed before anything is "
                "sent."
            }
            if snapshots.is_empty() {
                p { class: "dim-note",
                    "None yet. Take one from a device's Inspector, or with "
                    "`patchbay device snapshot save <device> <name>`."
                }
            }
            for s in snapshots {
                {
                    let handle = handle.clone();
                    let name = s.name.clone();
                    let ago = taken_ago(s.created, now);
                    rsx! {
                        div { class: "setting-row", key: "{s.name}",
                            div { class: "setting-text",
                                span { class: "setting-title", "{s.name}" }
                                span { class: "dim-note",
                                    "{s.device} · {s.params} params · {s.routes} crosspoints"
                                    if !ago.is_empty() { " · {ago}" }
                                }
                            }
                            ConfirmButton {
                                label: "delete".to_owned(),
                                armed_label: "sure?".to_owned(),
                                on_confirm: move |()| {
                                    let handle = handle.clone();
                                    let name = name.clone();
                                    spawn_forever(async move {
                                        match handle.0.delete_device_snapshot(name.clone()).await {
                                            Ok(()) => {
                                                *NOTE.write() = format!("deleted snapshot '{name}'");
                                                refresh(&handle).await;
                                            }
                                            Err(e) => *ERROR.write() = format!("delete '{name}': {e}"),
                                        }
                                    });
                                },
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The Dante network's subscriptions, saved and re-applied over ARC.
#[component]
fn DanteSnapshot() -> Element {
    let handle = state::use_patchbay();
    let saved = DANTE_SAVED.read().clone();
    let busy = *BUSY.read();
    let subs: usize = saved.iter().map(|d| d.subscriptions.len()).sum();
    let summary = if saved.is_empty() {
        "Nothing saved".to_owned()
    } else {
        format!("{} device(s) · {subs} subscription(s)", saved.len())
    };

    let save = {
        let handle = handle.clone();
        move |_| {
            let handle = handle.clone();
            *BUSY.write() = true;
            spawn_forever(async move {
                match handle.0.save_dante_config().await {
                    Ok(n) => *NOTE.write() = format!("saved {n} Dante device(s)"),
                    Err(e) => *ERROR.write() = format!("save Dante config: {e}"),
                }
                *BUSY.write() = false;
                refresh(&handle).await;
            });
        }
    };

    rsx! {
        section { class: "settings-section",
            h3 { class: "section-label", "Dante network" }
            p { class: "dim-note",
                "Every reachable device's channel names and subscriptions. Applying writes to "
                "the hardware over ARC and is non-destructive: it sets what differs and never "
                "clears a subscription the snapshot doesn't mention."
            }
            div { class: "setting-row",
                div { class: "setting-text",
                    span { class: "setting-title", "{summary}" }
                    span { class: "dim-note", "Scanning the network takes a few seconds." }
                }
                button { class: "chip", disabled: busy, onclick: save,
                    if busy { "working…" } else { "save from network" }
                }
                if !saved.is_empty() {
                    ConfirmButton {
                        label: "apply to network".to_owned(),
                        armed_label: "write to hardware?".to_owned(),
                        on_confirm: move |()| {
                            let handle = handle.clone();
                            *BUSY.write() = true;
                            spawn_forever(async move {
                                match handle.0.apply_dante_config().await {
                                    Ok(n) => *NOTE.write() = format!("re-applied {n} subscription(s)"),
                                    Err(e) => *ERROR.write() = format!("apply Dante config: {e}"),
                                }
                                *BUSY.write() = false;
                                refresh(&handle).await;
                            });
                        },
                    }
                }
            }
        }
    }
}

/// Mixes are saved continuously; they are here so "what is saved" is a
/// complete answer, not so they can be restored.
#[component]
fn MixList() -> Element {
    let mixes = MIXES.read().clone();
    if mixes.is_empty() {
        return rsx! {};
    }
    rsx! {
        section { class: "settings-section",
            h3 { class: "section-label", "Mixes" }
            p { class: "dim-note",
                "Saved as you edit them and kept running by the supervisor — nothing to "
                "restore. Edit them in Mixes."
            }
            for m in mixes {
                div { class: "setting-row", key: "{m.config.name}",
                    div { class: "setting-text",
                        span { class: "setting-title", "{m.config.name}" }
                        span { class: "dim-note",
                            "{m.config.sources.len()} source(s) → {m.config.outputs.len()} output(s)"
                        }
                    }
                    span {
                        class: if m.running { "mix-badge live" } else { "mix-badge off" },
                        if m.running { "running" } else { "stopped" }
                    }
                }
            }
        }
    }
}
