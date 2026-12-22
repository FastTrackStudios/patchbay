//! Devices view — external hardware (Antelope Galaxy32, Yamaha TF, …)
//! through the generic device model.
//!
//! Left: the device's params grouped into sections by path prefix
//! (`mixer/1`, `monitor`, `trim`, …); each row is one parent path, so a
//! Galaxy32 mixer strip (`mixer/1/strip/16/{level,pan,mute,solo,send}`)
//! renders as a fader row. Right: the router as a crosspoint grid (one
//! output group × one source group at a time, `DanteGrid` style) and
//! named snapshots with a diff preview before any restore.
//!
//! Everything goes through `PatchbayService` (`patchbay-proto` only), so
//! it runs the same in the desktop shell and the wasm remote. Writes are
//! answered with the device's read-back, which is what the view shows.

use std::collections::{BTreeMap, HashSet};

use crate::proto::{
    DeviceChannel, DeviceEventKind, DeviceEventWire, DeviceLinkState, DeviceParamKind,
    DeviceParamValue, DeviceRestoreReport, DeviceRestoreStatus, DeviceSnapshotInfo, DeviceSummary,
    DeviceView, ParamView, source_label,
};
use dioxus::prelude::*;

pub mod console;
mod core_audio;
mod meters;
pub(crate) mod strip;

use crate::ui::state::{self, PatchbayHandle};
use crate::ui::ui::{
    Choice, ChoiceOption, EmptyState, ErrorBar, Slider, Status, StatusDot, TextField,
};

// ─── State ──────────────────────────────────────────────────────────────

static DEVICES: GlobalSignal<Vec<DeviceSummary>> = Signal::global(Vec::new);
/// Selected device (full id, or config name while unidentified).
static SELECTED: GlobalSignal<Option<String>> = Signal::global(|| None);
/// Last full read of the selected device.
static VIEW: GlobalSignal<Option<DeviceView>> = Signal::global(|| None);
static SNAPSHOTS: GlobalSignal<Vec<DeviceSnapshotInfo>> = Signal::global(Vec::new);
/// Last diff / restore report.
static REPORT: GlobalSignal<Option<DeviceRestoreReport>> = Signal::global(|| None);
static ERROR: GlobalSignal<String> = Signal::global(String::new);
static LOADING: GlobalSignal<bool> = Signal::global(|| false);
/// Bumped by events that need a full re-read (online, snapshot replaced).
static STALE: GlobalSignal<u64> = Signal::global(|| 0);
/// Unlocks writes to params flagged disruptive (clock, scene recall).
static ALLOW_DISRUPTIVE: GlobalSignal<bool> = Signal::global(|| false);
static FILTER: GlobalSignal<String> = Signal::global(String::new);
static OPEN_SECTIONS: GlobalSignal<HashSet<String>> = Signal::global(HashSet::new);
static OUT_GROUP: GlobalSignal<String> = Signal::global(String::new);
static SRC_GROUP: GlobalSignal<String> = Signal::global(String::new);
static SNAP_NAME: GlobalSignal<String> = Signal::global(String::new);
static SNAP_INCLUDE: GlobalSignal<String> = Signal::global(String::new);

/// Fold one device event into the view (call from the shell's
/// `device_events` subscription).
pub fn apply_device_event(ev: &DeviceEventWire) {
    match &ev.event {
        DeviceEventKind::Online | DeviceEventKind::Offline => {
            let online = matches!(ev.event, DeviceEventKind::Online);
            for d in DEVICES.write().iter_mut().filter(|d| d.id == ev.device) {
                d.state = if online {
                    DeviceLinkState::Online
                } else {
                    DeviceLinkState::Offline
                };
            }
            bump_stale();
        }
        DeviceEventKind::SnapshotReplaced => bump_stale(),
        DeviceEventKind::ParamChanged { path, value } => {
            let mut view = VIEW.write();
            if let Some(v) = view.as_mut().filter(|v| v.summary.id == ev.device)
                && let Some(p) = v.params.iter_mut().find(|p| &p.path == path)
            {
                p.value = value.clone();
            }
        }
        DeviceEventKind::RouteChanged { crosspoint } => {
            let mut view = VIEW.write();
            if let Some(v) = view.as_mut().filter(|v| v.summary.id == ev.device)
                && let Some(c) = v.routes.iter_mut().find(|c| c.output == crosspoint.output)
            {
                c.source.clone_from(&crosspoint.source);
            }
        }
    }
}

/// Human word for a link state (chip tooltip).
const fn state_label(s: DeviceLinkState) -> &'static str {
    match s {
        DeviceLinkState::Connecting => "connecting",
        DeviceLinkState::Online => "online",
        DeviceLinkState::Offline => "offline",
        DeviceLinkState::Disabled => "disabled",
        DeviceLinkState::Searching => "searching",
        DeviceLinkState::NotFound => "not found",
    }
}

/// Forget the previous engine's devices (see `hosts::reset`). A device
/// the switch asked for is selected up front, so the first poll loads it.
pub fn reset() {
    DEVICES.write().clear();
    *SELECTED.write() = crate::ui::hosts::PENDING_DEVICE.write().take();
    *VIEW.write() = None;
    SNAPSHOTS.write().clear();
    *REPORT.write() = None;
    ERROR.write().clear();
    *LOADING.write() = false;
    OUT_GROUP.write().clear();
    SRC_GROUP.write().clear();
    OPEN_SECTIONS.write().clear();
    *CONTEXT_MENU.write() = false;
}

fn bump_stale() {
    let mut s = STALE.write();
    *s = s.wrapping_add(1);
}

pub fn device_key(d: &DeviceSummary) -> String {
    if d.id.is_empty() {
        d.name.clone()
    } else {
        d.id.clone()
    }
}

async fn refresh_list(handle: &PatchbayHandle) {
    let (list, snaps) =
        futures_util::join!(handle.0.list_devices(), handle.0.list_device_snapshots());
    match list {
        Ok(list) => {
            if SELECTED.peek().is_none()
                && let Some(first) = list.iter().find(|d| d.state == DeviceLinkState::Online)
            {
                *SELECTED.write() = Some(device_key(first));
            }
            if *DEVICES.peek() != list {
                *DEVICES.write() = list;
            }
        }
        Err(e) => *ERROR.write() = format!("list devices: {e}"),
    }
    if let Ok(snaps) = snaps {
        *SNAPSHOTS.write() = snaps;
    }
}

async fn load_selected(handle: &PatchbayHandle) {
    let Some(id) = SELECTED.peek().clone() else {
        return;
    };
    if !loads_a_view() {
        return;
    }
    *LOADING.write() = true;
    match handle.0.device(id).await {
        Ok(v) => {
            if OUT_GROUP.peek().is_empty()
                && let Some(g) = v.outputs.first()
            {
                OUT_GROUP.write().clone_from(&g.id);
            }
            *VIEW.write() = Some(v);
            ERROR.write().clear();
        }
        Err(e) => {
            *VIEW.write() = None;
            *ERROR.write() = e.to_string();
        }
    }
    *LOADING.write() = false;
}

/// What a family's console writes with: [`ParamWriter::set`], a param
/// on the device it was drawn for. The family's whole write contract; it
/// gets no wider handle on the window's state.
#[derive(Clone)]
pub struct ParamWriter {
    handle: PatchbayHandle,
    /// The device the console was drawn for, when this writer was made
    /// (each render makes a fresh one).
    device: Option<String>,
}

impl ParamWriter {
    /// Write `path` on the device this writer was drawn for; the value the
    /// device confirms goes into the view, an error to the page's error
    /// bar. A write that runs after the page moved to another device (a
    /// timer, a deferred commit) is dropped: it never lands on the device
    /// now shown.
    pub fn set(&self, path: String, value: DeviceParamValue) {
        let shown = VIEW.peek().as_ref().map(|v| v.summary.id.clone());
        if shown.is_none() || shown != self.device {
            tracing::debug!(
                path = %path,
                "patchbay: a console's write for a device no longer shown was dropped"
            );
            return;
        }
        set_param(self.handle.clone(), path, value);
    }
}

/// A device family's own RPC section on the engine this window shows,
/// as its views see it.
#[derive(Clone)]
pub enum FamilyLane<C> {
    /// The section's client.
    Ready(C),
    /// The engine shown has no family of this kind: a joined engine (a
    /// phone looking at another machine, or a machine without the
    /// extension) that doesn't run it. The view says so; nothing to
    /// retry.
    NotHere,
    /// It has the family, and the lane could not be opened.
    Failed(String),
}

/// The section of family `kind` on the engine this window shows.
///
/// `C` is its service's client. `None` while it is asked, then
/// [`FamilyLane`]. Keyed by the kind the views are registered for, so a
/// phone, which runs no families, still draws another machine's family
/// through its lane. A hook: call it in the component's body. Another
/// engine (the switcher) is another scope, so the lane follows the
/// engine.
#[must_use]
pub fn use_family_lane<C: crate::lanes::LaneClient>(kind: &'static str) -> Resource<FamilyLane<C>> {
    let lanes = use_context::<crate::ui::hosts::SectionLanes>();
    let handle = state::use_patchbay();
    use_resource(move || {
        let lanes = lanes.clone();
        let handle = handle.clone();
        async move {
            match handle.0.families().await {
                Ok(families) if !families.iter().any(|f| f.kind == kind) => {
                    return FamilyLane::NotHere;
                }
                Ok(_) => {}
                Err(e) => return FamilyLane::Failed(format!("families: {e}")),
            }
            lanes
                .0
                .open::<C>()
                .await
                .map_or_else(FamilyLane::Failed, FamilyLane::Ready)
        }
    })
}

/// A [`ParamWriter`] for a console, for the device shown as it draws (a
/// hook: call it in the component's body, use the writer in its event
/// handlers).
#[must_use]
pub fn use_param_writer() -> ParamWriter {
    ParamWriter {
        handle: state::use_patchbay(),
        device: VIEW.read().as_ref().map(|v| v.summary.id.clone()),
    }
}

/// Write `path` on the device the page shows, and put the value it
/// confirms into the view (an error goes to the page's error bar).
pub(crate) fn set_param(handle: PatchbayHandle, path: String, value: DeviceParamValue) {
    let Some(id) = VIEW.peek().as_ref().map(|v| v.summary.id.clone()) else {
        return;
    };
    let allow = *ALLOW_DISRUPTIVE.peek();
    spawn(async move {
        match handle
            .0
            .set_device_param(id, path.clone(), value, allow)
            .await
        {
            Ok(p) => {
                let mut view = VIEW.write();
                if let Some(slot) = view
                    .as_mut()
                    .and_then(|v| v.params.iter_mut().find(|x| x.path == p.path))
                {
                    *slot = p;
                }
                ERROR.write().clear();
            }
            Err(e) => *ERROR.write() = format!("{path}: {e}"),
        }
    });
}

fn set_route(handle: PatchbayHandle, output: DeviceChannel, source: Option<DeviceChannel>) {
    let Some(id) = VIEW.peek().as_ref().map(|v| v.summary.id.clone()) else {
        return;
    };
    spawn(async move {
        match handle.0.set_device_route(id, output.clone(), source).await {
            Ok(cp) => {
                let mut view = VIEW.write();
                if let Some(c) = view
                    .as_mut()
                    .and_then(|v| v.routes.iter_mut().find(|c| c.output == cp.output))
                {
                    c.source = cp.source;
                }
                ERROR.write().clear();
            }
            Err(e) => *ERROR.write() = format!("route {}: {e}", output.label()),
        }
    });
}

// ─── Grouping ───────────────────────────────────────────────────────────

/// An enum param's options as dropdown entries, valued by index (what
/// the device takes).
#[must_use]
pub fn indexed(options: &[String]) -> Vec<ChoiceOption> {
    options
        .iter()
        .enumerate()
        .map(|(i, o)| ChoiceOption::new(i.to_string(), o.clone()))
        .collect()
}

/// The index (as a dropdown value) of the option labelled `label`.
#[must_use]
pub fn index_of(options: &[String], label: &str) -> String {
    options
        .iter()
        .position(|o| o == label)
        .map(|i| i.to_string())
        .unwrap_or_default()
}

/// Section key: first segment, plus the second when it is an index
/// (`mixer/1`, `in/3`), so a section is one mixer / one channel.
fn section_of(path: &str) -> String {
    let mut it = path.split('/');
    let first = it.next().unwrap_or_default();
    let second = it.next();
    let deeper = it.next().is_some();
    match second {
        Some(s) if deeper && s.chars().all(|c| c.is_ascii_digit()) => format!("{first}/{s}"),
        _ => first.to_owned(),
    }
}

/// Row key: the parent path (`mixer/1/strip/16`).
fn row_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(parent, _)| parent)
}

fn leaf_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, leaf)| leaf)
}

/// Sections → rows → params, in first-seen (device) order.
fn group_params(
    params: &[ParamView],
    filter: &str,
) -> Vec<(String, Vec<(String, Vec<ParamView>)>)> {
    let f = filter.trim().to_lowercase();
    let mut sections: Vec<(String, Vec<(String, Vec<ParamView>)>)> = Vec::new();
    for p in params {
        if !f.is_empty()
            && !p.path.to_lowercase().contains(&f)
            && !p.label.to_lowercase().contains(&f)
        {
            continue;
        }
        let sec = section_of(&p.path);
        let row = row_of(&p.path).to_owned();
        let i = sections
            .iter()
            .position(|(s, _)| *s == sec)
            .unwrap_or_else(|| {
                sections.push((sec, Vec::new()));
                sections.len().saturating_sub(1)
            });
        let Some((_, rows)) = sections.get_mut(i) else {
            continue;
        };
        match rows.iter_mut().find(|(r, _)| *r == row) {
            Some((_, ps)) => ps.push(p.clone()),
            None => rows.push((row, vec![p.clone()])),
        }
    }
    sections
}

// ─── Components ─────────────────────────────────────────────────────────

// ─── Context ────────────────────────────────────────────────────────────
//
// The selected device is the app's *context*: Route and Mix both act on
// it. The rail shows it and switches it, so the list and the selected
// device are kept fresh from the app root, not from whichever page
// happens to be mounted.

/// The host's own audio layer (Core Audio / the `PipeWire` graph).
pub const KIND_SYSTEM: &str = "system-audio";

/// The context switcher is open.
pub static CONTEXT_MENU: GlobalSignal<bool> = Signal::global(|| false);

/// Every configured device, for the context switcher.
pub fn contexts() -> Vec<DeviceSummary> {
    DEVICES.read().clone()
}

/// The device Route and Mix are about. `None` until the list has been
/// read (or where the engine has no device layer at all).
pub fn context() -> Option<DeviceSummary> {
    let selected = SELECTED.read().clone()?;
    DEVICES
        .read()
        .iter()
        .find(|d| device_key(d) == selected)
        .cloned()
}

/// A context's name at rail width: what the device IS — `Core Audio`,
/// `TF1`, `Galaxy32` — rather than what the config calls it. Named for
/// the thing and not as "System", because one rail is meant to hold
/// several hosts side by side (Core Audio on one machine, `PipeWire` on
/// another). A family can name its devices itself (`FamilyViews::label`).
pub fn context_label(d: &DeviceSummary) -> String {
    match crate::ui::families::views(&d.kind).and_then(|v| v.label) {
        Some(label) => label.to_owned(),
        None if d.model.is_empty() => d.name.clone(),
        None => d.model.clone(),
    }
}

/// What the device is, in the context switcher: its family's word for
/// it (`FamilyViews::what`), else its config name.
pub fn context_what(d: &DeviceSummary) -> String {
    crate::ui::families::views(&d.kind)
        .and_then(|v| v.what)
        .map_or_else(|| d.name.clone(), str::to_owned)
}

pub const fn context_status(d: &DeviceSummary) -> Status {
    match d.state {
        DeviceLinkState::Online => Status::Ok,
        DeviceLinkState::Connecting | DeviceLinkState::Searching => Status::Busy,
        DeviceLinkState::Offline => Status::Bad,
        DeviceLinkState::Disabled | DeviceLinkState::NotFound => Status::Missing,
    }
}

/// `online`, `not found`, … plus where and why when there is more to say.
pub fn context_detail(d: &DeviceSummary) -> String {
    let mut out = state_label(d.state).to_owned();
    if !d.transport.is_empty() {
        out = format!("{out} · {}", d.transport);
    }
    if !d.error.is_empty() {
        out = format!("{out} · {}", d.error);
    }
    out
}

/// The context's key, for remembering it (`crate::ui::session`).
pub fn selected_key() -> Option<String> {
    SELECTED.read().clone()
}

/// Select a device by key before its engine has listed it — restoring a
/// session. If it no longer exists the page says so, and the rail offers
/// the ones that do.
pub fn prefer(key: String) {
    if SELECTED.peek().as_deref() != Some(key.as_str()) {
        *SELECTED.write() = Some(key);
        *VIEW.write() = None;
    }
}

/// Make `d` the context.
pub fn select_context(handle: PatchbayHandle, d: &DeviceSummary) {
    *CONTEXT_MENU.write() = false;
    // A deliberate pick outranks wherever the last session was headed.
    *crate::ui::session::WANT.write() = None;
    let key = device_key(d);
    if SELECTED.peek().as_deref() == Some(key.as_str()) {
        return;
    }
    *SELECTED.write() = Some(key);
    *VIEW.write() = None;
    OUT_GROUP.write().clear();
    SRC_GROUP.write().clear();
    *REPORT.write() = None;
    ERROR.write().clear();
    spawn(async move { load_selected(&handle).await });
}

/// Make the host's own audio the context — how another view hands off to
/// something that only exists there (a host mix).
pub fn select_system() {
    let system = DEVICES
        .peek()
        .iter()
        .find(|d| d.kind == KIND_SYSTEM)
        .map(device_key);
    if let Some(key) = system
        && SELECTED.peek().as_deref() != Some(key.as_str())
    {
        *SELECTED.write() = Some(key);
        *VIEW.write() = None;
    }
}

/// Keeps the device list and the context's view fresh: a cheap poll for
/// link state, a full re-read when events say so. Call once, from the
/// app root.
pub fn use_device_poll() {
    let handle = state::use_patchbay();
    use_future(move || {
        let handle = handle.clone();
        async move {
            refresh_list(&handle).await;
            load_selected(&handle).await;
            let mut seen_stale = *STALE.peek();
            let mut tick = 0_u32;
            loop {
                state::sleep_secs(1).await;
                tick = tick.wrapping_add(1);
                let stale = *STALE.peek();
                let unloaded = VIEW.peek().is_none() && loads_a_view();
                if tick.is_multiple_of(5) || stale != seen_stale {
                    refresh_list(&handle).await;
                }
                if stale != seen_stale || (unloaded && tick.is_multiple_of(5)) {
                    seen_stale = stale;
                    load_selected(&handle).await;
                }
            }
        }
    });
}

/// Whether the context is a device whose parameter view a page draws:
/// unless its family says its views draw from elsewhere
/// (`FamilyViews::reads_device`).
fn loads_a_view() -> bool {
    let Some(selected) = SELECTED.peek().clone() else {
        return false;
    };
    DEVICES
        .peek()
        .iter()
        .find(|d| device_key(d) == selected)
        .is_some_and(|d| crate::ui::families::views(&d.kind).is_none_or(|v| v.reads_device))
}

// ─── Pages ──────────────────────────────────────────────────────────────

/// What a device page shows: its console, or why there isn't one yet.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DevicePage {
    Route,
    Mix,
}

/// A hardware device's router.
#[component]
pub fn DeviceRoute() -> Element {
    rsx! { DeviceShell { page: DevicePage::Route } }
}

/// A hardware device's console: strips, mixers, and everything else it
/// has that isn't patching.
#[component]
pub fn DeviceMix() -> Element {
    rsx! { DeviceShell { page: DevicePage::Mix } }
}

#[component]
fn DeviceShell(page: DevicePage) -> Element {
    let handle = state::use_patchbay();
    let summary = context();
    let error = ERROR.read().clone();
    let loading = *LOADING.read();
    let view = VIEW.read().clone();

    let reload = move |_| {
        let handle = handle.clone();
        spawn(async move {
            refresh_list(&handle).await;
            load_selected(&handle).await;
        });
    };
    let (title, sub) = match page {
        DevicePage::Route => ("Route", "this device's own patching"),
        DevicePage::Mix => ("Mix", "the device, as itself"),
    };

    rsx! {
        div { class: "devices-view",
            div { class: "view-head",
                span { class: "view-title", "{title}" }
                ContextTag {}
                span { class: "view-sub", "{sub}" }
                div { class: "view-head-actions",
                    // Only a console has disruptive parameters (clock, scene
                    // recall); a router has nothing this would unlock.
                    if page == DevicePage::Mix {
                        // A toggle chip rather than a checkbox: a click is the
                        // one event every renderer delivers for it.
                        button {
                            class: if *ALLOW_DISRUPTIVE.read() { "chip on disruptive-toggle" } else { "chip disruptive-toggle" },
                            title: "Clock changes and scene recall interrupt audio, so they are locked until you say so",
                            "aria-pressed": "{ALLOW_DISRUPTIVE.read()}",
                            onclick: move |_| {
                                let on = *ALLOW_DISRUPTIVE.peek();
                                *ALLOW_DISRUPTIVE.write() = !on;
                            },
                            "disruptive writes"
                        }
                    }
                    button { class: "chip", onclick: reload,
                        if loading { "reading…" } else { "re-read" }
                    }
                }
            }
            ErrorBar { message: error, on_dismiss: move |()| ERROR.write().clear() }
            div { class: "devices-scroll",
                if let Some(v) = view {
                    match page {
                        DevicePage::Route => rsx! { RoutePane { view: v } },
                        DevicePage::Mix => rsx! {
                            meters::MeterDots { key: "{v.summary.id}", id: v.summary.id.clone() }
                            Console { view: v.clone() }
                            Inspector { view: v }
                        },
                    }
                } else if loading {
                    div { class: "empty-state dim-note", "reading device…" }
                } else {
                    Offline { device: summary }
                }
            }
        }
    }
}

/// The device's router, or a plain statement that it doesn't have one
/// Patchbay can reach.
#[component]
fn RoutePane(view: DeviceView) -> Element {
    if view.outputs.is_empty() {
        let name = context_label(&view.summary);
        return rsx! {
            EmptyState { title: format!("{name} doesn't expose its patching"),
                p {
                    "This device's adapter reports no router, so there is nothing to patch "
                    "from here. Its levels are under Mix; every parameter it does report is "
                    "in the Inspector there."
                }
            }
        };
    }
    let note = crate::ui::families::views(&view.summary.kind).and_then(|v| v.route_note);
    rsx! {
        div { class: "console",
            if let Some(note) = note {
                p { class: "dim-note console-note", "{note}" }
            }
            RouterGrid { view }
        }
    }
}

/// The host's device table, docked under the system's Route page.
///
/// A drawer, shut by default: the page above it already lists these
/// devices live. This is where their sample rates and transports are.
#[component]
pub fn SystemDrawer() -> Element {
    let mut open = use_signal(|| false);
    let view = VIEW
        .read()
        .clone()
        .filter(|v| v.summary.kind == KIND_SYSTEM);
    let Some(view) = view else {
        return rsx! {};
    };
    let label = if view.summary.model.is_empty() {
        "System audio".to_owned()
    } else {
        view.summary.model.clone()
    };
    rsx! {
        div { class: "inspector docked",
            button {
                class: "inspector-toggle",
                onclick: move |_| {
                    let now = open();
                    open.set(!now);
                },
                span { class: "section-caret", if open() { "▾" } else { "▸" } }
                span { class: "section-label", "{label}" }
                span { class: "section-note", "sample rates · transports · defaults" }
            }
            if open() {
                core_audio::CoreAudioView { view }
            }
        }
    }
}

/// Which device this page is about — and the way to change it, right
/// where the title is. On a phone the subtitle is gone and the rail is a
/// tab bar, so this is what says "you are routing the TF".
#[component]
pub fn ContextTag() -> Element {
    let Some(d) = context() else {
        return rsx! {};
    };
    rsx! {
        button {
            class: "context-tag",
            title: "Working on {d.name} ({context_detail(&d)}) — click to switch device",
            onclick: move |_| *CONTEXT_MENU.write() = true,
            StatusDot { status: context_status(&d), title: context_detail(&d) }
            span { "{context_label(&d)}" }
            // Which machine — once there is more than one to be on.
            if crate::ui::hosts::multi_host() {
                span { class: "context-tag-host", "{crate::ui::hosts::live_name()}" }
            }
            span { class: "context-tag-caret", "▾" }
        }
    }
}

/// A device that is configured but not answering.
///
/// The adapter keeps trying, so this is a state to explain rather than
/// an error to dismiss — the console appears by itself when the device
/// comes back.
#[component]
fn Offline(device: Option<DeviceSummary>) -> Element {
    let Some(d) = device else {
        return rsx! {
            div { class: "empty-state dim-note", "Pick a device in the rail." }
        };
    };
    rsx! {
        crate::ui::ui::EmptyState { title: format!("{} isn't answering", d.name),
            if !d.error.is_empty() {
                p { class: "dim-note", "{d.error}" }
            }
            p {
                "Patchbay keeps trying — this page fills in on its own when the device comes "
                "back. Check that it is powered on and reachable"
                if d.transport.is_empty() { "." } else { " at {d.transport}." }
            }
        }
    }
}

/// The console for this device — a real surface where its family
/// registered one ([`crate::ui::families`]), the parameter tree
/// everywhere else.
///
/// Looked up by `summary.kind`, which is the config's adapter kind, not
/// the model string: every Galaxy 32 answers to the same paths whatever
/// it calls itself.
#[component]
pub(crate) fn Console(view: DeviceView) -> Element {
    crate::ui::families::views(&view.summary.kind)
        .and_then(|v| v.console)
        .map_or_else(
            || rsx! {},
            |console| crate::ui::families::mount_console(console, view),
        )
}

/// Everything the device reports, as it reports it.
///
/// Demoted from the whole tab to a drawer: it is the right tool for
/// reverse-engineering and for anything a console view doesn't cover,
/// and the wrong first thing to show someone who wants a fader.
#[component]
fn Inspector(view: DeviceView) -> Element {
    let mut open = use_signal(|| false);
    rsx! {
        div { class: "inspector",
            button {
                class: "inspector-toggle",
                onclick: move |_| {
                    let now = open();
                    open.set(!now);
                },
                span { class: "section-caret", if open() { "▾" } else { "▸" } }
                span { class: "section-label", "Inspector" }
                span { class: "section-note",
                    "{view.params.len()} parameters · {view.routes.len()} crosspoints"
                }
            }
            if open() {
                div { class: "devices-body",
                    ParamPanel { view: view.clone() }
                    div { class: "device-side",
                        SnapshotPanel { view }
                    }
                }
            }
        }
    }
}

#[component]
fn ParamPanel(view: DeviceView) -> Element {
    let filter = FILTER.read().clone();
    let open = OPEN_SECTIONS.read().clone();
    let sections = group_params(&view.params, &filter);
    let s = &view.summary;
    rsx! {
        div { class: "device-params",
            div { class: "device-id",
                strong { "{s.vendor} {s.model}" }
                span { class: "dim-note", " {s.id} · fw {s.firmware} · {s.transport}" }
            }
            input {
                class: "search",
                placeholder: "filter params (path or label)…",
                value: "{filter}",
                oninput: move |e| *FILTER.write() = e.value(),
            }
            for (sec, rows) in sections {
                {
                    let is_open = !filter.is_empty() || open.contains(&sec);
                    let key = sec.clone();
                    let count: usize = rows.iter().map(|(_, ps)| ps.len()).sum();
                    rsx! {
                        div { class: "param-section", key: "{sec}",
                            div {
                                class: "param-section-h",
                                onclick: move |_| {
                                    let mut o = OPEN_SECTIONS.write();
                                    if !o.remove(&key) {
                                        o.insert(key.clone());
                                    }
                                },
                                if is_open { "▾ " } else { "▸ " }
                                "{sec} "
                                span { class: "dev-count", "{rows.len()} row(s) · {count} param(s)" }
                            }
                            if is_open {
                                for (row, params) in rows {
                                    div { class: "param-row", key: "{row}",
                                        span { class: "param-row-h", title: "{row}", "{row}" }
                                        for p in params {
                                            ParamControl { key: "{p.path}", param: p }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// One param as an inline control, by kind.
#[component]
fn ParamControl(param: ParamView) -> Element {
    let handle = state::use_patchbay();
    let p = param;
    let locked = !p.writable || (p.disruptive && !*ALLOW_DISRUPTIVE.read());
    let leaf = leaf_of(&p.path).to_owned();
    let shown = p.value.display(Some(&p.kind));
    let mut title = format!("{} — {}", p.path, p.label);
    if !p.writable {
        title.push_str(" (read-only)");
    }
    if p.disruptive {
        title.push_str(" (DISRUPTIVE: drops audio)");
    }
    let path = p.path.clone();
    let control = match (&p.kind, &p.value) {
        (DeviceParamKind::Level { min_db, max_db }, DeviceParamValue::Level(db)) => {
            let lo = if min_db.is_finite() { *min_db } else { -96.0 };
            let v = if db.is_finite() {
                db.clamp(lo, *max_db)
            } else {
                lo
            };
            let max_db = *max_db;
            rsx! {
                // Written on release: a drag is not a stream of writes to
                // the console.
                Slider {
                    class: "fader",
                    min: lo, max: max_db, step: 0.5, value: v,
                    disabled: locked,
                    on_commit: move |x| set_param(handle.clone(), path.clone(), DeviceParamValue::Level(x)),
                }
                span { class: "param-val", "{shown}" }
            }
        }
        (DeviceParamKind::Pan, DeviceParamValue::Pan(x)) => rsx! {
            Slider {
                class: "pan",
                min: -1.0, max: 1.0, step: 0.05, value: *x,
                disabled: locked,
                on_commit: move |x| set_param(handle.clone(), path.clone(), DeviceParamValue::Pan(x)),
            }
            span { class: "param-val", "{shown}" }
        },
        (DeviceParamKind::Toggle, DeviceParamValue::Toggle(b)) => {
            let b = *b;
            rsx! {
                button {
                    class: if b { "chip on toggle" } else { "chip toggle" },
                    disabled: locked,
                    onclick: move |_| set_param(handle.clone(), path.clone(), DeviceParamValue::Toggle(!b)),
                    "{leaf}"
                }
            }
        }
        (DeviceParamKind::Enum { options }, DeviceParamValue::Enum(i)) => {
            let cur = *i;
            rsx! {
                Choice {
                    value: cur.to_string(),
                    disabled: locked,
                    options: options.iter().enumerate().map(|(n, o)| ChoiceOption::new(n.to_string(), o.clone())).collect::<Vec<_>>(),
                    onpick: move |v: String| {
                        if let Ok(x) = v.parse::<u32>() {
                            set_param(handle.clone(), path.clone(), DeviceParamValue::Enum(x));
                        }
                    },
                }
            }
        }
        (DeviceParamKind::Int { min, max }, DeviceParamValue::Int(n)) => {
            let (min, max) = (*min, *max);
            rsx! {
                TextField {
                    kind: "number", class: "param-int",
                    value: n.to_string(),
                    disabled: locked,
                    on_commit: move |v: String| {
                        if let Ok(x) = v.trim().parse::<i64>() {
                            set_param(handle.clone(), path.clone(), DeviceParamValue::Int(x.clamp(min, max)));
                        }
                    },
                }
            }
        }
        (_, DeviceParamValue::Text(t)) => rsx! {
            TextField {
                class: "param-text", value: t.clone(),
                disabled: locked,
                on_commit: move |v| set_param(handle.clone(), path.clone(), DeviceParamValue::Text(v)),
            }
        },
        _ => rsx! { span { class: "param-val", "{shown}" } },
    };
    rsx! {
        span {
            class: if p.disruptive { "param disruptive" } else { "param" },
            title: "{title}",
            if !matches!(p.kind, DeviceParamKind::Toggle) {
                span { class: "param-leaf", "{leaf}" }
            }
            {control}
        }
    }
}

/// One output group × one source group crosspoint grid.
#[component]
fn RouterGrid(view: DeviceView) -> Element {
    let handle = state::use_patchbay();
    if view.outputs.is_empty() {
        return rsx! {
            div { class: "panel-section dim", "No router on this device (params only)." }
        };
    }
    let out_id = {
        let g = OUT_GROUP.read().clone();
        if view.outputs.iter().any(|o| o.id == g) {
            g
        } else {
            view.outputs
                .first()
                .map(|o| o.id.clone())
                .unwrap_or_default()
        }
    };
    let cells: Vec<_> = view
        .routes
        .iter()
        .filter(|r| r.output.group == out_id)
        .cloned()
        .collect();
    // Default source group: the one this output group uses most.
    let src_id = {
        let g = SRC_GROUP.read().clone();
        if view.inputs.iter().any(|i| i.id == g) {
            g
        } else {
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for c in &cells {
                if let Some(s) = &c.source {
                    let n = counts.entry(s.group.as_str()).or_default();
                    *n = n.saturating_add(1);
                }
            }
            counts
                .into_iter()
                .max_by_key(|(_, n)| *n)
                .map(|(g, _)| g.to_owned())
                .or_else(|| view.inputs.first().map(|i| i.id.clone()))
                .unwrap_or_default()
        }
    };
    let src_channels = view
        .inputs
        .iter()
        .find(|i| i.id == src_id)
        .map_or(0, |i| i.channels);
    let out_name = view
        .outputs
        .iter()
        .find(|o| o.id == out_id)
        .map(|o| o.name.clone())
        .unwrap_or_default();
    rsx! {
        div { class: "panel-section router",
            h3 { "Router" }
            div { class: "router-pick",
                Choice {
                    value: out_id,
                    label: "output group",
                    options: view.outputs.iter().map(|o| ChoiceOption::new(o.id.clone(), format!("{} ({})", o.name, o.id))).collect::<Vec<_>>(),
                    onpick: move |v| *OUT_GROUP.write() = v,
                }
                " ← "
                Choice {
                    value: src_id.clone(),
                    label: "source group",
                    options: view.inputs.iter().map(|i| ChoiceOption::new(i.id.clone(), format!("{} ({})", i.name, i.id))).collect::<Vec<_>>(),
                    onpick: move |v| *SRC_GROUP.write() = v,
                }
            }
            div { class: "router-scroll",
                table { class: "dante-grid",
                    thead {
                        tr {
                            th { class: "corner corner-dev", "{out_name} ↓ / src →" }
                            th { class: "tx-ch", span { class: "tx-ch-label", "none" } }
                            for n in 1..=src_channels {
                                th { class: "tx-ch", span { class: "tx-ch-label", "{n}" } }
                            }
                        }
                    }
                    tbody {
                        for c in cells {
                            {
                                let out = c.output.clone();
                                let cur = c.source;
                                let n = u32::from(out.channel).saturating_add(1);
                                let label = source_label(cur.as_ref());
                                let none_on = cur.is_none();
                                let h0 = handle.clone();
                                let out0 = out.clone();
                                rsx! {
                                    tr { key: "{out.label()}",
                                        th { class: "rx-ch", title: "{out.label()} ← {label}", "{n} ← {label}" }
                                        td {
                                            class: if none_on { "cell sub ok" } else { "cell" },
                                            onclick: move |_| if !none_on { set_route(h0.clone(), out0.clone(), None) },
                                            if none_on { "·" }
                                        }
                                        for ch in 0..src_channels {
                                            {
                                                let src = DeviceChannel::new(src_id.clone(), ch);
                                                let on = cur.as_ref() == Some(&src);
                                                let h = handle.clone();
                                                let o = out.clone();
                                                rsx! {
                                                    td {
                                                        class: if on { "cell sub ok" } else { "cell" },
                                                        title: "{o.label()} ← {src.label()}",
                                                        onclick: move |_| if !on { set_route(h.clone(), o.clone(), Some(src.clone())) },
                                                        if on { "✓" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

const fn status_label(s: DeviceRestoreStatus) -> &'static str {
    match s {
        DeviceRestoreStatus::Planned => "planned",
        DeviceRestoreStatus::Applied => "applied",
        DeviceRestoreStatus::Failed => "FAILED",
        DeviceRestoreStatus::SkippedDisruptive => "skipped: disruptive",
        DeviceRestoreStatus::SkippedReadOnly => "skipped: read-only",
        DeviceRestoreStatus::SkippedMissing => "skipped: missing",
    }
}

#[component]
fn SnapshotPanel(view: DeviceView) -> Element {
    let handle = state::use_patchbay();
    let id = view.summary.id;
    let snaps: Vec<DeviceSnapshotInfo> = SNAPSHOTS.read().clone();
    let report = REPORT.read().clone();

    let save = {
        let handle = handle.clone();
        let id = id.clone();
        move |_| {
            let name = SNAP_NAME.peek().trim().to_owned();
            if name.is_empty() {
                *ERROR.write() = "snapshot name is empty".into();
                return;
            }
            let include: Vec<String> = SNAP_INCLUDE
                .peek()
                .split([',', ' '])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let handle = handle.clone();
            let id = id.clone();
            spawn(async move {
                match handle
                    .0
                    .save_device_snapshot(id, name, include, Vec::new())
                    .await
                {
                    Ok(_) => refresh_list(&handle).await,
                    Err(e) => *ERROR.write() = format!("save snapshot: {e}"),
                }
            });
        }
    };

    rsx! {
        div { class: "panel-section",
            h3 { "Snapshots" }
            div { class: "snap-save",
                input { class: "search", placeholder: "name", value: "{SNAP_NAME}",
                    oninput: move |e| *SNAP_NAME.write() = e.value() }
                input { class: "search", placeholder: "include prefixes (empty = all)", value: "{SNAP_INCLUDE}",
                    oninput: move |e| *SNAP_INCLUDE.write() = e.value() }
                button { class: "chip", onclick: save, "save" }
            }
            for s in snaps.into_iter().filter(|s| s.device == id) {
                {
                    let h1 = handle.clone();
                    let h2 = handle.clone();
                    let n1 = s.name.clone();
                    let n2 = s.name.clone();
                    let scope = if s.include.is_empty() { "all".to_owned() } else { s.include.join(", ") };
                    rsx! {
                        div { class: "snap-row", key: "{s.name}",
                            span { class: "snap-name", "{s.name}" }
                            span { class: "dim-note", " {s.params} param(s), {s.routes} route(s) · {scope}" }
                            button { class: "chip",
                                onclick: move |_| {
                                    let h = h1.clone();
                                    let n = n1.clone();
                                    let allow = *ALLOW_DISRUPTIVE.peek();
                                    spawn(async move {
                                        match h.0.diff_device_snapshot(n, Vec::new(), allow).await {
                                            Ok(r) => *REPORT.write() = Some(r),
                                            Err(e) => *ERROR.write() = format!("diff: {e}"),
                                        }
                                    });
                                },
                                "diff"
                            }
                            button { class: "chip danger",
                                onclick: move |_| {
                                    let h = h2.clone();
                                    let n = n2.clone();
                                    spawn(async move {
                                        match h.0.delete_device_snapshot(n).await {
                                            Ok(()) => refresh_list(&h).await,
                                            Err(e) => *ERROR.write() = format!("delete: {e}"),
                                        }
                                    });
                                },
                                "delete"
                            }
                        }
                    }
                }
            }
            if let Some(r) = report {
                {
                    let planned = r.count(DeviceRestoreStatus::Planned);
                    let name = r.snapshot.clone();
                    let h = handle;
                    rsx! {
                        div { class: "snap-report",
                            div {
                                strong { if r.dry_run { "Diff: " } else { "Restored: " } "{r.snapshot}" }
                                span { class: "dim-note", " {r.items.len()} differing · {r.unchanged} unchanged" }
                            }
                            if r.dry_run && planned > 0 {
                                button { class: "chip on",
                                    onclick: move |_| {
                                        let h = h.clone();
                                        let n = name.clone();
                                        let allow = *ALLOW_DISRUPTIVE.peek();
                                        spawn(async move {
                                            match h.0.restore_device_snapshot(n, Vec::new(), false, allow).await {
                                                Ok(r) => {
                                                    *REPORT.write() = Some(r);
                                                    load_selected(&h).await;
                                                }
                                                Err(e) => *ERROR.write() = format!("restore: {e}"),
                                            }
                                        });
                                    },
                                    "restore {planned} change(s)"
                                }
                            }
                            table { class: "snap-table",
                                for i in r.items.iter() {
                                    tr { key: "{i.path}",
                                        td { "{i.path}" }
                                        td { "{i.current}" }
                                        td { "→ {i.target}" }
                                        td { class: "dim-note", "{status_label(i.status)}" }
                                        td { class: "dante-error", "{i.error}" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod writer_tests {
    //! A family's console writes through [`ParamWriter`] alone: the write
    //! reaches the engine's `set_device_param` for the device the page
    //! shows, and its answer lands on the page.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::Arc;

    use super::*;
    use crate::proto::{DeviceLinkState, DeviceSummary, PatchbayServiceClient};

    /// A console as a family writes one: the kit's writer, nothing else.
    #[component]
    fn WritingConsole() -> Element {
        // The page shows a device the engine doesn't have.
        use_hook(|| *VIEW.write() = Some(shown()));
        let writer = use_param_writer();
        rsx! {
            button {
                onclick: move |_| writer.set("mixer/1/level".to_owned(), DeviceParamValue::Level(-6.0)),
                "write"
            }
            span { "data-error": "{ERROR}" }
        }
    }

    /// A console that keeps the writer from its first render (a deferred
    /// write) and switches the page to another device before using it.
    #[component]
    fn SwitchingConsole() -> Element {
        use_hook(|| *VIEW.write() = Some(shown()));
        let current = use_param_writer();
        let stale = use_hook(|| current.clone());
        rsx! {
            button {
                id: "stale",
                onclick: move |_| {
                    let mut other = shown();
                    other.summary.id = "fake:other:2".to_owned();
                    *VIEW.write() = Some(other);
                    stale.set("mixer/1/level".to_owned(), DeviceParamValue::Level(-6.0));
                },
                "switch, then the deferred write"
            }
            button {
                id: "current",
                onclick: move |_| current.set("mixer/1/level".to_owned(), DeviceParamValue::Level(-6.0)),
                "write now"
            }
            span { "data-error": "{ERROR}" }
        }
    }

    fn engine_client_for_test(
        dir: &std::path::Path,
    ) -> impl std::future::Future<Output = PatchbayServiceClient> + '_ {
        async move {
            // SAFETY: before the backend reads them (nextest runs each
            // test in a process of its own).
            unsafe {
                std::env::set_var("PATCHBAY_CONFIG", dir.join("patchbay.styx"));
                std::env::set_var("PATCHBAY_DEVICES", "off");
                std::env::set_var("PATCHBAY_PIPEWIRE", "off");
                std::env::set_var("PATCHBAY_LAN", "off");
            }
            let backend = crate::server::PatchbayBackend::new();
            let scope = architect::Scope::new();
            let server = architect::LocalServer::serve(backend.router(), Arc::clone(&scope));
            let client = PatchbayServiceClient::new(server.caller().await.unwrap());
            // Kept for the test's life.
            Box::leak(Box::new((scope, server, backend)));
            client
        }
    }

    async fn error_shown(doc: &dioxus_test::DocumentTester, rounds: u32) -> String {
        let mut shown = String::new();
        for _ in 0..rounds {
            doc.drain();
            shown = doc
                .query("[data-error]")
                .immediately()
                .unwrap()
                .attribute("data-error")
                .unwrap_or_default();
            if !shown.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        shown
    }

    #[test]
    fn a_write_for_a_device_no_longer_shown_is_dropped() {
        crate::server::runtime().unwrap().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let client = engine_client_for_test(dir.path()).await;
            let doc = dioxus_test::render(SwitchingConsole)
                .with_root_context(PatchbayHandle(Arc::new(client)))
                .build();
            // The deferred write, after the switch: dropped, so the engine
            // never answers it.
            doc.query("#stale").click().await.unwrap();
            // An in-process engine answers in milliseconds; a second of
            // nothing is the drop.
            assert_eq!(error_shown(&doc, 50).await, "", "the stale write was sent");
            // A writer from this render, for the device now shown, still
            // reaches the engine (which has no such device: its answer).
            doc.query("#current").click().await.unwrap();
            let error = error_shown(&doc, 250).await;
            assert!(error.starts_with("mixer/1/level: "), "{error:?}");
        });
    }

    fn shown() -> DeviceView {
        DeviceView {
            summary: DeviceSummary {
                id: "fake:desk:1".to_owned(),
                name: "desk".to_owned(),
                kind: "fake-desk".to_owned(),
                vendor: String::new(),
                model: String::new(),
                serial: String::new(),
                firmware: String::new(),
                transport: String::new(),
                state: DeviceLinkState::Online,
                error: String::new(),
            },
            inputs: Vec::new(),
            outputs: Vec::new(),
            routes: Vec::new(),
            params: Vec::new(),
        }
    }

    #[test]
    fn a_consoles_writer_reaches_the_engine_for_the_device_shown() {
        crate::server::runtime().unwrap().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            // SAFETY: before the backend (or anything else in this test's
            // process: nextest runs each test in its own) reads them.
            unsafe {
                std::env::set_var("PATCHBAY_CONFIG", dir.path().join("patchbay.styx"));
                std::env::set_var("PATCHBAY_DEVICES", "off");
                std::env::set_var("PATCHBAY_PIPEWIRE", "off");
            }
            let backend = crate::server::PatchbayBackend::new();
            let scope = architect::Scope::new();
            let server = architect::LocalServer::serve(backend.router(), Arc::clone(&scope));
            let client = PatchbayServiceClient::new(server.caller().await.unwrap());
            let doc = dioxus_test::render(WritingConsole)
                .with_root_context(PatchbayHandle(Arc::new(client)))
                .build();
            doc.query("button").click().await.unwrap();
            // The engine answers: no such device, on the page's error bar.
            let mut shown_error = String::new();
            for _ in 0..100 {
                let _ = doc.pump().await;
                shown_error = doc
                    .query("[data-error]")
                    .immediately()
                    .unwrap()
                    .attribute("data-error")
                    .unwrap_or_default();
                if !shown_error.is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            assert!(
                shown_error.starts_with("mixer/1/level: "),
                "{shown_error:?}"
            );
        });
    }
}

#[cfg(test)]
mod lane_tests {
    //! A family's view reaches its own section through
    //! [`use_family_lane`], by its kind, on the lanes the window was given
    //! for the engine it shows; an engine without that family says so.
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::sync::Arc;

    use super::*;
    use crate::family::{ConnectCtx, ConnectError, ConnectFuture, DeviceFamily};
    use crate::proto::{DeviceConfig, FamilyInfo, PatchbayServiceClient};

    pub mod probe {
        use crate::proto::PatchbayError;

        #[architect::rpc]
        pub trait ProbeView {
            async fn word(&self) -> Result<String, PatchbayError>;
        }
    }

    #[derive(Clone)]
    struct Probe;

    impl probe::ProbeView for Probe {
        async fn word(&self) -> Result<String, crate::proto::PatchbayError> {
            Ok("from-the-section".to_owned())
        }
    }

    /// A family with a section and no devices.
    struct ProbeFamily;

    impl DeviceFamily for ProbeFamily {
        fn kind(&self) -> &'static str {
            "probe-view"
        }

        fn info(&self) -> FamilyInfo {
            FamilyInfo::linked("probe-view", "Probe", &[], false)
        }

        fn routes(&self, router: architect::LayerRouter) -> architect::LayerRouter {
            router.with(
                probe::probe_view_rpc_service_descriptor(),
                probe::serve(Probe),
            )
        }

        fn connect(&self, _config: DeviceConfig, _ctx: ConnectCtx) -> ConnectFuture {
            Box::pin(async { Err(ConnectError::NotFound(String::new())) })
        }
    }

    /// A family's view: its section's answer, or what the lane says.
    fn section_view(kind: &'static str) -> Element {
        let lane = use_family_lane::<probe::ProbeViewClient>(kind);
        let mut word = use_signal(String::new);
        use_effect(move || {
            if let Some(FamilyLane::Ready(client)) = lane.read().as_ref() {
                let client = client.clone();
                spawn(async move {
                    let answer = client.word().await;
                    word.set(answer.map_or_else(|e| format!("error: {e}"), |w| w));
                });
            }
        });
        let state = match lane.read().as_ref() {
            None => "asking".to_owned(),
            Some(FamilyLane::Ready(_)) => "ready".to_owned(),
            Some(FamilyLane::NotHere) => "not-here".to_owned(),
            Some(FamilyLane::Failed(e)) => format!("failed: {e}"),
        };
        rsx! { span { "data-word": "{word}", "data-state": "{state}" } }
    }

    #[component]
    fn ProbeKind() -> Element {
        section_view("probe-view")
    }

    #[component]
    fn AbsentKind() -> Element {
        section_view("dante-on-another-machine")
    }

    async fn shown(
        doc: &dioxus_test::DocumentTester,
        until: impl Fn(&str, &str) -> bool,
    ) -> (String, String) {
        let mut seen = (String::new(), String::new());
        for _ in 0..250 {
            doc.drain();
            let el = doc.query("[data-state]").immediately().unwrap();
            seen = (
                el.attribute("data-state").unwrap_or_default(),
                el.attribute("data-word").unwrap_or_default(),
            );
            if until(&seen.0, &seen.1) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        seen
    }

    #[test]
    fn a_view_opens_its_familys_section_by_kind_and_hears_when_the_engine_has_none() {
        crate::server::runtime().unwrap().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            // SAFETY: before the backend reads them (nextest runs each test
            // in a process of its own).
            unsafe {
                std::env::set_var("PATCHBAY_CONFIG", dir.path().join("patchbay.styx"));
                std::env::set_var("PATCHBAY_DEVICES", "off");
                std::env::set_var("PATCHBAY_PIPEWIRE", "off");
                std::env::set_var("PATCHBAY_LAN", "off");
            }
            let _ = crate::family::register(Arc::new(ProbeFamily));
            let backend = crate::server::PatchbayBackend::new();
            let scope = architect::Scope::new();
            let server = Arc::new(architect::LocalServer::serve(
                backend.router(),
                Arc::clone(&scope),
            ));
            let client = PatchbayServiceClient::new(server.caller().await.unwrap());
            let lanes = crate::lanes::Lanes::Local(Arc::clone(&server));

            let here = dioxus_test::render(ProbeKind)
                .with_root_context(PatchbayHandle(Arc::new(client.clone())))
                .with_root_context(crate::ui::hosts::SectionLanes(lanes.clone()))
                .build();
            assert_eq!(
                shown(&here, |_, word| !word.is_empty()).await,
                ("ready".to_owned(), "from-the-section".to_owned())
            );

            let absent = dioxus_test::render(AbsentKind)
                .with_root_context(PatchbayHandle(Arc::new(client)))
                .with_root_context(crate::ui::hosts::SectionLanes(lanes))
                .build();
            assert_eq!(
                shown(&absent, |state, _| state != "asking").await,
                ("not-here".to_owned(), String::new())
            );
            drop((scope, backend));
        });
    }
}
