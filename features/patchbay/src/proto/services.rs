//! Service trait for the patchbay domain.
//!
//! One service covers the whole surface: graph snapshot + live events,
//! link create/destroy, presets, aliases, clock control, and the Dante
//! stack. Served by the `patchbay` engine crate; consumed in-process by
//! the desktop app and over ws/iroh by remotes.

use facet::Facet;
use serde::{Deserialize, Serialize};

// `Facet`'s derive for a `#[repr(C)]` enum generates discriminant
// arithmetic we don't control, and the lint attributes to the derive
// token rather than the item — so the allow has to scope a module.
// Nothing hand-written in here does arithmetic.
mod error {
    #![allow(clippy::arithmetic_side_effects)]

    use super::{Deserialize, Facet, Serialize};

    /// Typed error for patchbay service boundaries.
    #[repr(C)]
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet, thiserror::Error)]
    pub enum PatchbayError {
        /// Entity not found (port, link, preset, …).
        #[error("{entity} not found: {id}")]
        NotFound { entity: String, id: String },

        /// The `PipeWire` engine isn't running (no daemon, engine thread died).
        #[error("pipewire engine unavailable: {0}")]
        EngineUnavailable(String),

        /// Catch-all for unexpected failures.
        #[error("internal error: {0}")]
        Internal(String),

        /// An external device refused or failed an operation. `code`
        /// is a stable `snake_case` tag for agents (`offline`,
        /// `timeout`, `unknown_param`, `unknown_port`, `invalid_value`,
        /// `read_only`, `disruptive_write`, `unsupported`, `protocol`,
        /// `transport`, `ambiguous_device`).
        #[error("device error ({code}): {message}")]
        Device { code: String, message: String },
    }

    impl PatchbayError {
        /// A "no such thing" error naming what was looked up and by what.
        pub fn not_found(entity: impl Into<String>, id: &impl ToString) -> Self {
            Self::NotFound {
                entity: entity.into(),
                id: id.to_string(),
            }
        }
    }

    impl PatchbayError {
        /// A [`PatchbayError::Device`] with a stable code.
        pub fn device(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self::Device {
                code: code.into(),
                message: message.into(),
            }
        }
    }

    impl From<String> for PatchbayError {
        fn from(s: String) -> Self {
            Self::Internal(s)
        }
    }
}

pub use error::PatchbayError;

pub mod patchbay_service {
    // The `#[architect::rpc]` macro expands to items that reference
    // every type in the trait signature, so they are all named here. Not `use super::*`: that glob would also bring
    // back the aliases the parent re-exports from this module
    // (`PatchbayServiceDispatcher`, `patchbay_service_service_descriptor`),
    // which collide with the macro's own items of the same names
    // (`ambiguous_import_visibilities`, rust-lang/rust#149145).
    use super::PatchbayError;
    use crate::proto::changes::{
        ChangeOutcome, ChangePlan, ChangeRequest, JournalEntry, UndoRequest,
    };
    use crate::proto::devices::{
        DeviceChannel, DeviceCrosspoint, DeviceEventWire, DeviceMetersView, DeviceParamValue,
        DeviceRestoreReport, DeviceSnapshotInfo, DeviceSummary, DeviceView, FamilyInfo, ParamView,
    };
    use crate::proto::flow::{FlowGraph, SignalSource};
    use crate::proto::mixes::{
        AggregateView, AppMeter, HostOverview, HostTargets, MixConfig, MixMeters, MixView,
        VirtualDeviceView, VirtualDevicesStatus,
    };
    use crate::proto::naming::{ChannelNameEntry, DevicePortNames};
    use crate::proto::rig::{
        ClockReport, DantePruneFilter, DantePrunePlan, DanteRemoveReport, RecoveryConfig,
        RecoveryStatus,
    };
    use crate::proto::scenes::{RigScene, SceneInfo, SceneRecall, SceneReport, SceneSave};
    use crate::proto::types::{
        AliasEntry, AppStream, ApplyReport, CanvasView, ClockDefaults, ClockInfo, ColorEntry,
        DanteDevice, DanteDeviceConfig, DanteStatus, EngineInfo, GraphEvent, GraphSnapshot,
        HostsStatus, IconEntry, LatencyRule, ListenAddress, MeterLevel, NamedRoute,
        PermissionsStatus, RoutingPreset, ServiceAction, ServiceStatus, VirtualSink,
    };
    use crate::proto::types::{InputBus, RouteEndpoint};

    #[architect::rpc]
    pub trait PatchbayService {
        // ── Graph ────────────────────────────────────────────────────

        /// Complete current graph. Render from this, then apply
        /// `graph_events` incrementally.
        async fn graph(&self) -> Result<GraphSnapshot, PatchbayError>;

        /// Create a link between an output port and an input port
        /// (global ids). Created with `object.linger` so it survives
        /// the app exiting.
        async fn create_link(&self, output_port: u32, input_port: u32)
        -> Result<(), PatchbayError>;

        /// Destroy a link by global id.
        async fn destroy_link(&self, link_id: u32) -> Result<(), PatchbayError>;

        /// Bulk 1:1 wiring: link `output_node`'s output ports to
        /// `input_node`'s input ports paired by numeric suffix
        /// (`out7`/`playback_7` → channel 7). The direct-path tool —
        /// plain links add zero latency, unlike loopback sinks.
        /// Returns the number of links created.
        async fn connect_one_to_one(
            &self,
            output_node: String,
            input_node: String,
        ) -> Result<u32, PatchbayError>;

        /// Destroy every link running from `output_node` into
        /// `input_node`. Returns the number destroyed.
        async fn disconnect_nodes(
            &self,
            output_node: String,
            input_node: String,
        ) -> Result<u32, PatchbayError>;

        /// Every graph change, as it happens.
        #[subscribe]
        fn graph_events(&self) -> GraphEvent;

        // ── Presets (connection memory) ──────────────────────────────

        async fn list_presets(&self) -> Result<Vec<RoutingPreset>, PatchbayError>;

        /// Snapshot the current connections into a named preset
        /// (overwrites an existing preset of the same name).
        async fn save_preset(
            &self,
            name: String,
            description: String,
        ) -> Result<RoutingPreset, PatchbayError>;

        /// Re-apply a preset: create every remembered link whose
        /// endpoints exist. `exclusive` also destroys current links
        /// that are NOT in the preset (full-state restore).
        async fn apply_preset(
            &self,
            name: String,
            exclusive: bool,
        ) -> Result<ApplyReport, PatchbayError>;

        async fn delete_preset(&self, name: String) -> Result<(), PatchbayError>;

        // ── Named routes (explicit auto-connect) ─────────────────────

        async fn routes(&self) -> Result<Vec<NamedRoute>, PatchbayError>;

        /// Add or replace a named route (upsert by `route.name`).
        async fn set_route(&self, route: NamedRoute) -> Result<(), PatchbayError>;

        async fn delete_route(&self, name: String) -> Result<(), PatchbayError>;

        /// Resolve + apply every enabled route against the live graph
        /// now (idempotent — creates only missing links). Returns the
        /// number of links created. Routes also apply automatically
        /// whenever the graph settles after a node/port change.
        async fn apply_routes(&self) -> Result<u32, PatchbayError>;

        // ── Aliases (pretty names) ───────────────────────────────────

        /// Every alias in effect: the user's own, then the names derived
        /// from the devices' routing (`port_names`) for every port the
        /// user has not named. A user alias always wins.
        async fn aliases(&self) -> Result<Vec<AliasEntry>, PatchbayError>;

        /// Set a display alias for `"node.name"` or `"node.name:port.name"`.
        /// An empty alias clears the entry.
        async fn set_alias(&self, target: String, alias: String) -> Result<(), PatchbayError>;

        // ── Application streams ──────────────────────────────────────

        /// Applications currently playing audio, with the sink each one
        /// is playing into.
        async fn app_streams(&self) -> Result<Vec<AppStream>, PatchbayError>;

        /// Move a playing application's audio to `sink` (a `node.name`,
        /// e.g. a patchbay virtual sink).
        ///
        /// Takes the stream's `index` from [`AppStream`] — indices are
        /// unstable, so list immediately before moving.
        async fn move_app_stream(&self, index: u32, sink: String) -> Result<(), PatchbayError>;

        // ── Metering ─────────────────────────────────────────────────

        /// Declare which nodes should be metered, by `node.name`.
        ///
        /// Replaces the whole set: pass what is currently on screen,
        /// pass empty to stop metering. Each tapped node costs a `parec`
        /// child process, so this is deliberately explicit rather than
        /// metering everything. Returns the number of live taps.
        async fn set_metered(&self, nodes: Vec<String>) -> Result<u32, PatchbayError>;

        /// Current peak levels for every metered node.
        ///
        /// Poll this while meters are visible; a node whose tap has gone
        /// quiet or failed reports silence rather than a stale value.
        async fn meters(&self) -> Result<Vec<MeterLevel>, PatchbayError>;

        /// Set many aliases at once, persisted as ONE write.
        ///
        /// Naming a 128-channel bank one `set_alias` at a time meant 128
        /// round-trips AND 128 full rewrites of the config file; this is
        /// the bulk path every importer/renamer should use.
        async fn set_aliases(&self, entries: Vec<AliasEntry>) -> Result<u32, PatchbayError>;

        /// Pull channel names from a REAPER `ChanMap` (`nameN=Label`,
        /// 0-based → channel N+1) into port aliases on `node`: every
        /// port whose numeric suffix is N+1 (playback/capture/monitor)
        /// gets the label. Empty `path` = the host's default chanmap
        /// (`~/.fasttrackstudio/Reaper/ChanMaps/<hostname>.ReaperChanMap`).
        /// Returns the number of aliases written.
        async fn import_chanmap(&self, node: String, path: String) -> Result<u32, PatchbayError>;

        /// Push `node`'s port aliases back into a REAPER `ChanMap`'s
        /// `nameN=` lines (other lines preserved; file created if
        /// missing). Empty `path` = the host default. Returns the
        /// number of channel names written.
        async fn export_chanmap(&self, node: String, path: String) -> Result<u32, PatchbayError>;

        /// Alias `node`'s ports from a live Dante device's channel names
        /// over ARC — the network-sourced sibling of `import_chanmap`.
        /// `direction` is `"rx"` (received channels → name the
        /// capture/input proxy, e.g. `daw_inputs`) or `"tx"` (transmitted
        /// channels → name the playback/output proxy, e.g. `daw`). Ports
        /// are matched to channels by numeric suffix, so device channel
        /// 57 ("Engineer Vocal [DSP]") names `capture_57` — this only
        /// lines up when the device's channel numbering matches the
        /// node's port numbering 1:1.
        ///
        /// `device` must be a name from `dante_network()`. NOTE: the
        /// local Inferno virtual soundcard does not currently advertise
        /// itself in mDNS discovery (it appears only as a subscription
        /// *source*, e.g. `THEBATTLESHIP`), so naming a proxy from the
        /// local Inferno's own labels is not yet possible here — target
        /// a discovered console/interface whose numbering matches. Empty
        /// `device` falls back to the first discovered device. Returns
        /// the number of aliases written.
        async fn import_inferno_names(
            &self,
            node: String,
            device: String,
            direction: String,
        ) -> Result<u32, PatchbayError>;

        // ── Virtual sinks (named buses) ──────────────────────────────

        /// The persisted virtual sinks (whether or not currently live).
        async fn virtual_sinks(&self) -> Result<Vec<VirtualSink>, PatchbayError>;

        /// Persist a virtual sink and create it in the live graph.
        /// Re-created automatically on engine (re)connect.
        async fn add_virtual_sink(&self, sink: VirtualSink) -> Result<(), PatchbayError>;

        /// Remove a virtual sink from config and destroy its live node
        /// (if present). Only nodes carrying `patchbay.virtual` are
        /// ever destroyed.
        async fn remove_virtual_sink(&self, name: String) -> Result<(), PatchbayError>;

        // ── Input buses (fixed recording slots) ──────────────────────

        /// The persisted input buses (whether or not currently live).
        async fn input_buses(&self) -> Result<Vec<InputBus>, PatchbayError>;

        /// Create an input bus (`channels` 1–64) and its live node. An
        /// existing live node of the same name is adopted, never
        /// duplicated. Fails if a bus of that name is already configured.
        async fn add_input_bus(&self, bus: InputBus) -> Result<InputBus, PatchbayError>;

        /// Forget an input bus: drop its config, its slot aliases, and
        /// destroy its live node (only a node patchbay tagged as a bus).
        async fn remove_input_bus(&self, name: String) -> Result<(), PatchbayError>;

        /// Name slot `slot` (1-based); empty = make it a spare. Port
        /// aliases on `input_AUXn` and `capture_AUXn` follow.
        async fn name_bus_slot(
            &self,
            bus: String,
            slot: u32,
            name: String,
        ) -> Result<InputBus, PatchbayError>;

        /// Bind slot `slot` to an output port (`source.node` = node
        /// label, `node.name` or alias; `source.port` = port name or
        /// alias). An empty `source.port` unbinds and removes the live
        /// link. A live node is stored by its stable label when that is
        /// unambiguous, so a re-enumerated device lands in the same slot.
        async fn bind_bus_slot(
            &self,
            bus: String,
            slot: u32,
            source: RouteEndpoint,
        ) -> Result<InputBus, PatchbayError>;

        /// Make slots `left`/`right` a stereo pair (`right == 0`
        /// dissolves the pair `left` belongs to).
        async fn set_bus_pair(
            &self,
            bus: String,
            left: u32,
            right: u32,
        ) -> Result<InputBus, PatchbayError>;

        /// Name the stereo pair starting at `left` once: `"OH"` names
        /// the slots `"OH L"` / `"OH R"` (`"Vox 1 [DSP]"` →
        /// `"Vox 1 L [DSP]"`). Empty clears both.
        async fn name_bus_pair(
            &self,
            bus: String,
            left: u32,
            name: String,
        ) -> Result<InputBus, PatchbayError>;

        /// Bind the stereo pair at `left` to a source pair in one step:
        /// `sources[0]` → left slot, `sources[1]` → right slot. Empty
        /// ports unbind both.
        async fn bind_bus_pair(
            &self,
            bus: String,
            left: u32,
            sources: Vec<RouteEndpoint>,
        ) -> Result<InputBus, PatchbayError>;

        /// Name slots from a REAPER `ChanMap`: DAW channel
        /// `first_channel + slot - 1` names slot `slot`; `"N - "` is
        /// stripped and `Spare` reads as empty. Stereo pairs are
        /// inferred for adjacent L/R names not already paired. Empty
        /// `bus` = every bus. Returns the number of slots named.
        async fn import_bus_chanmap(&self, bus: String, path: String)
        -> Result<u32, PatchbayError>;

        /// Write every input bus as ONE REAPER `ChanMap` (each bus at its
        /// `first_channel`, spares as `Spare`) to each of `paths`; empty
        /// = `~/.fasttrackstudio/Reaper/ChanMaps/<host>-<N>` and, when
        /// that directory exists, `~/.config/REAPER/ChanMaps/<host>-<N>`.
        /// Refuses the host's default chanmap. Returns the paths written.
        async fn export_bus_chanmap(
            &self,
            paths: Vec<String>,
        ) -> Result<Vec<String>, PatchbayError>;

        // ── Saved canvas views ───────────────────────────────────────

        async fn views(&self) -> Result<Vec<CanvasView>, PatchbayError>;

        /// Save (upsert) a canvas view.
        async fn save_view(&self, view: CanvasView) -> Result<(), PatchbayError>;

        async fn delete_view(&self, name: String) -> Result<(), PatchbayError>;

        // ── Colors (cable/port identity) ─────────────────────────────

        async fn colors(&self) -> Result<Vec<ColorEntry>, PatchbayError>;

        /// Set a color for `"node.name"` or `"node.name:port.name"`.
        /// An empty color clears the entry.
        async fn set_color(&self, target: String, color: String) -> Result<(), PatchbayError>;

        // ── Icons ────────────────────────────────────────────────────

        /// Resolve the given freedesktop icon names against this host's
        /// icon themes and return each hit as a `data:` URI. Unknown
        /// names are simply absent from the result.
        async fn icons(&self, names: Vec<String>) -> Result<Vec<IconEntry>, PatchbayError>;

        // ── Clock ────────────────────────────────────────────────────

        async fn clock(&self) -> Result<ClockInfo, PatchbayError>;

        /// Force the graph quantum (frames); `0` returns to automatic.
        async fn force_quantum(&self, frames: u32) -> Result<(), PatchbayError>;

        /// The patchbay-owned clock-defaults drop-in (zeros = none).
        async fn clock_defaults(&self) -> Result<ClockDefaults, PatchbayError>;

        /// Write (all-zero = delete) the clock-defaults drop-in. Wins
        /// over the flake's 50-quantum.conf by filename ordering;
        /// applied on `PipeWire` restart (services panel).
        async fn set_clock_defaults(&self, defaults: ClockDefaults) -> Result<(), PatchbayError>;

        // ── Per-app latency rules ────────────────────────────────────

        async fn latency_rules(&self) -> Result<Vec<LatencyRule>, PatchbayError>;

        /// Add or replace the rule for `rule.pattern` and rewrite the
        /// `WirePlumber` drop-in. Takes effect when a matching node is
        /// (re)created — restart the app or `WirePlumber`.
        async fn set_latency_rule(&self, rule: LatencyRule) -> Result<(), PatchbayError>;

        /// Remove the rule matching `pattern` and rewrite the drop-in.
        async fn remove_latency_rule(&self, pattern: String) -> Result<(), PatchbayError>;

        // ── Dante / Inferno stack ────────────────────────────────────

        async fn dante_status(&self) -> Result<DanteStatus, PatchbayError>;

        /// Bring `dante.target` up or down (systemd user unit).
        async fn set_dante(&self, on: bool) -> Result<(), PatchbayError>;

        // ── Managed services (rig health) ────────────────────────────

        /// Status of every managed audio-stack unit (`PipeWire`,
        /// `WirePlumber`, statime, Inferno nodes, routing links, …).
        async fn services(&self) -> Result<Vec<ServiceStatus>, PatchbayError>;

        /// Start/stop/restart one managed unit. Only whitelisted units
        /// are accepted — this is not a general systemctl proxy.
        async fn service_action(
            &self,
            unit: String,
            action: ServiceAction,
        ) -> Result<(), PatchbayError>;

        // ── Dante network (ARC routing grid) ─────────────────────────

        /// Discover Dante devices (mDNS) and fetch each one's TX/RX
        /// channel lists + live subscriptions over ARC. Slowish
        /// (seconds — network round-trips); call on demand.
        async fn dante_network(&self) -> Result<Vec<DanteDevice>, PatchbayError>;

        /// Subscribe `rx_device`'s channel `rx_channel` to
        /// `tx_device`'s channel named `tx_channel`.
        async fn dante_subscribe(
            &self,
            rx_device: String,
            rx_channel: u32,
            tx_device: String,
            tx_channel: String,
        ) -> Result<(), PatchbayError>;

        /// Clear the subscription on `rx_device`'s channel `rx_channel`.
        async fn dante_unsubscribe(
            &self,
            rx_device: String,
            rx_channel: u32,
        ) -> Result<(), PatchbayError>;

        // ── Dante config (persisted routing) ─────────────────────────

        /// The saved Dante routing snapshot (channel names +
        /// subscriptions of every device), from config.
        async fn dante_config(&self) -> Result<Vec<DanteDeviceConfig>, PatchbayError>;

        /// Scan the live Dante network (mDNS + ARC) and persist a
        /// snapshot of every reachable device — its TX/RX channel names
        /// and subscriptions. Returns the number of devices saved.
        async fn save_dante_config(&self) -> Result<u32, PatchbayError>;

        /// Re-apply the saved subscriptions to the live network:
        /// non-destructive (only sets subscriptions that differ from
        /// what's live, never clears anything). Returns the number of
        /// subscriptions (re)applied. This writes to the Dante hardware
        /// over ARC — an explicit, on-demand restore, never automatic.
        async fn apply_dante_config(&self) -> Result<u32, PatchbayError>;

        // ── Mixes (Loopback / OBS-style host audio) ─────────────────
        //
        // Sources (apps, input devices, system audio) summed into outputs
        // (e.g. the "Broadcast" virtual mic). Needs macOS; elsewhere
        // `host_targets().supported` is false and mixes stay stopped.

        /// Every saved mix with its live state.
        async fn list_mixes(&self) -> Result<Vec<MixView>, PatchbayError>;

        /// Create or replace a mix (by name) and (re)start it.
        async fn save_mix(&self, mix: MixConfig) -> Result<MixView, PatchbayError>;

        /// Stop and delete a mix.
        async fn delete_mix(&self, name: String) -> Result<(), PatchbayError>;

        /// Change a source's gain / mute live (and save it).
        async fn set_mix_source(
            &self,
            name: String,
            index: u32,
            gain_db: f64,
            muted: bool,
        ) -> Result<(), PatchbayError>;

        /// Change an output's gain / mute live (and save it).
        async fn set_mix_output(
            &self,
            name: String,
            index: u32,
            gain_db: f64,
            muted: bool,
        ) -> Result<(), PatchbayError>;

        /// Peak levels of every running mix since the previous call.
        async fn mix_meters(&self) -> Result<Vec<MixMeters>, PatchbayError>;

        /// Apps and devices a mix can use on this host.
        async fn host_targets(&self) -> Result<HostTargets, PatchbayError>;

        /// Everything the dashboard shows — apps with the devices they
        /// are playing to, devices, virtual devices, aggregates, mixes
        /// and anything wrong — in one read, so a live view costs one
        /// round-trip rather than ten.
        async fn host_overview(&self) -> Result<HostOverview, PatchbayError>;

        /// Peak level of every app the metering probe covers, since the
        /// previous call.
        ///
        /// Metering an app costs a process tap, so the probe follows
        /// what is actually playing and is capped; an app that isn't
        /// covered simply has no entry. Taps here never mute — this
        /// only reads.
        async fn app_meters(&self) -> Result<Vec<AppMeter>, PatchbayError>;

        // ── Virtual devices (Patchbay.driver, macOS) ─────────────────
        //
        // Loopback devices managed at runtime — no coreaudiod restart.
        // `device` accepts the uid or the display name.

        /// Whether the driver is loaded, and the devices it publishes.
        async fn virtual_devices(&self) -> Result<VirtualDevicesStatus, PatchbayError>;

        /// Create a virtual device (`channels` 1–64).
        async fn create_virtual_device(
            &self,
            name: String,
            channels: u32,
        ) -> Result<VirtualDeviceView, PatchbayError>;

        /// Rename a virtual device (its uid — and apps' selection — stays).
        async fn rename_virtual_device(
            &self,
            device: String,
            name: String,
        ) -> Result<(), PatchbayError>;

        /// Remove a virtual device.
        async fn remove_virtual_device(&self, device: String) -> Result<(), PatchbayError>;

        /// Public aggregate devices Patchbay made.
        async fn aggregates(&self) -> Result<Vec<AggregateView>, PatchbayError>;

        /// Create a public aggregate of `devices` (uids; the first clocks
        /// it), e.g. Galaxy32 + Patchbay for a DAW.
        async fn create_aggregate(
            &self,
            name: String,
            devices: Vec<String>,
        ) -> Result<AggregateView, PatchbayError>;

        /// Remove an aggregate Patchbay made (by uid).
        async fn remove_aggregate(&self, uid: String) -> Result<(), PatchbayError>;

        // ── External devices (hardware adapters) ─────────────────────
        //
        // `id` everywhere accepts the device id (`vendor:model:serial`),
        // the config entry name, or a unique case-insensitive substring
        // of id / model / serial. Channels on the wire are 0-based.

        /// Every configured device and its link state (no device I/O).
        async fn list_devices(&self) -> Result<Vec<DeviceSummary>, PatchbayError>;

        /// The device families this engine can connect, in order: each
        /// one's config kind, platforms and whether it runs here.
        async fn families(&self) -> Result<Vec<FamilyInfo>, PatchbayError>;

        /// Full state read from the device now: port groups,
        /// crosspoints, params.
        async fn device(&self, id: String) -> Result<DeviceView, PatchbayError>;

        /// Params whose path is inside `prefix` (whole segments; empty =
        /// all), read from the device now.
        async fn device_params(
            &self,
            id: String,
            prefix: String,
        ) -> Result<Vec<ParamView>, PatchbayError>;

        /// Write one param. Disruptive params (clock, sample rate) are
        /// refused unless `allow_disruptive`. Returns the param as read
        /// back from the device after the write.
        async fn set_device_param(
            &self,
            id: String,
            path: String,
            value: DeviceParamValue,
            allow_disruptive: bool,
        ) -> Result<ParamView, PatchbayError>;

        /// Patch `source` (or nothing) into router output `output`.
        /// Returns the crosspoint as read back from the device.
        async fn set_device_route(
            &self,
            id: String,
            output: DeviceChannel,
            source: Option<DeviceChannel>,
        ) -> Result<DeviceCrosspoint, PatchbayError>;

        /// Every device event (all devices, tagged with the id).
        #[subscribe]
        fn device_events(&self) -> DeviceEventWire;

        /// The device's level meters (peak dBFS and clip per channel),
        /// read now. On demand: each call keeps the device's meter stream
        /// on for a few seconds, and it stops by itself once nobody asks,
        /// so poll while showing them.
        async fn device_meters(&self, id: String) -> Result<DeviceMetersView, PatchbayError>;

        /// [`Self::device_meters`] for every configured device; a device
        /// that is offline or has no meters says why in `error`.
        async fn all_device_meters(&self) -> Result<Vec<DeviceMetersView>, PatchbayError>;

        /// Save the device's current writable params + crosspoints under
        /// `name` (upsert). `include` / `exclude` are path prefixes
        /// (`mixer/1/strip/16`, `route/DIGI_OUT0`); empty include = all.
        async fn save_device_snapshot(
            &self,
            id: String,
            name: String,
            include: Vec<String>,
            exclude: Vec<String>,
        ) -> Result<DeviceSnapshotInfo, PatchbayError>;

        async fn list_device_snapshots(&self) -> Result<Vec<DeviceSnapshotInfo>, PatchbayError>;

        async fn delete_device_snapshot(&self, name: String) -> Result<(), PatchbayError>;

        /// What `restore_device_snapshot` would change right now (reads
        /// the live device, writes nothing). `only` narrows the plan to
        /// path prefixes (empty = the whole snapshot).
        async fn diff_device_snapshot(
            &self,
            name: String,
            only: Vec<String>,
            allow_disruptive: bool,
        ) -> Result<DeviceRestoreReport, PatchbayError>;

        /// Diff against live, then write ONLY the differences (params via
        /// set_param, crosspoints via set_route) and report per item.
        /// `dry_run` = plan only.
        async fn restore_device_snapshot(
            &self,
            name: String,
            only: Vec<String>,
            dry_run: bool,
            allow_disruptive: bool,
        ) -> Result<DeviceRestoreReport, PatchbayError>;

        // ── Changes: dry run, batch, journal, undo ───────────────────

        /// What applying `request` would do right now: every link added
        /// or removed and every value old → new, step by step, with the
        /// reason a step is skipped or would refuse the request. Writes
        /// nothing.
        async fn plan_changes(&self, request: ChangeRequest) -> Result<ChangePlan, PatchbayError>;

        /// Re-plan `request` against the live rig and, unless a step is
        /// blocked, execute its changes and journal them as ONE entry
        /// (so one `undo` reverts the whole batch). A blocked plan comes
        /// back with `applied: false` and nothing touched.
        async fn apply_changes(
            &self,
            request: ChangeRequest,
        ) -> Result<ChangeOutcome, PatchbayError>;

        /// The request applying preset `name` makes now (its links; with
        /// `exclusive`, the removal of every other link). Plan it with
        /// `plan_changes` for a dry run, apply it with `apply_changes`.
        async fn preset_changes(
            &self,
            name: String,
            exclusive: bool,
        ) -> Result<ChangeRequest, PatchbayError>;

        /// The newest `limit` journal entries (0 = all), newest first.
        async fn history(&self, limit: u32) -> Result<Vec<JournalEntry>, PatchbayError>;

        /// Revert journal entries by replaying their inverses newest
        /// first. Refused (`applied: false`, the blocked steps saying
        /// why) when an inverse no longer applies, e.g. a node vanished.
        async fn undo(&self, request: UndoRequest) -> Result<ChangeOutcome, PatchbayError>;
        // ── Rig scenes ───────────────────────────────────────────────

        /// Saved rig scenes (clock, device snapshots, buses, routes,
        /// links under one name).
        async fn list_scenes(&self) -> Result<Vec<SceneInfo>, PatchbayError>;

        /// One saved scene, in full.
        async fn scene(&self, name: String) -> Result<RigScene, PatchbayError>;

        /// Capture the rig into a named scene (upsert): the live clock,
        /// a fresh snapshot of each `capture` device (`<scene>@<device>`)
        /// plus the referenced `snapshots`, the input buses, the named
        /// routes, and the live links (or `preset` by reference).
        async fn save_scene(&self, save: SceneSave) -> Result<SceneInfo, PatchbayError>;

        /// Recall a scene section by section, in order: clock, devices,
        /// buses, routes, links. Each writes only what differs from live;
        /// recall stops at the first section that fails and the report
        /// lists what was already applied. `dry_run` = the diff only.
        /// Disruptive device params and link removal need
        /// `allow_disruptive`; without it they are listed as skipped.
        async fn recall_scene(
            &self,
            name: String,
            recall: SceneRecall,
        ) -> Result<SceneReport, PatchbayError>;

        /// Delete a scene and the device snapshots it captured itself
        /// (unless another scene references them).
        async fn delete_scene(&self, name: String) -> Result<(), PatchbayError>;

        // ── Signal flow ──────────────────────────────────────────────

        /// The whole rig as one graph: every device's routing and inside,
        /// the Dante subscriptions, the driver and the `PipeWire` links,
        /// with the named sources over it. Follow it with
        /// [`crate::proto::trace`]. The Dante part comes from the last
        /// scan; `rescan` waits seconds for a new one. Reads only.
        async fn flow_graph(&self, rescan: bool) -> Result<FlowGraph, PatchbayError>;

        /// The named sources ("Acoustic guitar" and its channels).
        async fn list_sources(&self) -> Result<Vec<SignalSource>, PatchbayError>;

        /// Save a source (upsert by name). Changes no routing. Returns it
        /// as stored.
        async fn save_source(&self, source: SignalSource) -> Result<SignalSource, PatchbayError>;

        /// Forget a source. Changes no routing.
        async fn delete_source(&self, name: String) -> Result<(), PatchbayError>;

        // ── Derived port names ───────────────────────────────────────

        /// What each channel of an interface's host node carries, derived
        /// from the device's live routing, and the ports it landed on.
        /// `device` is any device addressing; empty = every device.
        async fn port_names(&self, device: String) -> Result<Vec<DevicePortNames>, PatchbayError>;

        /// Re-derive now (it also follows every routing/name change on its
        /// own). `import` first adds the vendor's channel names the config
        /// lacks (never overwrites one). Returns how many devices derived.
        async fn refresh_port_names(
            &self,
            device: String,
            import: bool,
        ) -> Result<u32, PatchbayError>;

        /// Patchbay's own name for a device-side channel (`ADAT_IN0:1`,
        /// 1-based), which derived names use; empty clears it.
        async fn set_channel_name(
            &self,
            device: String,
            channel: String,
            name: String,
        ) -> Result<(), PatchbayError>;

        /// Patchbay's channel names for `device`.
        async fn channel_names(
            &self,
            device: String,
        ) -> Result<Vec<ChannelNameEntry>, PatchbayError>;

        // ── Network ──────────────────────────────────────────────────

        /// Where the RPC and the browser remote listen, and where they
        /// will listen next start.
        async fn listen_address(&self) -> Result<ListenAddress, PatchbayError>;

        /// What this engine runs with: whether it is connected to
        /// PipeWire and whether the device layer runs.
        async fn engine_info(&self) -> Result<EngineInfo, PatchbayError>;

        /// Set the listen address (`127.0.0.1:4046` for this machine
        /// only, `0.0.0.0:4046` for the LAN). Saved; it takes effect
        /// when Patchbay next starts, because rebinding a live server
        /// would drop every connected remote.
        ///
        /// **The RPC is unauthenticated.** Anything that can reach it
        /// can re-route this machine's audio and write to the consoles
        /// the device adapters are connected to, so only open it on a
        /// network you control.
        async fn set_listen_address(&self, bind: String) -> Result<ListenAddress, PatchbayError>;

        // ── Other engines ────────────────────────────────────────────

        /// The other Patchbay engines a UI can switch to: this engine's
        /// saved list plus whatever is advertising on the local network.
        /// An address book only — the UI connects to them itself.
        async fn hosts(&self) -> Result<HostsStatus, PatchbayError>;

        /// Save a host (`thebattleship.local`, `10.0.0.12:4046`; the port
        /// defaults to 4046). Idempotent.
        async fn add_host(&self, addr: String) -> Result<HostsStatus, PatchbayError>;

        /// Forget a saved host. It stays listed while it is discovered.
        async fn remove_host(&self, addr: String) -> Result<HostsStatus, PatchbayError>;

        // ── Host privacy permissions (macOS) ─────────────────────────

        /// System Audio Recording / Microphone / Local Network state of
        /// the process serving the engine (`Patchbay.app` when bundled).
        async fn permissions(&self) -> Result<PermissionsStatus, PatchbayError>;

        /// Ask the app to re-run its permission flow: system prompts for
        /// anything undecided, an alert offering System Settings for
        /// anything denied. Returns at once (the flow runs in the app);
        /// poll `permissions` for the outcome.
        async fn request_permissions(&self) -> Result<PermissionsStatus, PatchbayError>;

        // ── Rig: clock, Dante cleanup, recovery ──────────────────────

        /// The whole rig's clock and latency: the master, every device's
        /// sync source / lock / rate as its family reports it, the ALSA
        /// buffering of each hardware node, the graph clock, and the
        /// warnings (rate mismatch, lost or unstable lock, forced
        /// quantum, several free-running clocks). Reads only.
        async fn clock_report(&self) -> Result<ClockReport, PatchbayError>;

        /// Which receive subscriptions a prune would remove: scans the
        /// network (mDNS + ARC, seconds) and selects per `filter`.
        /// Reads only.
        async fn dante_prune_plan(
            &self,
            filter: DantePruneFilter,
        ) -> Result<DantePrunePlan, PatchbayError>;

        /// Clear the subscriptions of `rx_channels` on `rx_device` in
        /// batched ARC requests, then read the device back. **Writes to
        /// the Dante hardware.** `rx_device` must be one the last scan
        /// (`dante_network` / `dante_prune_plan`) found.
        async fn dante_remove_subscriptions(
            &self,
            rx_device: String,
            rx_channels: Vec<u32>,
        ) -> Result<DanteRemoveReport, PatchbayError>;

        /// The recovery supervisor: its policy, each family's state, the
        /// log of what it did, and the findings `health` shows.
        async fn recovery_status(&self) -> Result<RecoveryStatus, PatchbayError>;

        /// Replace (and save) the recovery policy.
        async fn set_recovery(
            &self,
            config: RecoveryConfig,
        ) -> Result<RecoveryStatus, PatchbayError>;
    }
}

pub use patchbay_service::{
    PatchbayService, PatchbayServiceClient, Service as PatchbayServiceLayer,
    layer as patchbay_service_layer, patchbay_service_rpc_service_descriptor,
    patchbay_service_rpc_service_descriptor as patchbay_service_service_descriptor,
    serve as serve_patchbay_service,
};
pub use patchbay_service::{
    PatchbayServiceRpcDispatcher as PatchbayServiceDispatcher, PatchbayServiceStreamClient,
    patchbay_service_stream_service_descriptor, stream_serve as patchbay_service_stream_serve,
};
