//! Graph, preset, and status types shared across the wire.

use facet::Facet;
use serde::{Deserialize, Serialize};

// ─── Graph model ────────────────────────────────────────────────────────

/// What kind of media flows through a node/port. Derived from
/// `media.class` the way helvum does it (substring match); `Other`
/// covers control/metadata nodes we still want visible.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
pub enum MediaKind {
    Audio,
    Video,
    Midi,
    Other,
}

/// Port direction as `PipeWire` reports it (`port.direction`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
pub enum PortDirection {
    Input,
    Output,
}

/// A node's live processing state (`info.state` from `pw-dump`).
///
/// This is the closest thing `PipeWire` gives to "is anything happening
/// here" without tapping the audio itself: `Running` = the node is
/// actively cycling in a driven graph; `Idle` = negotiated but not
/// being driven (a paused stream, a source with nothing to send);
/// `Suspended` = closed / no clients. NOTE: hardware devices pinned
/// always-running read `Running` even during digital silence — this
/// tracks *activity*, not signal presence.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize, Facet)]
pub enum NodeState {
    /// Not yet polled, or an `info.state` value we don't classify.
    #[default]
    Unknown,
    Suspended,
    Idle,
    Running,
}

impl NodeState {
    /// Parse a `pw-dump` `info.state` string.
    #[must_use]
    pub fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "idle" => Self::Idle,
            "suspended" => Self::Suspended,
            _ => Self::Unknown,
        }
    }
}

/// A `PipeWire` node (device, stream, virtual sink/source, …).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct PwNode {
    /// `PipeWire` global id (unstable across restarts — never persist).
    pub id: u32,
    /// `node.name` — the stable identity used by presets/aliases.
    pub name: String,
    /// Display label: `node.nick` → `node.description` → `node.name`.
    pub label: String,
    /// Raw `media.class` (e.g. `Audio/Sink`, `Stream/Output/Audio`).
    pub media_class: String,
    pub media_kind: MediaKind,
    /// `application.name` when the node belongs to an app.
    pub app_name: String,
    /// The node's latency request (`node.latency`, e.g. `"64/48000"`),
    /// empty when unset.
    pub latency: String,
    /// `application.icon-name` (freedesktop icon id), empty when unset.
    pub icon_name: String,
    /// `node.group` — links related nodes (a loopback's sink half and
    /// forwarder stream share one). Only present via bound node info
    /// (registry globals omit it).
    pub group: String,
    /// This node is a patchbay-created virtual sink (`patchbay.virtual`
    /// prop) — the only nodes the UI may destroy.
    pub virtual_sink: bool,
    /// Live processing state (`running`/`idle`/`suspended`), polled
    /// out-of-band via `pw-dump` — registry globals don't carry it.
    /// `#[facet(default)]` so a client built with this field can still
    /// decode snapshots from an older engine that never sends it (it
    /// reads back as `Unknown`).
    #[facet(default)]
    pub state: NodeState,
    /// The ALSA card id of a hardware node (`Galaxy32`, `x16D`), from
    /// `alsa.id` or the card in `object.path`; empty for every other
    /// node. Stable across hot-plug, unlike the PCI path in `node.name`:
    /// derived port names match a device to its nodes by it.
    #[serde(default)]
    #[facet(default)]
    pub alsa_card: String,
}

/// A port on a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct PwPort {
    /// `PipeWire` global id.
    pub id: u32,
    /// Owning node's global id.
    pub node_id: u32,
    /// `port.name` (e.g. `playback_97`, `capture_FL`) — stable identity.
    pub name: String,
    pub direction: PortDirection,
    pub media_kind: MediaKind,
}

/// A link between an output port and an input port.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct PwLink {
    /// `PipeWire` global id.
    pub id: u32,
    pub output_node: u32,
    pub output_port: u32,
    pub input_node: u32,
    pub input_port: u32,
    /// Whether the link is in `Active` state (data flowing).
    pub active: bool,
}

/// Complete graph snapshot — what a client renders from on connect;
/// afterwards it applies [`GraphEvent`]s incrementally.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct GraphSnapshot {
    pub nodes: Vec<PwNode>,
    pub ports: Vec<PwPort>,
    pub links: Vec<PwLink>,
}

/// Incremental graph change, streamed via `#[subscribe]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
#[repr(u8)]
pub enum GraphEvent {
    /// The engine's `PipeWire` connection dropped (daemon restart) —
    /// clients must clear their mirror; the reconnect re-announces
    /// everything with fresh ids.
    Reset,
    NodeAdded(PwNode),
    NodeRemoved {
        id: u32,
    },
    /// A node's live processing state changed (`running`/`idle`/…).
    NodeStateChanged {
        id: u32,
        state: NodeState,
    },
    PortAdded(PwPort),
    PortRemoved {
        id: u32,
        node_id: u32,
    },
    LinkAdded(PwLink),
    LinkStateChanged {
        id: u32,
        active: bool,
    },
    LinkRemoved {
        id: u32,
    },
}

// SelfRef compatibility: `GraphEvent` has no lifetime parameters, so
// `Ref<'a>` is just `Self`.
#[allow(unsafe_code)]
unsafe impl vox_types::Reborrow for GraphEvent {
    type Ref<'a> = Self;
}

// ─── Presets (connection memory) ────────────────────────────────────────

/// One remembered connection, keyed by stable names (never global ids).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
pub struct PresetLink {
    pub output_node: String,
    pub output_port: String,
    pub input_node: String,
    pub input_port: String,
}

/// A named routing preset — a saved set of connections that can be
/// re-applied later (missing endpoints are reported, not fatal).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct RoutingPreset {
    pub name: String,
    pub description: String,
    pub links: Vec<PresetLink>,
}

/// What happened when a preset was applied.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct ApplyReport {
    /// Links newly created.
    pub created: u32,
    /// Links that already existed.
    pub existing: u32,
    /// Links whose endpoints aren't currently in the graph.
    pub missing: Vec<PresetLink>,
    /// Links destroyed (exclusive mode only).
    pub destroyed: u32,
}

// ─── Named routes (explicit auto-connect) ───────────────────────────────

/// One endpoint of a [`NamedRoute`], addressed by SEMANTIC name and
/// resolved against the live graph at apply time (so it survives the
/// channel being renumbered).
///
/// `node` narrows which node to look in — a `node.name` or a node alias,
/// empty = any node. `port` is a port's alias or raw `port.name`, matched
/// after normalization: the `"N - "` channel-number prefix and a trailing
/// `[DSP]` are stripped and the compare is case-insensitive, so
/// `"Engineer TB"` matches the live alias `"81 - Engineer TB [DSP]"`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct RouteEndpoint {
    pub node: String,
    pub port: String,
}

/// An explicit auto-connect rule: keep `from`'s output port linked to
/// `to`'s input port whenever BOTH resolve in the live graph.
///
/// Applied idempotently — it only ever *creates* the missing link,
/// never tears down anything else — on graph settle and on demand.
/// Because the endpoints are addressed by alias, a route keeps working
/// when the underlying channel numbers move.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct NamedRoute {
    /// Unique label ("Engineer TB → REAPER"); upsert key.
    pub name: String,
    /// Output side (the source).
    pub from: RouteEndpoint,
    /// Input side (the destination).
    pub to: RouteEndpoint,
    /// Disabled routes persist but are skipped by apply.
    pub enabled: bool,
}

// ─── Aliases (pretty names) ─────────────────────────────────────────────

/// Display alias for a node (`target = node.name`) or a port
/// (`target = "node.name:port.name"`). Pure presentation — `PipeWire`
/// names are never rewritten, so nothing else on the system breaks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct AliasEntry {
    pub target: String,
    pub alias: String,
}

// ─── Colors (cable/port identity) ───────────────────────────────────────

/// User-set color for a node (`target = node.name`) or a port
/// (`target = "node.name:port.name"`), as a CSS color (`#rrggbb`).
///
/// Cables inherit: output-port color → output-node color → media-kind
/// default. Pure presentation, persisted alongside aliases.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct ColorEntry {
    pub target: String,
    pub color: String,
}

/// A resolved application icon: the freedesktop icon name plus its
/// image as a `data:` URI (so remotes render it without filesystem
/// access to this host's icon themes).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct IconEntry {
    pub icon_name: String,
    pub data_uri: String,
}

// ─── Virtual sinks (named buses) ────────────────────────────────────────

/// A patchbay-owned null-audio sink (a named bus): persisted in config
/// and re-created whenever the engine (re)connects, so buses survive
/// `PipeWire` restarts even though `object.linger` alone doesn't.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct VirtualSink {
    /// Display name; the node name is derived (`patchbay.<slug>`).
    pub name: String,
    /// Channel count: 1 = mono, 2 = stereo (FL/FR), n = AUX0..n-1.
    pub channels: u32,
    /// Also expose this bus as a first-class CAPTURE source, so OBS and
    /// friends list it under "Audio Input Capture" by name.
    ///
    /// The bus already has a `.monitor`, but recorders either hide
    /// monitors or bury them as "Monitor of …"; a companion virtual
    /// source shows up as a real device called after the bus.
    ///
    /// Defaults to false so an existing config (and an existing rig)
    /// behaves exactly as before.
    #[serde(default)]
    #[facet(default)]
    pub capturable: bool,
}

/// Source name for a capturable bus (`patchbay.stems_bus` →
/// `patchbay.stems_bus-src`).
///
/// Shared by the engine (creation) and any UI that wants to tell the
/// user what to pick in OBS.
#[must_use]
pub fn capture_source_name(sink_node_name: &str) -> String {
    format!("{sink_node_name}-src")
}

// ─── Input buses (fixed recording slots) ────────────────────────────────

/// Most channels one input bus may have. `PipeWire` 1.6 refuses a single
/// null-audio adapter past ~76 channels; 64 leaves headroom and is what
/// a REAPER input bank expects.
pub const INPUT_BUS_MAX_CHANNELS: u32 = 64;

/// A patchbay-owned bank of fixed recording slots: one
/// `support.null-audio-sink` node of class `Audio/Source/Virtual`.
///
/// Sources link into its `input_AUXn` ports and the DAW records its
/// `capture_AUXn` ports, in the same graph cycle (no loopback, no
/// buffering). The DAW's input numbering therefore never changes when
/// interfaces come and go: patchbay moves the wiring, not the slots.
///
/// The node lingers, so it survives patchbay exiting or crashing; on
/// start patchbay adopts the live node instead of creating another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct InputBus {
    /// Display name ("Studio Inputs"); the node name is derived
    /// ([`input_bus_node_name`]).
    pub name: String,
    /// Channel count, `1..=`[`INPUT_BUS_MAX_CHANNELS`].
    pub channels: u32,
    /// The DAW input number of slot 1 (1 for the first bank, 65 for a
    /// second 64-channel bank). Slot names are shown and exported as
    /// `"<first_channel + slot - 1> - <name>"`. 0 reads as 1.
    #[serde(default)]
    #[facet(default)]
    pub first_channel: u32,
    /// Named or bound slots; slots not listed are empty spares.
    #[serde(default)]
    #[facet(default)]
    pub slots: Vec<BusSlot>,
    /// Stereo pairs: two slots that are one stereo unit, named once
    /// ("OH" → "OH L" / "OH R"), bound in one step (L→L, R→R) and shown
    /// together. A slot belongs to at most one pair.
    #[serde(default)]
    #[facet(default)]
    pub pairs: Vec<SlotPair>,
}

impl InputBus {
    /// The DAW input number of slot 1.
    #[must_use]
    pub fn first(&self) -> u32 {
        self.first_channel.max(1)
    }

    /// The slot record for `slot` (1-based), if any.
    #[must_use]
    pub fn slot(&self, slot: u32) -> Option<&BusSlot> {
        self.slots.iter().find(|s| s.slot == slot)
    }

    /// The name of `slot`, empty for a spare.
    #[must_use]
    pub fn slot_name(&self, slot: u32) -> &str {
        self.slot(slot).map_or("", |s| s.name.as_str())
    }

    /// The pair `slot` belongs to (as left or right), if any.
    #[must_use]
    pub fn pair_of(&self, slot: u32) -> Option<SlotPair> {
        self.pairs
            .iter()
            .copied()
            .find(|p| p.left == slot || p.right == slot)
    }
}

/// A stereo pair of slots on one [`InputBus`]: `(left, right)`, 1-based.
///
/// Deliberately just two slot numbers, so a bus pair binds to any
/// source pair (two ports) — including a device's own stereo link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SlotPair {
    pub left: u32,
    pub right: u32,
}

/// Split trailing bracket tags off a signal name:
/// `"Vox 1 L [DSP]"` → `("Vox 1 L", " [DSP]")`.
fn split_tags(name: &str) -> (&str, &str) {
    let full = name.trim_end();
    let mut head = full;
    while head.ends_with(']') {
        match head.rfind(" [").and_then(|i| head.get(..i)) {
            Some(h) => head = h.trim_end(),
            None => break,
        }
    }
    let tail = full.get(head.len()..).unwrap_or_default();
    (head, tail)
}

/// The two slot names of a stereo pair named `base`:
/// `"Vox 1 [DSP]"` → `("Vox 1 L [DSP]", "Vox 1 R [DSP]")`.
#[must_use]
pub fn stereo_names(base: &str) -> (String, String) {
    let (head, tail) = split_tags(base.trim());
    (format!("{head} L{tail}"), format!("{head} R{tail}"))
}

/// If `left`/`right` are the two halves of one stereo signal ("OH L" /
/// "OH R", "Vox 1 L [DSP]" / "Vox 1 R [DSP]"), the pair's base name
/// ("OH", "Vox 1 [DSP]").
#[must_use]
pub fn stereo_base(left: &str, right: &str) -> Option<String> {
    let (lh, lt) = split_tags(left.trim());
    let (rh, rt) = split_tags(right.trim());
    let lb = lh.strip_suffix(" L")?;
    let rb = rh.strip_suffix(" R")?;
    (lb == rb && lt == rt && !lb.trim().is_empty()).then(|| format!("{lb}{lt}"))
}

/// Infer stereo pairs from adjacent slot names ending in L / R.
#[must_use]
pub fn infer_pairs(bus: &InputBus) -> Vec<SlotPair> {
    let mut out = Vec::new();
    let mut slot = 1_u32;
    while slot < bus.channels {
        let right = slot.saturating_add(1);
        if stereo_base(bus.slot_name(slot), bus.slot_name(right)).is_some() {
            out.push(SlotPair { left: slot, right });
            slot = right.saturating_add(1);
        } else {
            slot = right;
        }
    }
    out
}

/// One slot of an [`InputBus`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct BusSlot {
    /// 1-based slot number within the bus.
    pub slot: u32,
    /// The signal recorded here ("Guitar 1 DI"); empty = a spare.
    #[serde(default)]
    #[facet(default)]
    pub name: String,
    /// The output port feeding this slot, addressed like a named route
    /// (node by label / `node.name` / alias, port by raw name or alias);
    /// both empty = unbound. Re-linked whenever both ends are live.
    #[serde(default)]
    #[facet(default)]
    pub source: RouteEndpoint,
}

impl BusSlot {
    /// Whether the slot has a source binding.
    #[must_use]
    pub fn is_bound(&self) -> bool {
        !self.source.port.trim().is_empty()
    }
}

/// Node name for an input bus ("Studio Inputs" → `patchbay.input.studio_inputs`).
///
/// A separate namespace from [`sink_node_name`] so a bus and a virtual
/// sink of the same display name never collide.
#[must_use]
pub fn input_bus_node_name(display: &str) -> String {
    format!("patchbay.input.{}", slug(display))
}

/// The bus port a source links into, for 1-based `slot`.
#[must_use]
pub fn input_bus_in_port(slot: u32) -> String {
    format!("input_AUX{}", slot.saturating_sub(1))
}

/// The bus port the DAW records, for 1-based `slot`.
#[must_use]
pub fn input_bus_out_port(slot: u32) -> String {
    format!("capture_AUX{}", slot.saturating_sub(1))
}

// ─── Port-name numbering ────────────────────────────────────────────────

/// Split a port name into its non-numeric prefix and trailing channel
/// number: `playback_97` → `("playback_", 97)`.
///
/// `None` when there is no trailing digit run, or when the name is
/// *entirely* digits (that is a bare number, not a numbered channel).
/// This is the one definition of "which channel is this port" — the
/// engine (chanmap import/export, 1:1 bulk wiring) and every UI
/// (grouping, stereo pairing, inspector ordering) share it.
#[must_use]
pub fn split_port_number(port_name: &str) -> Option<(&str, u64)> {
    let digits = port_name
        .chars()
        .rev()
        .take_while(char::is_ascii_digit)
        .count();
    if digits == 0 || digits == port_name.len() {
        return None;
    }
    let split = port_name.len().checked_sub(digits)?;
    let (prefix, num) = port_name.split_at(split);
    num.parse().ok().map(|n| (prefix, n))
}

/// The 1-based channel a port belongs to, from its numeric suffix
/// (`playback_97` → `97`). See [`split_port_number`].
#[must_use]
pub fn channel_of_port(port_name: &str) -> Option<u32> {
    split_port_number(port_name).and_then(|(_, n)| u32::try_from(n).ok())
}

/// Node name for a virtual sink ("Stems Bus" → `patchbay.stems_bus`) —
/// shared by the engine (creation) and UIs (live-state matching).
#[must_use]
pub fn sink_node_name(display: &str) -> String {
    format!("patchbay.{}", slug(display))
}

/// `"Stems Bus"` → `stems_bus`: lowercase ASCII alphanumerics, every
/// other char `_`.
fn slug(display: &str) -> String {
    display
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

// ─── Metering ───────────────────────────────────────────────────────────

/// Live peak level for one node, one entry per tapped channel (0.0–1.0).
///
/// `PipeWire`'s registry carries no level, so this comes from recording
/// the node's monitor source and measuring it. Metering costs a process
/// per node, so it is opt-in: a client calls `set_metered` with the
/// nodes it is currently showing and polls `meters` while they're on
/// screen. Nothing is tapped until asked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct MeterLevel {
    /// `node.name` of the metered node.
    pub node_name: String,
    /// Peak per channel since the last read, 0.0–1.0. Empty when the
    /// tap has not produced data yet.
    pub peak: Vec<f32>,
}

// ─── Application streams ────────────────────────────────────────────────

/// A running application's audio stream, as `pipewire-pulse` sees it.
///
/// Port links wire devices; they cannot move a playing app between
/// sinks. That is a sink-input operation, and this is the handle for it
/// — "send Firefox to the Stems bus" without touching Firefox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct AppStream {
    /// Pulse sink-input index — the handle `move_app_stream` takes.
    /// Unstable across restarts; never persist it.
    pub index: u32,
    /// Display name (`application.name`, falling back to the stream or
    /// node name).
    pub app_name: String,
    /// `application.process.binary`, empty when unknown.
    pub binary: String,
    /// What the app calls this stream (`media.name`).
    pub media_name: String,
    /// Index of the sink it currently plays into.
    pub sink_index: u32,
    /// `node.name` of that sink.
    pub sink_name: String,
    /// The stream is paused. Still movable — it will land on the new
    /// sink when it resumes.
    pub corked: bool,
}

// ─── Saved canvas views ─────────────────────────────────────────────────

/// A saved graph-canvas view: pan/zoom/collapse state under a name, so
/// "FOH" / "Broadcast" layouts are one click away on any client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct CanvasView {
    pub name: String,
    pub zoom: f64,
    pub pan_x: f64,
    pub pan_y: f64,
    /// Per-column collapse (Inputs | Applications | Groups | Outputs).
    pub collapsed_cols: Vec<bool>,
    pub hide_unconnected: bool,
    pub hide_monitors: bool,
}

// ─── Clock / latency ────────────────────────────────────────────────────

/// Graph clock defaults, materialized as a `PipeWire` drop-in.
///
/// The runtime-editable version of the flake's `50-quantum.conf`. Zero
/// fields mean "not set here" (fall through to the flake/system
/// config). Applied on `PipeWire` restart.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct ClockDefaults {
    pub quantum: u32,
    pub min_quantum: u32,
    pub max_quantum: u32,
}

/// Per-app latency rule, materialized as a `WirePlumber` drop-in.
///
/// While a matching node is running, the graph runs at `quantum`
/// (`force` = `node.force-quantum`, a hard pin; otherwise
/// `node.latency`, a request the driver honors as the minimum among
/// running nodes). When the app closes, the graph returns to its idle
/// default — that's how REAPER runs at 64 while everything
/// non-critical idles at 1024. Applied when the node is created:
/// restart the app or `WirePlumber` after changing rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct LatencyRule {
    /// `node.name` to match; prefix with `~` for a regex
    /// (`WirePlumber` match syntax).
    pub pattern: String,
    /// Quantum in frames (32…2048).
    pub quantum: u32,
    /// Hard pin (`node.force-quantum`) instead of a request.
    pub force: bool,
}

/// Live graph clock settings (from `pw-metadata -n settings`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct ClockInfo {
    pub rate: u32,
    pub quantum: u32,
    /// Forced quantum, `0` when automatic.
    pub force_quantum: u32,
    /// Forced rate, `0` when automatic.
    pub force_rate: u32,
    pub min_quantum: u32,
    pub max_quantum: u32,
}

// ─── Dante / Inferno stack ──────────────────────────────────────────────

/// One systemd unit's state within the Dante stack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct UnitStatus {
    pub unit: String,
    /// `active` / `inactive` / `failed` / `activating` / …
    pub state: String,
}

/// One managed audio-stack service (systemd user unit).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct ServiceStatus {
    /// Unit name (`pipewire.service`, `statime-inferno.service`, …).
    pub unit: String,
    /// Short display label ("`PipeWire`", "PTP clock (statime)").
    pub label: String,
    /// `ActiveState`: active / inactive / failed / activating / …
    pub state: String,
    /// `SubState`: running / dead / failed / start-pre / …
    pub sub_state: String,
    /// Whether the unit exists on this host at all.
    pub present: bool,
}

/// Action on a managed service.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
}

// ─── Dante network (ARC control via inferno-net) ────────────────────────

/// A channel on a Dante device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct DanteChannel {
    /// 1-based channel number.
    pub number: u32,
    pub name: String,
}

/// One RX channel's subscription state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct DanteSubscription {
    /// RX channel number on the owning device.
    pub rx_channel: u32,
    /// Subscribed-to TX channel name (empty = unsubscribed).
    pub tx_channel: String,
    /// Subscribed-to TX device name.
    pub tx_device: String,
    /// Raw ARC subscription status ([`Self::is_connected`]).
    pub status: u32,
}

impl DanteSubscription {
    /// Audio arrives: ARC status 9 (dynamic, unicast), 10 (static) or 14
    /// (manual). **1 is not one of them**: it is *unresolved*, what a
    /// receiver reports while its transmitter or channel can't be found
    /// (Audinate hardware and Inferno alike).
    #[must_use]
    pub const fn is_connected(&self) -> bool {
        matches!(self.status, 9 | 10 | 14)
    }
}

/// A Dante device with its channel lists + live subscriptions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct DanteDevice {
    pub name: String,
    pub ip: String,
    pub arc_port: u16,
    pub tx: Vec<DanteChannel>,
    pub rx: Vec<DanteChannel>,
    pub subscriptions: Vec<DanteSubscription>,
    /// Channel query failed (device visible on mDNS but ARC timed out).
    pub unreachable: bool,
}

/// A persisted snapshot of one Dante device's routing: its TX/RX
/// channel NAMES plus its live subscriptions.
///
/// Saved so the studio's Dante patch (Galaxy32 → Inferno, etc.)
/// survives power-cycles and can be re-applied with one command, and so
/// channel names are available offline for name-addressed routing. IP /
/// ARC port are rediscovered on each scan, so they aren't stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct DanteDeviceConfig {
    pub name: String,
    pub tx: Vec<DanteChannel>,
    pub rx: Vec<DanteChannel>,
    pub subscriptions: Vec<DanteSubscription>,
}

impl DanteDeviceConfig {
    /// Drop the transient live fields (`ip` / `arc_port` / `unreachable`) from
    /// a scanned device to get the persistable form.
    #[must_use]
    pub fn from_device(d: &DanteDevice) -> Self {
        Self {
            name: d.name.clone(),
            tx: d.tx.clone(),
            rx: d.rx.clone(),
            subscriptions: d.subscriptions.clone(),
        }
    }
}

/// State of the `dante.target` `AoIP` stack on this host.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct DanteStatus {
    /// Whether `dante.target` exists on this host at all.
    pub installed: bool,
    /// Whether the target is active.
    pub active: bool,
    pub units: Vec<UnitStatus>,
}

// ─── Host privacy permissions (macOS) ───────────────────────────────────

/// Privacy permissions of the process serving the engine. On macOS they
/// belong to `Patchbay.app` (when the engine runs inside it) or to the
/// terminal that launched a headless `patchbay serve`.
///
/// Each state is one of `granted`, `denied`, `restricted`,
/// `not_determined`, `unknown`, or `not_applicable` (not macOS).
/// `local_network` can only be probed, not queried, so it is `granted`
/// or `blocked` (denied or not answered yet), or `unknown`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct PermissionsStatus {
    /// `macos`, `linux`, …
    pub platform: String,
    /// The engine runs inside `Patchbay.app`, which owns the grants.
    pub bundled: bool,
    /// System Audio Recording (Core Audio process taps).
    pub system_audio_recording: String,
    /// Microphone / audio-interface input.
    pub microphone: String,
    /// Local Network (Dante, Yamaha TF, … discovery on the LAN).
    pub local_network: String,
    /// A request flow (prompts / alert) is running right now.
    pub requesting: bool,
    /// Unix seconds of the last full check, `0` if never.
    pub checked_at: u64,
    /// What to do next, for humans and agents.
    pub note: String,
}

/// Another Patchbay engine on the network — another machine whose audio
/// this UI can switch to.
///
/// Engines never talk to each other: this is only an address book (plus
/// what Bonjour can see), served so that every UI attached to this
/// engine — the desktop window, a phone — offers the same machines. The
/// UI dials `addr` itself.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Facet)]
pub struct PatchbayHost {
    /// What to call it: the machine's name without `.local` (`airlock`).
    pub name: String,
    /// `host:port` of its RPC (`thebattleship.local:4046`) — what it is
    /// known by, and the first thing to dial.
    pub addr: String,
    /// Other `ip:port`s it advertises. A machine on several networks is
    /// only reachable on one of them from any given phone, and not every
    /// client can resolve `.local`, so a UI races these with `addr`.
    #[serde(default)]
    #[facet(default)]
    pub addrs: Vec<String>,
    /// In this engine's saved list (added by someone, survives restarts).
    pub saved: bool,
    /// Currently advertising itself on the local network.
    pub discovered: bool,
}

/// The engines a UI can switch between, as this engine knows them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Facet)]
pub struct HostsStatus {
    /// This engine's own machine name (`airlock`).
    pub this: String,
    /// Saved hosts first (in the order they were added), then hosts that
    /// are only discovered. Never includes this engine itself.
    #[serde(default)]
    #[facet(default)]
    pub hosts: Vec<PatchbayHost>,
    /// Why discovery isn't finding anything, when it can't (empty = fine).
    #[serde(default)]
    #[facet(default)]
    pub discovery_note: String,
}

/// What this engine runs with (`patchbay status`, `patchbay health`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Facet)]
pub struct EngineInfo {
    /// The `PipeWire` connection: `on`, `off` (`PATCHBAY_PIPEWIRE=off`: no
    /// graph), or `unsupported` (not Linux).
    pub pipewire: String,
    /// Whether the device layer runs (`PATCHBAY_DEVICES=off` turns it off).
    pub devices: bool,
}

/// Where the RPC and the browser remote listen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, Facet)]
pub struct ListenAddress {
    /// What the running process actually bound.
    pub current: String,
    /// What it will bind next start (`current` until changed).
    pub configured: String,
    /// Reachable from other machines (not a loopback address).
    pub lan: bool,
    /// URLs to open the browser remote, best first — the `.local`
    /// hostname, then the IP addresses that are actually up.
    #[serde(default)]
    #[facet(default)]
    pub urls: Vec<String>,
    /// Empty when the remote is embedded; otherwise why it isn't served.
    #[serde(default)]
    #[facet(default)]
    pub web_note: String,
}

#[cfg(test)]
mod stereo_pairs {
    use super::*;

    #[test]
    fn recognises_l_r_halves_with_and_without_tags() {
        assert_eq!(stereo_base("OH L", "OH R").as_deref(), Some("OH"));
        assert_eq!(
            stereo_base("Vox 1 L [DSP]", "Vox 1 R [DSP]").as_deref(),
            Some("Vox 1 [DSP]")
        );
        assert_eq!(stereo_base("OH R", "OH L"), None);
        assert_eq!(stereo_base("Guitar 1 L", "Guitar 2 R"), None);
        assert_eq!(stereo_base("Vox 1 L [DSP]", "Vox 1 R"), None);
        assert_eq!(stereo_base(" L", " R"), None);
    }

    #[test]
    fn naming_a_pair_once_names_both_halves() {
        assert_eq!(stereo_names("OH"), ("OH L".to_owned(), "OH R".to_owned()));
        assert_eq!(
            stereo_names("Vox 1 [DSP]"),
            ("Vox 1 L [DSP]".to_owned(), "Vox 1 R [DSP]".to_owned())
        );
        let (l, r) = stereo_names("Vox 9 [Engineer] [DSP]");
        assert_eq!(l, "Vox 9 L [Engineer] [DSP]");
        assert_eq!(
            stereo_base(&l, &r).as_deref(),
            Some("Vox 9 [Engineer] [DSP]")
        );
    }

    #[test]
    fn infers_adjacent_pairs_only() {
        let names = ["OH L", "OH R", "Bass DI", "Keys L", "Keys R", "Odd L"];
        let bus = InputBus {
            name: "B".to_owned(),
            channels: 8,
            first_channel: 1,
            slots: names
                .iter()
                .zip(1..)
                .map(|(n, slot)| BusSlot {
                    slot,
                    name: (*n).to_owned(),
                    ..BusSlot::default()
                })
                .collect(),
            pairs: Vec::new(),
        };
        assert_eq!(
            infer_pairs(&bus),
            vec![
                SlotPair { left: 1, right: 2 },
                SlotPair { left: 4, right: 5 }
            ]
        );
    }
}
