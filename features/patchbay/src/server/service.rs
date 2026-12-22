//! `PatchbayService` implementation over the engine + preset store.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc;

use crate::proto::services::patchbay_service::{
    PatchbayServiceStreamSource, patchbay_service_stream_service_descriptor, stream_serve,
};
use crate::proto::{
    AliasEntry, AppStream, ApplyReport, CanvasView, ClockDefaults, ClockInfo, ColorEntry,
    DanteDevice, DanteDeviceConfig, DanteStatus, DeviceChannel, DeviceCrosspoint, DeviceEventWire,
    DeviceMetersView, DeviceParamValue, DeviceRestoreReport, DeviceSnapshotInfo, DeviceSummary,
    DeviceView, GraphEvent, GraphSnapshot, HostTargets, IconEntry, InputBus, LatencyRule,
    MeterLevel, MixConfig, MixMeters, MixView, NamedRoute, ParamView, PatchbayError,
    PatchbayService, PermissionsStatus, PresetLink, RouteEndpoint, RoutingPreset, ServiceAction,
    ServiceStatus, VirtualSink, patchbay_service_service_descriptor, serve_patchbay_service,
};
use crate::proto::{
    ChangeOp, ChangeOutcome, ChangePlan, ChangeRequest, JournalEntry, RigScene, SceneInfo,
    SceneRecall, SceneReport, SceneSave, StepStatus, UndoRequest,
};
use parking_lot::{Mutex, RwLock};

mod rig;

use crate::server::devices::naming::PortNaming;
use crate::server::engine::{self, Command, EngineHandle};
use crate::server::journal::Journal;
use crate::server::meters::Taps;
use crate::server::plan;
use crate::server::plan::changes::Missing;
use crate::server::presets::PresetStore;
use crate::server::settle::{Burst, Settle};
use crate::server::store::GraphStore;
use crate::server::telemetry as tel;

mod flow;
mod scenes;

/// How often the `pw-dump` poller samples live node state.
const STATE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
/// How often the event pump wakes to check whether the graph has gone
/// quiet. Bounds settle latency; it is not itself a settle delay.
const SETTLE_TICK: std::time::Duration = std::time::Duration::from_millis(250);

/// Plan → execute → journal for every change a client asks for.
#[path = "changes.rs"]
mod changes;

/// The headless patchbay backend: `PipeWire` engine thread, graph
/// mirror, presets/aliases, and the RPC surface. Cheap to clone; all
/// state is shared behind the `Arc`.
#[derive(Clone)]
pub struct PatchbayBackend {
    inner: Arc<Inner>,
}

struct Inner {
    store: Arc<RwLock<GraphStore>>,
    engine: EngineHandle,
    events_hub: architect::PubSub<GraphEvent>,
    presets: Arc<PresetStore>,
    /// Derived port names (filled by the device hub, read by aliases and
    /// route planning).
    naming: Arc<PortNaming>,
    dante: crate::server::dante_net::DanteEndpoints,
    icons: crate::server::icons::IconCache,
    /// Live meter taps. Empty until a client asks for metering — each
    /// tap is a `parec` child, so nothing runs speculatively.
    meters: Mutex<Taps>,
    /// External hardware (adapters). Independent of the `PipeWire`
    /// engine: works on hosts without one, and a device being offline
    /// never affects the graph.
    devices: crate::server::devices::DeviceHub,
    /// The families the engine runs: each may add its own RPC section to
    /// the router ([`crate::family::DeviceFamily::routes`]).
    families: crate::family::Families,
    /// Host audio mixes (Loopback / OBS-style; macOS).
    mixes: crate::server::mixes::MixHub,
    /// Registered by the hosting app (`Patchbay.app`); see
    /// [`crate::server::permissions`].
    permissions: std::sync::OnceLock<Arc<dyn crate::server::permissions::PermissionProvider>>,
    /// Every change made for a client, with its inverse (`history`,
    /// `undo`).
    journal: Journal,
    /// The recovery supervisor's book ([`rig`]); its loop runs only where
    /// [`PatchbayBackend::start_recovery`] is called.
    recovery: Mutex<crate::server::recovery::Book>,
    /// Lock samples per device, for `clock_report`'s "unstable lock".
    locks: Mutex<crate::server::clock_view::LockHistory>,
}

impl Default for PatchbayBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PatchbayBackend {
    /// Spawn the `PipeWire` thread and the event pump. The replay window
    /// covers the snapshot→subscribe gap: clients fetch `graph()` first,
    /// then apply (idempotent) events from the recent past.
    ///
    /// Long by nature: this is the backend's whole wiring diagram, and
    /// each block's `store`/`presets`/`engine` clones only make sense
    /// next to the thread they feed.
    #[allow(clippy::too_many_lines)]
    pub fn new() -> Self {
        let store = Arc::new(RwLock::new(GraphStore::default()));
        let presets = Arc::new(PresetStore::open());
        let naming = Arc::new(PortNaming::default());
        let (events_tx, events_rx) = mpsc::channel::<GraphEvent>();
        let poll_tx = events_tx.clone();
        let enrich_tx = events_tx.clone();
        let engine = engine::spawn(store.clone(), events_tx);

        // Live node-state poller: pw-dump every couple of seconds and
        // emit NodeStateChanged deltas. This is the free "is anything
        // going through here" signal (running/idle/suspended) —
        // `PipeWire` has no per-port level API, so activity state is the
        // honest, no-tap answer. Read-only shell-out; quiet graphs emit
        // nothing.
        if engine::pipewire_enabled() {
            let store = store.clone();
            let spawned = std::thread::Builder::new()
                .name("patchbay-states".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(STATE_POLL_INTERVAL);
                        crate::server::enrich::poll_node_states(&store, &poll_tx);
                    }
                });
            if let Err(e) = spawned {
                // Degraded, not fatal: without this poller nodes just
                // never report running/idle. The graph still works.
                tracing::error!("could not spawn patchbay-states thread: {e}");
            }
        }

        // Big window: a single app connecting is a burst of hundreds of
        // port events, a `PipeWire` reconnect is ~2000 — a small ring
        // drops the middle of the burst and clients silently lose nodes
        // (REAPER "not showing up" was exactly this).
        let events_hub = architect::PubSub::sliding(16_384);
        let pump = events_hub.clone();
        {
            let store = store.clone();
            let presets = presets.clone();
            let naming = naming.clone();
            let engine = engine.clone();
            let spawned = std::thread::Builder::new()
                .name("patchbay-events".into())
                .spawn(move || {
                    event_pump(
                        &store, &presets, &naming, &engine, &events_rx, &pump, &enrich_tx,
                    );
                });
            if let Err(e) = spawned {
                // This one IS fatal in practice — with no pump the graph
                // mirror never reaches any client — but a panic here
                // would take out the host app, so surface it and let the
                // caller see an empty graph instead.
                tracing::error!("could not spawn patchbay-events thread: {e}");
            }
        }

        // The built-in families, then every family registered in this
        // process (a family extension's), which replaces a built-in of
        // its kind.
        let families = crate::family::assemble(
            crate::server::devices::registry::builtin(store.clone()),
            crate::family::registered(),
            crate::family::FAMILIES_HERE,
        );
        // Where the window is in this process too, its views and the
        // engine's families should name the same kinds.
        #[cfg(feature = "ui")]
        for warning in crate::family::start_warnings(
            &families.kinds(),
            &crate::ui::family_view_kinds(),
            crate::family::FAMILIES_HERE,
        ) {
            tracing::warn!(%warning, "patchbay: device family without views, or views without a family");
        }
        let devices =
            crate::server::devices::DeviceHub::start(presets.clone(), &families, naming.clone());
        let mixes = crate::server::mixes::MixHub::new(presets.clone());
        mixes.start();

        Self {
            inner: Arc::new(Inner {
                store,
                engine,
                events_hub,
                devices,
                families,
                mixes,
                presets,
                naming,
                dante: crate::server::dante_net::DanteEndpoints::default(),
                icons: crate::server::icons::IconCache::default(),
                meters: Mutex::new(Taps::default()),
                permissions: std::sync::OnceLock::new(),
                journal: Journal::open_at(crate::server::journal::path_beside(
                    &crate::server::presets::config_path(),
                )),
                recovery: Mutex::new(crate::server::recovery::Book::default()),
                locks: Mutex::new(crate::server::clock_view::LockHistory::default()),
            }),
        }
    }

    /// Let the hosting app answer the `permissions` /
    /// `request_permissions` RPCs (first registration wins).
    pub fn set_permission_provider(
        &self,
        provider: Arc<dyn crate::server::permissions::PermissionProvider>,
    ) {
        let _ = self.inner.permissions.set(provider);
    }

    /// A fresh `LayerRouter` serving this backend — the RPC layer plus
    /// its `#[subscribe]` stream sibling over the same impl.
    #[must_use]
    ///
    /// Then each family's own section ([`crate::family::DeviceFamily::routes`]),
    /// reached by a client as a lane on its one connection
    /// ([`crate::lanes::Lanes::open`]).
    pub fn router(&self) -> architect::LayerRouter {
        let core = architect::LayerRouter::new()
            .with(
                patchbay_service_service_descriptor(),
                serve_patchbay_service(self.clone()),
            )
            .with(
                patchbay_service_stream_service_descriptor(),
                stream_serve(self.clone()),
            );
        self.inner
            .families
            .all()
            .iter()
            .fold(core, |router, family| family.routes(router))
    }

    /// The names of the ports `output_port` → `input_port` (global
    /// ids), the form every change and the journal use.
    fn link_names(&self, output_port: u32, input_port: u32) -> Result<PresetLink, PatchbayError> {
        let store = self.inner.store.read();
        let end = |port: u32, what: &str| {
            let p = store
                .ports
                .get(&port)
                .ok_or_else(|| PatchbayError::not_found(what, &port))?;
            let n = store
                .nodes
                .get(&p.node_id)
                .ok_or_else(|| PatchbayError::not_found(what, &port))?;
            Ok::<_, PatchbayError>((n.name.clone(), p.name.clone()))
        };
        let (output_node, output_port) = end(output_port, "output port")?;
        let (input_node, input_port) = end(input_port, "input port")?;
        Ok(PresetLink {
            output_node,
            output_port,
            input_node,
            input_port,
        })
    }

    /// Find an input bus by name (case-insensitive), as configured now.
    fn bus_named(&self, name: &str) -> Option<InputBus> {
        self.inner
            .presets
            .input_buses()
            .into_iter()
            .find(|b| b.name.eq_ignore_ascii_case(name.trim()))
    }

    /// A bus edit, journaled with the bus as it was before.
    async fn journaled_bus_op<T, F>(
        &self,
        bus: &str,
        summary: String,
        f: F,
    ) -> Result<T, PatchbayError>
    where
        F: FnOnce(&crate::server::input_buses::Ctx<'_>) -> Result<T, PatchbayError>
            + Send
            + 'static,
        T: Send + 'static,
    {
        let prior = self.bus_named(bus);
        let out = self.bus_op(f).await?;
        self.record_bus_edit(summary, prior, self.bus_named(bus), bus);
        Ok(out)
    }

    /// Current links as name-keyed [`PresetLink`]s (links with
    /// unresolvable endpoints are skipped).
    fn links_by_names(&self) -> Vec<PresetLink> {
        let store = self.inner.store.read();
        let mut out: Vec<PresetLink> = store
            .links
            .values()
            .filter_map(|l| {
                let on = store.nodes.get(&l.output_node)?;
                let op = store.ports.get(&l.output_port)?;
                let inn = store.nodes.get(&l.input_node)?;
                let ip = store.ports.get(&l.input_port)?;
                Some(PresetLink {
                    output_node: on.name.clone(),
                    output_port: op.name.clone(),
                    input_node: inn.name.clone(),
                    input_port: ip.name.clone(),
                })
            })
            .collect();
        out.sort_by(|a, b| {
            (&a.output_node, &a.output_port, &a.input_node, &a.input_port).cmp(&(
                &b.output_node,
                &b.output_port,
                &b.input_node,
                &b.input_port,
            ))
        });
        out.dedup();
        out
    }
}

impl PatchbayBackend {
    /// The change request applying `preset` makes: its links, and in
    /// `exclusive` mode the removal of every other live link.
    fn preset_request(&self, preset: &RoutingPreset, exclusive: bool) -> ChangeRequest {
        let ops = plan::presets::ops(&self.inner.store.read(), preset, exclusive);
        let mode = if exclusive { " --exclusive" } else { "" };
        ChangeRequest {
            ops,
            label: format!("preset apply '{}'{mode}", preset.name),
            origin: changes::RPC_ORIGIN.to_owned(),
            allow_disruptive: false,
            skip_missing: true,
        }
    }
}

/// How a request treats links whose endpoints are absent.
const fn missing_of(request: &ChangeRequest) -> Missing {
    if request.skip_missing {
        Missing::Skip
    } else {
        Missing::Block
    }
}

impl PatchbayBackend {
    /// Run a blocking closure (preset-store mutations do synchronous
    /// file I/O) off the async executor.
    async fn blocking<T, F>(&self, f: F) -> Result<T, PatchbayError>
    where
        F: FnOnce(Self) -> T + Send + 'static,
        T: Send + 'static,
    {
        let this = self.clone();
        tokio::task::spawn_blocking(move || f(this))
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))
    }

    /// Run an input-bus operation off the executor (config writes are
    /// blocking file I/O).
    async fn bus_op<T, F>(&self, f: F) -> Result<T, PatchbayError>
    where
        F: FnOnce(&crate::server::input_buses::Ctx<'_>) -> Result<T, PatchbayError>
            + Send
            + 'static,
        T: Send + 'static,
    {
        self.blocking(move |this| {
            f(&crate::server::input_buses::Ctx {
                store: &this.inner.store,
                presets: &this.inner.presets,
                engine: &this.inner.engine,
                naming: &this.inner.naming,
            })
        })
        .await?
    }

    /// Rewrite the `WirePlumber` drop-in from `rules` (blocking I/O +
    /// a pw-metadata read for the graph rate → off the executor).
    async fn write_latency_dropin(&self, rules: Vec<LatencyRule>) -> Result<(), PatchbayError> {
        tokio::task::spawn_blocking(move || {
            let rate = crate::server::clock::clock_info().rate;
            crate::server::latency::write_dropin(&rules, rate)
        })
        .await
        .map_err(|e| PatchbayError::Internal(e.to_string()))?
        .map_err(PatchbayError::Internal)
    }
}

// ── Engine command execution ────────────────────────────────────────

/// Hand a plan to the engine, counting what actually made it through.
///
/// The engine refuses commands while it is down or reconnecting; that is
/// normal (the next settle retries), so it rides the wide event rather
/// than a log line per command.
fn execute(engine: &EngineHandle, commands: Vec<Command>) -> (u32, u32) {
    let (mut sent, mut failed) = (0_u32, 0_u32);
    for cmd in commands {
        match engine.send(cmd) {
            Ok(()) => sent = sent.saturating_add(1),
            Err(_) => failed = failed.saturating_add(1),
        }
    }
    tel::set(tel::COMMANDS_SENT, i64::from(sent));
    if failed > 0 {
        tel::set(tel::COMMANDS_FAILED, i64::from(failed));
    }
    (sent, failed)
}

/// `target → alias` for planning.
fn alias_map(
    presets: &PresetStore,
    naming: &PortNaming,
    store: &GraphStore,
) -> HashMap<String, String> {
    effective_aliases(presets, naming, store)
        .into_iter()
        .map(|a| (a.target, a.alias))
        .collect()
}

/// Every alias in effect: the user's, then each derived port name
/// ([`PortNaming`]) for a port the user has not named.
fn effective_aliases(
    presets: &PresetStore,
    naming: &PortNaming,
    store: &GraphStore,
) -> Vec<AliasEntry> {
    let mut out = presets.aliases();
    let user: HashSet<String> = out.iter().map(|a| a.target.clone()).collect();
    out.extend(
        naming
            .aliases(store)
            .into_iter()
            .filter(|(target, _)| !user.contains(target))
            .map(|(target, alias)| AliasEntry { target, alias }),
    );
    out
}

// ── Settle actions ──────────────────────────────────────────────────

/// Create any persisted virtual sink that isn't in the live graph.
/// Returns how many creates were issued.
fn ensure_virtual_sinks(
    store: &RwLock<GraphStore>,
    presets: &PresetStore,
    engine: &EngineHandle,
) -> u32 {
    let configured = presets.virtual_sinks();
    let commands = plan::sinks::plan(&store.read(), &configured);
    tel::set(
        tel::SINKS_CONFIGURED,
        i64::try_from(configured.len()).unwrap_or(i64::MAX),
    );
    let created = if commands.is_empty() {
        0
    } else {
        tel::set(
            tel::SINKS_CREATED,
            i64::try_from(commands.len()).unwrap_or(i64::MAX),
        );
        let (sent, _) = execute(engine, commands);
        sent
    };

    // Companion capture sources, so a bus shows up in OBS by name. Runs
    // after the sinks so the monitor it masters from exists; idempotent,
    // and a no-op when nothing is marked capturable.
    let exposed = crate::server::capture::ensure(&configured);
    if exposed > 0 {
        tel::set(tel::CAPTURE_SOURCES_CREATED, i64::from(exposed));
    }
    created
}

/// Apply every enabled named route against the live graph. Idempotent —
/// never destroys anything, never duplicates an existing link. Returns
/// the number of links created.
fn apply_named_routes(
    store: &RwLock<GraphStore>,
    presets: &PresetStore,
    naming: &PortNaming,
    engine: &EngineHandle,
) -> u32 {
    // Persisted routes plus one synthetic route per bound input-bus slot.
    let mut routes = presets.routes();
    routes.extend(plan::buses::routes(&presets.input_buses()));
    if routes.is_empty() {
        return 0;
    }
    let planned = {
        let graph = store.read();
        let aliases = alias_map(presets, naming, &graph);
        plan::routes::plan(&graph, &routes, &aliases)
    };

    tel::set(
        tel::ROUTES_CONSIDERED,
        i64::try_from(routes.iter().filter(|r| r.enabled).count()).unwrap_or(i64::MAX),
    );
    tel::set(tel::ROUTES_RESOLVED, i64::from(planned.resolved));
    if !planned.unresolved.is_empty() {
        // The "why is my rig not wired" field. Bounded by the user's own
        // config, so safe to carry in full.
        tel::set_display(tel::ROUTES_UNRESOLVED, planned.unresolved.join(", "));
    }
    if planned.commands.is_empty() {
        return 0;
    }
    let (sent, _) = execute(engine, planned.commands);
    tel::set(tel::ROUTES_LINKS_CREATED, i64::from(sent));
    sent
}

/// Non-destructive chanmap import: name `node`'s channels from the
/// host's default `ReaperChanMap`, skipping channels the user already
/// aliased. A missing chanmap file is silently nothing.
fn auto_import_chanmap(store: &RwLock<GraphStore>, presets: &PresetStore, node: &str) -> u32 {
    let Ok(names) = crate::server::chanmap::read_names("") else {
        return 0;
    };
    let ports: Vec<String> = {
        let s = store.read();
        let Some(n) = s.nodes.values().find(|n| n.name == node) else {
            return 0;
        };
        s.ports
            .values()
            .filter(|p| p.node_id == n.id)
            .map(|p| p.name.clone())
            .collect()
    };
    let batch: Vec<(String, String)> = ports
        .into_iter()
        .filter_map(|port| {
            let channel = crate::proto::channel_of_port(&port)?;
            let target = format!("{node}:{port}");
            // Non-destructive: never overwrite a name the user set.
            if presets.has_alias(&target) {
                return None;
            }
            Some((target, names.get(&channel)?.clone()))
        })
        .collect();
    let written = u32::try_from(batch.len()).unwrap_or(u32::MAX);
    if written > 0 {
        presets.set_aliases(batch);
        tel::set(tel::NODE_NAME, node.to_owned());
        tel::set(tel::ALIASES_WRITTEN, i64::from(written));
    }
    written
}

// ── The event pump ──────────────────────────────────────────────────

/// Nodes whose chanmap we auto-import the first time they appear.
const CHANMAP_AUTO_IMPORT: &[&str] = &["REAPER"];

/// Drain the engine's event channel: mirror events out to subscribers,
/// and run the settle actions once the graph goes quiet.
///
/// One thread, one loop. Settling used to be six `thread::sleep` calls
/// on spawned threads, each guessing how long a burst would take; a
/// guess that is too short applies routes against a half-built graph and
/// never retries. Here the pump watches the stream it is already
/// draining and acts when it actually stops.
fn event_pump(
    store: &Arc<RwLock<GraphStore>>,
    presets: &Arc<PresetStore>,
    naming: &PortNaming,
    engine: &EngineHandle,
    events_rx: &mpsc::Receiver<GraphEvent>,
    pump: &architect::PubSub<GraphEvent>,
    enrich_tx: &mpsc::Sender<GraphEvent>,
) {
    let mut settle = Settle::default();
    // Nodes we've already auto-imported this connection; cleared on
    // Reset so a `PipeWire` restart re-imports.
    let mut imported: HashSet<String> = HashSet::new();
    // A Reset means the graph is being rebuilt from scratch, so the
    // next settle must re-seed sinks as well as routes.
    let mut reconnected = false;

    loop {
        match events_rx.recv_timeout(SETTLE_TICK) {
            Ok(ev) => {
                if matches!(ev, GraphEvent::Reset) {
                    imported.clear();
                    reconnected = true;
                }
                // Only structural changes can make a route resolvable;
                // a state flip on an existing node cannot.
                if matches!(
                    ev,
                    GraphEvent::Reset
                        | GraphEvent::NodeAdded(_)
                        | GraphEvent::PortAdded(_)
                        | GraphEvent::NodeRemoved { .. }
                        | GraphEvent::PortRemoved { .. }
                ) {
                    settle.observe(std::time::Instant::now());
                }
                pump.publish(ev);
                continue;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if let Some(burst) = settle.take_settled(std::time::Instant::now()) {
            on_settled(
                store,
                (presets, naming),
                engine,
                enrich_tx,
                burst,
                std::mem::take(&mut reconnected),
                &mut imported,
            );
        }
    }
    tracing::warn!("patchbay event pump ended (engine gone)");
}

/// The graph went quiet: enrich, seed sinks, apply routes, import names.
///
/// One span per settle carrying the whole outcome — what the burst
/// looked like, what got created, and which routes did not resolve. That
/// is the wide event for background work; the individual steps do not
/// log.
fn on_settled(
    store: &Arc<RwLock<GraphStore>>,
    (presets, naming): (&Arc<PresetStore>, &PortNaming),
    engine: &EngineHandle,
    enrich_tx: &mpsc::Sender<GraphEvent>,
    burst: Burst,
    reconnected: bool,
    imported: &mut HashSet<String>,
) {
    let span = tracing::info_span!("patchbay.settle", otel.name = "patchbay/settle");
    let _guard = span.enter();

    tel::set(
        tel::TRIGGER,
        if reconnected { "reconnect" } else { "settle" },
    );
    tel::set(tel::SETTLE_EVENTS, i64::from(burst.events));
    tel::set(
        tel::SETTLE_BURST_MS,
        i64::try_from(burst.duration.as_millis()).unwrap_or(i64::MAX),
    );

    // Full node props the registry subset lacks (node.group,
    // application.*). Shells out to pw-dump, so it runs off the pump.
    {
        let store = store.clone();
        let tx = enrich_tx.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("patchbay-enrich".into())
            .spawn(move || crate::server::enrich::enrich_nodes(&store, &tx))
        {
            tracing::warn!("could not spawn enrichment: {e}");
        }
    }

    let sinks = ensure_virtual_sinks(store, presets, engine);
    let buses = crate::server::input_buses::ensure(&crate::server::input_buses::Ctx {
        store,
        presets,
        engine,
        naming,
    });
    let links = apply_named_routes(store, presets, naming, engine);

    let mut aliases = 0_u32;
    for name in CHANMAP_AUTO_IMPORT {
        let present = store.read().nodes.values().any(|n| n.name == *name);
        if present && imported.insert((*name).to_owned()) {
            aliases = aliases.saturating_add(auto_import_chanmap(store, presets, name));
        }
    }

    {
        let g = store.read();
        tel::set(
            tel::GRAPH_NODES,
            i64::try_from(g.nodes.len()).unwrap_or(i64::MAX),
        );
        tel::set(
            tel::GRAPH_PORTS,
            i64::try_from(g.ports.len()).unwrap_or(i64::MAX),
        );
        tel::set(
            tel::GRAPH_LINKS,
            i64::try_from(g.links.len()).unwrap_or(i64::MAX),
        );
    }

    // One line, only when the settle actually changed something. A
    // quiet settle rides the span alone.
    if sinks > 0 || buses > 0 || links > 0 || aliases > 0 {
        tracing::info!(
            sinks_created = sinks,
            input_buses_created = buses,
            links_created = links,
            aliases_written = aliases,
            "graph settled"
        );
    }
}

impl PatchbayServiceStreamSource for PatchbayBackend {
    fn graph_events_hub(&self) -> &architect::PubSub<GraphEvent> {
        &self.inner.events_hub
    }

    fn device_events_hub(&self) -> &architect::PubSub<DeviceEventWire> {
        self.inner.devices.events()
    }
}

impl PatchbayService for PatchbayBackend {
    async fn graph(&self) -> Result<GraphSnapshot, PatchbayError> {
        let snap = self.inner.store.read().snapshot();
        tel::set(
            tel::GRAPH_NODES,
            i64::try_from(snap.nodes.len()).unwrap_or(i64::MAX),
        );
        tel::set(
            tel::GRAPH_PORTS,
            i64::try_from(snap.ports.len()).unwrap_or(i64::MAX),
        );
        tel::set(
            tel::GRAPH_LINKS,
            i64::try_from(snap.links.len()).unwrap_or(i64::MAX),
        );
        Ok(snap)
    }

    async fn create_link(&self, output_port: u32, input_port: u32) -> Result<(), PatchbayError> {
        tel::set(tel::LINK_OUTPUT_PORT, i64::from(output_port));
        tel::set(tel::LINK_INPUT_PORT, i64::from(input_port));
        let link = self.link_names(output_port, input_port)?;
        let done = self
            .commit_rpc(vec![ChangeOp::Connect { link }], false)
            .await?;
        tel::set(
            tel::LINK_ALREADY_PRESENT,
            done.plan.count(StepStatus::Change) == 0,
        );
        Ok(())
    }

    async fn destroy_link(&self, link_id: u32) -> Result<(), PatchbayError> {
        let ports = self
            .inner
            .store
            .read()
            .links
            .get(&link_id)
            .map(|l| (l.output_port, l.input_port));
        let (out, inp) = ports.ok_or_else(|| PatchbayError::not_found("link", &link_id))?;
        let link = self.link_names(out, inp)?;
        self.commit_rpc(vec![ChangeOp::Disconnect { link }], false)
            .await
            .map(drop)
    }

    async fn connect_one_to_one(
        &self,
        output_node: String,
        input_node: String,
    ) -> Result<u32, PatchbayError> {
        // Pair by numeric suffix (out7 → playback_7). Non-numeric ports
        // don't participate; MIDI ports never win a channel.
        let pairs: Vec<(u32, u32)> = {
            let store = self.inner.store.read();
            let node_id = |name: &str| {
                store
                    .nodes
                    .values()
                    .find(|n| n.name == name)
                    .map(|n| n.id)
                    .ok_or_else(|| PatchbayError::not_found("node", &name))
            };
            let out_id = node_id(&output_node)?;
            let in_id = node_id(&input_node)?;
            plan::pairing::pair_nodes(&store, out_id, in_id)
        };
        if pairs.is_empty() {
            return Err(PatchbayError::Internal(format!(
                "no numeric-suffix port pairs between {output_node} and {input_node}"
            )));
        }
        let ops = pairs
            .into_iter()
            .map(|(out, inp)| {
                self.link_names(out, inp)
                    .map(|link| ChangeOp::Connect { link })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let done = self.commit_rpc(ops, false).await?;
        let created = u32::try_from(done.plan.count(StepStatus::Change)).unwrap_or(u32::MAX);
        tel::set(tel::ROUTES_LINKS_CREATED, i64::from(created));
        Ok(created)
    }

    async fn disconnect_nodes(
        &self,
        output_node: String,
        input_node: String,
    ) -> Result<u32, PatchbayError> {
        let ports: Vec<(u32, u32)> = {
            let store = self.inner.store.read();
            let node_id = |name: &str| store.nodes.values().find(|n| n.name == name).map(|n| n.id);
            let (Some(out_id), Some(in_id)) = (node_id(&output_node), node_id(&input_node)) else {
                return Err(PatchbayError::not_found(
                    "node",
                    &format!("{output_node} or {input_node}"),
                ));
            };
            store
                .links
                .values()
                .filter(|l| l.output_node == out_id && l.input_node == in_id)
                .map(|l| (l.output_port, l.input_port))
                .collect()
        };
        let ops = ports
            .into_iter()
            .map(|(out, inp)| {
                self.link_names(out, inp)
                    .map(|link| ChangeOp::Disconnect { link })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let done = self.commit_rpc(ops, false).await?;
        Ok(u32::try_from(done.plan.count(StepStatus::Change)).unwrap_or(u32::MAX))
    }

    async fn list_presets(&self) -> Result<Vec<RoutingPreset>, PatchbayError> {
        Ok(self.inner.presets.presets())
    }

    async fn save_preset(
        &self,
        name: String,
        description: String,
    ) -> Result<RoutingPreset, PatchbayError> {
        if name.trim().is_empty() {
            return Err(PatchbayError::Internal("preset name is empty".into()));
        }
        let links = self.links_by_names();
        self.blocking(move |this| this.inner.presets.upsert_preset(name, description, links))
            .await
    }

    async fn apply_preset(
        &self,
        name: String,
        exclusive: bool,
    ) -> Result<ApplyReport, PatchbayError> {
        let preset = self
            .inner
            .presets
            .preset(&name)
            .ok_or_else(|| PatchbayError::not_found("preset", &name))?;

        let done = self
            .commit(self.preset_request(&preset, exclusive), Missing::Skip)
            .await;
        let report = plan::presets::report(&done.outcome.plan);

        tel::set(tel::PRESET_NAME, name);
        tel::set(tel::PRESET_EXCLUSIVE, exclusive);
        tel::set(tel::PRESET_CREATED, i64::from(report.created));
        tel::set(tel::PRESET_EXISTING, i64::from(report.existing));
        tel::set(tel::PRESET_DESTROYED, i64::from(report.destroyed));
        tel::set(
            tel::PRESET_MISSING,
            i64::try_from(report.missing.len()).unwrap_or(i64::MAX),
        );

        if let Some(e) = done.error {
            return Err(PatchbayError::EngineUnavailable(format!(
                "the preset stopped part-way ({}); what it did is in `patchbay history`",
                e
            )));
        }
        Ok(report)
    }

    async fn delete_preset(&self, name: String) -> Result<(), PatchbayError> {
        self.inner
            .presets
            .delete_preset(&name)
            .then_some(())
            .ok_or_else(|| PatchbayError::not_found("preset", &name))
    }

    async fn routes(&self) -> Result<Vec<NamedRoute>, PatchbayError> {
        Ok(self.inner.presets.routes())
    }

    async fn set_route(&self, route: NamedRoute) -> Result<(), PatchbayError> {
        if route.name.trim().is_empty() {
            return Err(PatchbayError::Internal("route name is empty".into()));
        }
        // The plan brings the links the route makes now, so a just-added
        // route wires up at once if both ends are already present.
        self.commit_rpc(vec![ChangeOp::SetRoute { route }], false)
            .await
            .map(drop)
    }

    async fn delete_route(&self, name: String) -> Result<(), PatchbayError> {
        if !self.inner.presets.routes().iter().any(|r| r.name == name) {
            return Err(PatchbayError::not_found("route", &name));
        }
        self.commit_rpc(vec![ChangeOp::RemoveRoute { name }], false)
            .await
            .map(drop)
    }

    async fn apply_routes(&self) -> Result<u32, PatchbayError> {
        tel::set(tel::TRIGGER, "rpc");
        Ok(apply_named_routes(
            &self.inner.store,
            &self.inner.presets,
            &self.inner.naming,
            &self.inner.engine,
        ))
    }

    async fn aliases(&self) -> Result<Vec<AliasEntry>, PatchbayError> {
        Ok(effective_aliases(
            &self.inner.presets,
            &self.inner.naming,
            &self.inner.store.read(),
        ))
    }

    async fn set_alias(&self, target: String, alias: String) -> Result<(), PatchbayError> {
        self.commit_rpc(vec![ChangeOp::SetAlias { target, alias }], false)
            .await
            .map(drop)
    }

    async fn app_streams(&self) -> Result<Vec<AppStream>, PatchbayError> {
        // Shells out to pactl — off the executor.
        let streams = self.blocking(|_| crate::server::streams::list()).await??;
        tel::set(
            tel::STREAMS_LISTED,
            i64::try_from(streams.len()).unwrap_or(i64::MAX),
        );
        Ok(streams)
    }

    async fn move_app_stream(&self, index: u32, sink: String) -> Result<(), PatchbayError> {
        tel::set(tel::STREAM_INDEX, i64::from(index));
        tel::set(tel::STREAM_TARGET_SINK, sink.clone());
        self.blocking(move |_| crate::server::streams::move_to_sink(index, &sink))
            .await?
    }

    async fn set_metered(&self, nodes: Vec<String>) -> Result<u32, PatchbayError> {
        // Resolve each name to the source that actually carries its
        // audio (a sink is tapped through its monitor) while we hold the
        // graph, then reconcile off the executor — spawning children is
        // blocking work.
        let desired: HashMap<String, String> = {
            let store = self.inner.store.read();
            nodes
                .iter()
                .filter_map(|name| {
                    let node = store.nodes.values().find(|n| n.name == *name)?;
                    Some((
                        name.clone(),
                        crate::server::meters::source_for(&node.name, &node.media_class),
                    ))
                })
                .collect()
        };
        tel::set(
            tel::METERS_REQUESTED,
            i64::try_from(nodes.len()).unwrap_or(i64::MAX),
        );
        let live = self
            .blocking(move |this| {
                let mut taps = this.inner.meters.lock();
                taps.reconcile(&desired);
                taps.len()
            })
            .await?;
        tel::set(tel::METERS_ACTIVE, i64::try_from(live).unwrap_or(i64::MAX));
        Ok(u32::try_from(live).unwrap_or(u32::MAX))
    }

    async fn meters(&self) -> Result<Vec<MeterLevel>, PatchbayError> {
        Ok(self.inner.meters.lock().levels())
    }

    async fn set_aliases(&self, entries: Vec<AliasEntry>) -> Result<u32, PatchbayError> {
        let n = u32::try_from(entries.len()).unwrap_or(u32::MAX);
        let ops = entries
            .into_iter()
            .map(|e| ChangeOp::SetAlias {
                target: e.target,
                alias: e.alias,
            })
            .collect();
        self.commit_rpc(ops, false).await?;
        Ok(n)
    }

    async fn import_chanmap(&self, node: String, path: String) -> Result<u32, PatchbayError> {
        let names = crate::server::chanmap::read_names(&path).map_err(PatchbayError::Internal)?;
        // Every port of `node` whose numeric suffix is a named channel
        // gets the alias (playback + monitor + capture all match, so
        // the name shows on whichever side you're patching).
        let ports: Vec<String> = {
            let store = self.inner.store.read();
            let Some(n) = store.nodes.values().find(|n| n.name == node) else {
                return Err(PatchbayError::not_found("node", &node));
            };
            store
                .ports
                .values()
                .filter(|p| p.node_id == n.id)
                .map(|p| p.name.clone())
                .collect()
        };
        let batch: Vec<(String, String)> = ports
            .into_iter()
            .filter_map(|port| {
                let channel = crate::server::chanmap::channel_of_port(&port)?;
                Some((format!("{node}:{port}"), names.get(&channel)?.clone()))
            })
            .collect();
        let written = u32::try_from(batch.len()).unwrap_or(u32::MAX);
        self.inner.presets.set_aliases(batch);
        Ok(written)
    }

    async fn export_chanmap(&self, node: String, path: String) -> Result<u32, PatchbayError> {
        // channel → alias, from this node's aliased ports. Multiple
        // ports can share a channel (playback_5 + monitor_5) — first
        // alias wins, they're the same name after an import anyway.
        let prefix = format!("{node}:");
        let mut names = std::collections::BTreeMap::new();
        for entry in self.inner.presets.aliases() {
            let Some(port) = entry.target.strip_prefix(&prefix) else {
                continue;
            };
            let Some(channel) = crate::server::chanmap::channel_of_port(port) else {
                continue;
            };
            names.entry(channel).or_insert(entry.alias);
        }
        if names.is_empty() {
            return Err(PatchbayError::not_found("port aliases on node", &node));
        }
        crate::server::chanmap::write_names(&path, &names).map_err(PatchbayError::Internal)?;
        Ok(u32::try_from(names.len()).unwrap_or(u32::MAX))
    }

    async fn import_inferno_names(
        &self,
        node: String,
        device: String,
        direction: String,
    ) -> Result<u32, PatchbayError> {
        let want_rx = match direction.trim().to_lowercase().as_str() {
            "rx" | "in" | "input" | "capture" => true,
            "tx" | "out" | "output" | "playback" => false,
            other => {
                return Err(PatchbayError::Internal(format!(
                    "direction must be 'rx' or 'tx', got '{other}'"
                )));
            }
        };
        // Live ARC scan (mDNS + per-device channel query — seconds).
        let devices = self.inner.dante.network().await?;
        let dev = if device.trim().is_empty() {
            devices.first()
        } else {
            devices.iter().find(|d| d.name == device)
        }
        .ok_or_else(|| {
            PatchbayError::not_found(
                "dante device",
                &if device.trim().is_empty() {
                    "<any>"
                } else {
                    device.as_str()
                },
            )
        })?;
        // channel number → name, from the chosen direction's channel list.
        let names: std::collections::BTreeMap<u32, String> =
            if want_rx { &dev.rx } else { &dev.tx }
                .iter()
                .filter(|c| !c.name.trim().is_empty())
                .map(|c| (c.number, c.name.clone()))
                .collect();
        // Match ports on `node` by numeric suffix (same as import_chanmap).
        let ports: Vec<String> = {
            let store = self.inner.store.read();
            let Some(n) = store.nodes.values().find(|n| n.name == node) else {
                return Err(PatchbayError::not_found("node", &node));
            };
            store
                .ports
                .values()
                .filter(|p| p.node_id == n.id)
                .map(|p| p.name.clone())
                .collect()
        };
        let batch: Vec<(String, String)> = ports
            .into_iter()
            .filter_map(|port| {
                let channel = crate::server::chanmap::channel_of_port(&port)?;
                Some((format!("{node}:{port}"), names.get(&channel)?.clone()))
            })
            .collect();
        let written = u32::try_from(batch.len()).unwrap_or(u32::MAX);
        self.inner.presets.set_aliases(batch);
        Ok(written)
    }

    async fn virtual_sinks(&self) -> Result<Vec<VirtualSink>, PatchbayError> {
        Ok(self.inner.presets.virtual_sinks())
    }

    async fn add_virtual_sink(&self, sink: VirtualSink) -> Result<(), PatchbayError> {
        if sink.name.trim().is_empty() {
            return Err(PatchbayError::Internal("sink name is empty".into()));
        }
        if !(1..=64).contains(&sink.channels) {
            return Err(PatchbayError::Internal(format!(
                "channel count {} out of range (1–64)",
                sink.channels
            )));
        }
        tel::set(tel::SINK_NAME, sink.name.clone());
        tel::set(tel::SINK_CHANNELS, i64::from(sink.channels));
        self.blocking(move |this| {
            this.inner.presets.add_virtual_sink(sink);
            ensure_virtual_sinks(&this.inner.store, &this.inner.presets, &this.inner.engine);
        })
        .await
    }

    async fn remove_virtual_sink(&self, name: String) -> Result<(), PatchbayError> {
        if !self.inner.presets.remove_virtual_sink(&name) {
            return Err(PatchbayError::not_found("virtual sink", &name));
        }
        // Tear down the companion capture source first, so OBS stops
        // listing a device whose bus is about to vanish.
        {
            let name = name.clone();
            self.blocking(move |_| crate::server::capture::remove(&name))
                .await?;
        }
        // Destroy the live node too — but ONLY if it carries the
        // patchbay.virtual tag (never an arbitrary node).
        let node_name = crate::proto::sink_node_name(&name);
        let live_id = self
            .inner
            .store
            .read()
            .nodes
            .values()
            .find(|n| n.name == node_name && n.virtual_sink)
            .map(|n| n.id);
        if let Some(id) = live_id {
            self.inner
                .engine
                .send(Command::DestroyNode { id })
                .map_err(PatchbayError::EngineUnavailable)?;
        }
        Ok(())
    }

    async fn input_buses(&self) -> Result<Vec<InputBus>, PatchbayError> {
        Ok(self.inner.presets.input_buses())
    }

    async fn add_input_bus(&self, bus: InputBus) -> Result<InputBus, PatchbayError> {
        tel::set(tel::SINK_NAME, bus.name.clone());
        tel::set(tel::SINK_CHANNELS, i64::from(bus.channels));
        let name = bus.name.clone();
        self.journaled_bus_op(&name, format!("add input bus '{name}'"), move |ctx| {
            crate::server::input_buses::add(ctx, bus)
        })
        .await
    }

    async fn remove_input_bus(&self, name: String) -> Result<(), PatchbayError> {
        let summary = format!("remove input bus '{name}'");
        self.journaled_bus_op(&name.clone(), summary, move |ctx| {
            crate::server::input_buses::remove(ctx, &name)
        })
        .await
    }

    async fn name_bus_slot(
        &self,
        bus: String,
        slot: u32,
        name: String,
    ) -> Result<InputBus, PatchbayError> {
        let summary = format!("name '{bus}' slot {slot} '{name}'");
        self.journaled_bus_op(&bus.clone(), summary, move |ctx| {
            crate::server::input_buses::name_slot(ctx, &bus, slot, &name)
        })
        .await
    }

    async fn bind_bus_slot(
        &self,
        bus: String,
        slot: u32,
        source: RouteEndpoint,
    ) -> Result<InputBus, PatchbayError> {
        let summary = format!("bind '{bus}' slot {slot}");
        self.journaled_bus_op(&bus.clone(), summary, move |ctx| {
            let out = crate::server::input_buses::bind_slot(ctx, &bus, slot, &source)?;
            apply_named_routes(ctx.store, ctx.presets, ctx.naming, ctx.engine);
            Ok(out)
        })
        .await
    }

    async fn set_bus_pair(
        &self,
        bus: String,
        left: u32,
        right: u32,
    ) -> Result<InputBus, PatchbayError> {
        let summary = format!("pair '{bus}' slots {left}/{right}");
        self.journaled_bus_op(&bus.clone(), summary, move |ctx| {
            crate::server::input_buses::set_pair(ctx, &bus, left, right)
        })
        .await
    }

    async fn name_bus_pair(
        &self,
        bus: String,
        left: u32,
        name: String,
    ) -> Result<InputBus, PatchbayError> {
        let summary = format!("name '{bus}' pair {left} '{name}'");
        self.journaled_bus_op(&bus.clone(), summary, move |ctx| {
            crate::server::input_buses::name_pair(ctx, &bus, left, &name)
        })
        .await
    }

    async fn bind_bus_pair(
        &self,
        bus: String,
        left: u32,
        sources: Vec<RouteEndpoint>,
    ) -> Result<InputBus, PatchbayError> {
        let summary = format!("bind '{bus}' pair {left}");
        self.journaled_bus_op(&bus.clone(), summary, move |ctx| {
            let out = crate::server::input_buses::bind_pair(ctx, &bus, left, &sources)?;
            apply_named_routes(ctx.store, ctx.presets, ctx.naming, ctx.engine);
            Ok(out)
        })
        .await
    }

    async fn import_bus_chanmap(&self, bus: String, path: String) -> Result<u32, PatchbayError> {
        let summary = format!("import chanmap into '{bus}'");
        self.journaled_bus_op(&bus.clone(), summary, move |ctx| {
            crate::server::input_buses::import_chanmap(ctx, &bus, &path)
        })
        .await
    }

    async fn export_bus_chanmap(&self, paths: Vec<String>) -> Result<Vec<String>, PatchbayError> {
        self.bus_op(move |ctx| crate::server::input_buses::export_chanmap(ctx.presets, &paths))
            .await
    }

    async fn views(&self) -> Result<Vec<CanvasView>, PatchbayError> {
        Ok(self.inner.presets.views())
    }

    async fn save_view(&self, view: CanvasView) -> Result<(), PatchbayError> {
        if view.name.trim().is_empty() {
            return Err(PatchbayError::Internal("view name is empty".into()));
        }
        self.blocking(move |this| this.inner.presets.save_view(view))
            .await
    }

    async fn delete_view(&self, name: String) -> Result<(), PatchbayError> {
        self.inner
            .presets
            .delete_view(&name)
            .then_some(())
            .ok_or_else(|| PatchbayError::not_found("view", &name))
    }

    async fn colors(&self) -> Result<Vec<ColorEntry>, PatchbayError> {
        Ok(self.inner.presets.colors())
    }

    async fn set_color(&self, target: String, color: String) -> Result<(), PatchbayError> {
        self.blocking(move |this| this.inner.presets.set_color(target, color))
            .await
    }

    async fn icons(&self, names: Vec<String>) -> Result<Vec<IconEntry>, PatchbayError> {
        // Disk lookups + reads — off the executor.
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            names
                .into_iter()
                .filter_map(|name| {
                    this.inner.icons.data_uri(&name).map(|data_uri| IconEntry {
                        icon_name: name,
                        data_uri,
                    })
                })
                .collect()
        })
        .await
        .map_err(|e| PatchbayError::Internal(e.to_string()))
    }

    async fn clock(&self) -> Result<ClockInfo, PatchbayError> {
        // Shells out — keep it off the async executor.
        tokio::task::spawn_blocking(crate::server::clock::clock_info)
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))
    }

    async fn force_quantum(&self, frames: u32) -> Result<(), PatchbayError> {
        self.commit_rpc(vec![ChangeOp::ForceQuantum { frames }], false)
            .await
            .map(drop)
    }

    async fn clock_defaults(&self) -> Result<ClockDefaults, PatchbayError> {
        tokio::task::spawn_blocking(crate::server::clock::clock_defaults)
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))
    }

    async fn set_clock_defaults(&self, defaults: ClockDefaults) -> Result<(), PatchbayError> {
        tokio::task::spawn_blocking(move || crate::server::clock::set_clock_defaults(defaults))
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))?
            .map_err(PatchbayError::Internal)
    }

    async fn latency_rules(&self) -> Result<Vec<LatencyRule>, PatchbayError> {
        Ok(self.inner.presets.latency_rules())
    }

    async fn set_latency_rule(&self, rule: LatencyRule) -> Result<(), PatchbayError> {
        if !(16..=8192).contains(&rule.quantum) {
            return Err(PatchbayError::Internal(format!(
                "quantum {} out of range",
                rule.quantum
            )));
        }
        let rules = self.inner.presets.set_latency_rule(rule);
        self.write_latency_dropin(rules).await
    }

    async fn remove_latency_rule(&self, pattern: String) -> Result<(), PatchbayError> {
        let rules = self
            .inner
            .presets
            .remove_latency_rule(&pattern)
            .ok_or_else(|| PatchbayError::not_found("latency rule", &pattern))?;
        self.write_latency_dropin(rules).await
    }

    async fn dante_status(&self) -> Result<DanteStatus, PatchbayError> {
        tokio::task::spawn_blocking(crate::server::dante::status)
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))
    }

    async fn set_dante(&self, on: bool) -> Result<(), PatchbayError> {
        tokio::task::spawn_blocking(move || crate::server::dante::set(on))
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))?
            .map_err(PatchbayError::Internal)
    }

    async fn services(&self) -> Result<Vec<ServiceStatus>, PatchbayError> {
        tokio::task::spawn_blocking(crate::server::units::status_all)
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))
    }

    async fn service_action(
        &self,
        unit: String,
        action: ServiceAction,
    ) -> Result<(), PatchbayError> {
        tokio::task::spawn_blocking(move || crate::server::units::action(&unit, action))
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))?
    }

    async fn dante_network(&self) -> Result<Vec<DanteDevice>, PatchbayError> {
        self.inner.dante.network().await
    }

    async fn dante_subscribe(
        &self,
        rx_device: String,
        rx_channel: u32,
        tx_device: String,
        tx_channel: String,
    ) -> Result<(), PatchbayError> {
        self.inner
            .dante
            .subscribe(&rx_device, rx_channel, &tx_device, &tx_channel)
            .await
    }

    async fn dante_unsubscribe(
        &self,
        rx_device: String,
        rx_channel: u32,
    ) -> Result<(), PatchbayError> {
        self.inner.dante.unsubscribe(&rx_device, rx_channel).await
    }

    async fn dante_config(&self) -> Result<Vec<DanteDeviceConfig>, PatchbayError> {
        Ok(self.inner.presets.dante_config())
    }

    async fn save_dante_config(&self) -> Result<u32, PatchbayError> {
        // Live ARC scan (mDNS + per-device channel query — seconds).
        let devices = self.inner.dante.network().await?;
        // Only persist devices we actually read (an unreachable device
        // reports empty channels; saving those would wipe good names).
        let cfg: Vec<DanteDeviceConfig> = devices
            .iter()
            .filter(|d| !d.unreachable)
            .map(DanteDeviceConfig::from_device)
            .collect();
        let n = u32::try_from(cfg.len()).unwrap_or(u32::MAX);
        self.inner.presets.set_dante_config(cfg);
        Ok(n)
    }

    async fn apply_dante_config(&self) -> Result<u32, PatchbayError> {
        let saved = self.inner.presets.dante_config();
        if saved.is_empty() {
            return Ok(0);
        }
        // Scan the live network so we only (re)write subscriptions that
        // actually differ — no needless ARC writes to the console.
        let live = self.inner.dante.network().await.unwrap_or_default();
        let mut current: HashMap<(String, u32), (String, String)> = HashMap::new();
        for d in &live {
            for s in &d.subscriptions {
                current.insert(
                    (d.name.clone(), s.rx_channel),
                    (s.tx_device.clone(), s.tx_channel.clone()),
                );
            }
        }
        let mut applied = 0u32;
        for dev in &saved {
            for s in &dev.subscriptions {
                // Skip saved "unsubscribed" rows — apply never clears.
                if s.tx_channel.trim().is_empty() {
                    continue;
                }
                let want = (s.tx_device.clone(), s.tx_channel.clone());
                if current.get(&(dev.name.clone(), s.rx_channel)) == Some(&want) {
                    continue;
                }
                self.inner
                    .dante
                    .subscribe(&dev.name, s.rx_channel, &s.tx_device, &s.tx_channel)
                    .await?;
                applied = applied.saturating_add(1);
            }
        }
        Ok(applied)
    }

    // ── External devices ─────────────────────────────────────────────

    async fn engine_info(&self) -> Result<crate::proto::EngineInfo, PatchbayError> {
        let pipewire = if !cfg!(target_os = "linux") {
            "unsupported"
        } else if engine::pipewire_enabled() {
            "on"
        } else {
            "off"
        };
        Ok(crate::proto::EngineInfo {
            pipewire: pipewire.to_owned(),
            devices: !crate::server::devices::devices_disabled_by_env(),
        })
    }

    async fn listen_address(&self) -> Result<crate::proto::ListenAddress, PatchbayError> {
        Ok(crate::server::net::listen_address(
            self.inner.presets.bind(),
        ))
    }

    async fn set_listen_address(
        &self,
        bind: String,
    ) -> Result<crate::proto::ListenAddress, PatchbayError> {
        let bind = bind.trim().to_owned();
        if !bind.is_empty() && bind.parse::<std::net::SocketAddr>().is_err() {
            return Err(PatchbayError::Internal(format!(
                "`{bind}` isn't a host:port address (try `127.0.0.1:4046` or `0.0.0.0:4046`)"
            )));
        }
        self.inner.presets.set_bind(bind);
        Ok(crate::server::net::listen_address(
            self.inner.presets.bind(),
        ))
    }

    async fn hosts(&self) -> Result<crate::proto::HostsStatus, PatchbayError> {
        Ok(crate::server::peers::status(&self.inner.presets.hosts()))
    }

    async fn add_host(&self, addr: String) -> Result<crate::proto::HostsStatus, PatchbayError> {
        let addr = crate::server::peers::normalize(&addr).map_err(PatchbayError::Internal)?;
        self.inner.presets.add_host(addr);
        Ok(crate::server::peers::status(&self.inner.presets.hosts()))
    }

    async fn remove_host(&self, addr: String) -> Result<crate::proto::HostsStatus, PatchbayError> {
        // Whatever form it was given in, remove what `add_host` stored.
        let addr = crate::server::peers::normalize(&addr).unwrap_or(addr);
        self.inner.presets.remove_host(&addr);
        Ok(crate::server::peers::status(&self.inner.presets.hosts()))
    }

    async fn permissions(&self) -> Result<PermissionsStatus, PatchbayError> {
        Ok(self
            .inner
            .permissions
            .get()
            .map_or_else(crate::server::permissions::fallback_status, |p| p.status()))
    }

    async fn request_permissions(&self) -> Result<PermissionsStatus, PatchbayError> {
        let Some(provider) = self.inner.permissions.get() else {
            let mut status = crate::server::permissions::fallback_status();
            status.note = format!("nothing to request: {}", status.note);
            return Ok(status);
        };
        provider.request();
        let mut status = provider.status();
        status.requesting = true;
        Ok(status)
    }

    async fn clock_report(&self) -> Result<crate::proto::ClockReport, PatchbayError> {
        self.rig_clock_report().await
    }

    async fn dante_prune_plan(
        &self,
        filter: crate::proto::DantePruneFilter,
    ) -> Result<crate::proto::DantePrunePlan, PatchbayError> {
        self.rig_dante_prune_plan(filter).await
    }

    async fn dante_remove_subscriptions(
        &self,
        rx_device: String,
        rx_channels: Vec<u32>,
    ) -> Result<crate::proto::DanteRemoveReport, PatchbayError> {
        self.inner
            .dante
            .remove_subscriptions(&rx_device, &rx_channels)
            .await
    }

    async fn recovery_status(&self) -> Result<crate::proto::RecoveryStatus, PatchbayError> {
        Ok(self.rig_recovery_status())
    }

    async fn set_recovery(
        &self,
        config: crate::proto::RecoveryConfig,
    ) -> Result<crate::proto::RecoveryStatus, PatchbayError> {
        self.rig_set_recovery(config).await
    }

    async fn list_mixes(&self) -> Result<Vec<MixView>, PatchbayError> {
        Ok(self.inner.mixes.views())
    }

    async fn save_mix(&self, mix: MixConfig) -> Result<MixView, PatchbayError> {
        self.inner.mixes.save(mix).await
    }

    async fn delete_mix(&self, name: String) -> Result<(), PatchbayError> {
        self.inner.mixes.delete(&name).await
    }

    async fn set_mix_source(
        &self,
        name: String,
        index: u32,
        gain_db: f64,
        muted: bool,
    ) -> Result<(), PatchbayError> {
        self.inner
            .mixes
            .set_level(&name, index, gain_db, muted, false)
            .await
    }

    async fn set_mix_output(
        &self,
        name: String,
        index: u32,
        gain_db: f64,
        muted: bool,
    ) -> Result<(), PatchbayError> {
        self.inner
            .mixes
            .set_level(&name, index, gain_db, muted, true)
            .await
    }

    async fn mix_meters(&self) -> Result<Vec<MixMeters>, PatchbayError> {
        Ok(self.inner.mixes.meters())
    }

    async fn host_targets(&self) -> Result<HostTargets, PatchbayError> {
        Ok(self.inner.mixes.targets().await)
    }

    async fn host_overview(&self) -> Result<crate::proto::HostOverview, PatchbayError> {
        let mut problems = Vec::new();
        let perms = self
            .inner
            .permissions
            .get()
            .map_or_else(crate::server::permissions::fallback_status, |p| p.status());
        // A denied tap grant isn't an error anywhere in the stack: taps
        // are created and deliver digital silence. Say so here, or every
        // meter reads zero for no visible reason.
        if perms.platform == "macos" && perms.system_audio_recording != "granted" {
            problems.push(crate::proto::HostProblem {
                severity: "error".to_owned(),
                summary: "System Audio Recording isn't granted".to_owned(),
                detail: "Patchbay can still create taps, but they deliver silence — app \
                         meters read zero and mixes carry nothing."
                    .to_owned(),
                fix: "request_permissions".to_owned(),
            });
        }
        for d in self.inner.devices.list() {
            if d.state == crate::proto::DeviceLinkState::Offline {
                problems.push(crate::proto::HostProblem {
                    severity: "warn".to_owned(),
                    summary: format!("{} is offline", d.name),
                    detail: d.error.clone(),
                    fix: "device_offline".to_owned(),
                });
            }
        }
        Ok(self.inner.mixes.overview(problems).await)
    }

    async fn app_meters(&self) -> Result<Vec<crate::proto::AppMeter>, PatchbayError> {
        Ok(self.inner.mixes.app_meters().await)
    }

    async fn virtual_devices(&self) -> Result<crate::proto::VirtualDevicesStatus, PatchbayError> {
        Ok(self.inner.mixes.virtual_devices().await)
    }

    async fn create_virtual_device(
        &self,
        name: String,
        channels: u32,
    ) -> Result<crate::proto::VirtualDeviceView, PatchbayError> {
        self.inner.mixes.create_virtual_device(name, channels).await
    }

    async fn rename_virtual_device(
        &self,
        device: String,
        name: String,
    ) -> Result<(), PatchbayError> {
        self.inner.mixes.rename_virtual_device(device, name).await
    }

    async fn remove_virtual_device(&self, device: String) -> Result<(), PatchbayError> {
        self.inner.mixes.remove_virtual_device(device).await
    }

    async fn aggregates(&self) -> Result<Vec<crate::proto::AggregateView>, PatchbayError> {
        Ok(self.inner.mixes.aggregates().await)
    }

    async fn create_aggregate(
        &self,
        name: String,
        devices: Vec<String>,
    ) -> Result<crate::proto::AggregateView, PatchbayError> {
        self.inner.mixes.create_aggregate(name, devices).await
    }

    async fn remove_aggregate(&self, uid: String) -> Result<(), PatchbayError> {
        self.inner.mixes.remove_aggregate(uid).await
    }

    async fn list_devices(&self) -> Result<Vec<DeviceSummary>, PatchbayError> {
        Ok(self.inner.devices.list())
    }

    async fn families(&self) -> Result<Vec<crate::proto::FamilyInfo>, PatchbayError> {
        Ok(self.inner.devices.family_infos())
    }

    async fn device(&self, id: String) -> Result<DeviceView, PatchbayError> {
        self.inner.devices.view(&id).await
    }

    async fn device_params(
        &self,
        id: String,
        prefix: String,
    ) -> Result<Vec<ParamView>, PatchbayError> {
        self.inner.devices.params(&id, &prefix).await
    }

    async fn set_device_param(
        &self,
        id: String,
        path: String,
        value: DeviceParamValue,
        allow_disruptive: bool,
    ) -> Result<ParamView, PatchbayError> {
        let op = ChangeOp::SetDeviceParam {
            device: id.clone(),
            path: path.clone(),
            value,
        };
        self.commit_rpc(vec![op], allow_disruptive).await?;
        // Source of truth is the device: the adapter confirmed the write
        // by reading it back, and its mirror holds that value.
        self.inner
            .devices
            .params(&id, &path)
            .await?
            .into_iter()
            .find(|p| p.path == path)
            .ok_or_else(|| PatchbayError::not_found("device param", &path))
    }

    async fn set_device_route(
        &self,
        id: String,
        output: DeviceChannel,
        source: Option<DeviceChannel>,
    ) -> Result<DeviceCrosspoint, PatchbayError> {
        let op = ChangeOp::SetDeviceRoute {
            device: id.clone(),
            output: output.clone(),
            source,
        };
        self.commit_rpc(vec![op], false).await?;
        let view = self.inner.devices.view(&id).await?;
        view.routes
            .into_iter()
            .find(|c| c.output == output)
            .ok_or_else(|| PatchbayError::not_found("device output", &output.label()))
    }

    async fn device_meters(&self, id: String) -> Result<DeviceMetersView, PatchbayError> {
        self.inner.devices.meters(&id).await
    }

    async fn all_device_meters(&self) -> Result<Vec<DeviceMetersView>, PatchbayError> {
        Ok(self.inner.devices.all_meters().await)
    }

    async fn save_device_snapshot(
        &self,
        id: String,
        name: String,
        include: Vec<String>,
        exclude: Vec<String>,
    ) -> Result<DeviceSnapshotInfo, PatchbayError> {
        self.inner
            .devices
            .save_snapshot(&id, &name, include, exclude)
            .await
    }

    async fn list_device_snapshots(&self) -> Result<Vec<DeviceSnapshotInfo>, PatchbayError> {
        Ok(self.inner.devices.snapshots())
    }

    async fn delete_device_snapshot(&self, name: String) -> Result<(), PatchbayError> {
        self.inner.devices.delete_snapshot(&name).await
    }

    async fn diff_device_snapshot(
        &self,
        name: String,
        only: Vec<String>,
        allow_disruptive: bool,
    ) -> Result<DeviceRestoreReport, PatchbayError> {
        self.inner
            .devices
            .restore(&name, &only, true, allow_disruptive)
            .await
            .map(|(report, _)| report)
    }

    async fn restore_device_snapshot(
        &self,
        name: String,
        only: Vec<String>,
        dry_run: bool,
        allow_disruptive: bool,
    ) -> Result<DeviceRestoreReport, PatchbayError> {
        let (report, inverse) = self
            .inner
            .devices
            .restore(&name, &only, dry_run, allow_disruptive)
            .await?;
        let changes = report
            .items
            .iter()
            .filter(|i| i.status == crate::proto::DeviceRestoreStatus::Applied)
            .map(|i| format!("{} {}: {} → {}", report.device, i.path, i.current, i.target))
            .collect();
        self.record_change(
            changes::RPC_ORIGIN,
            format!("restore device snapshot '{name}'"),
            changes,
            inverse,
        );
        Ok(report)
    }

    // ── Changes: dry run, batch, journal, undo ──────────────────────

    async fn plan_changes(&self, request: ChangeRequest) -> Result<ChangePlan, PatchbayError> {
        tel::set(tel::CHANGE_DRY_RUN, true);
        let policy = crate::server::plan::changes::Policy {
            allow_disruptive: request.allow_disruptive,
            missing: missing_of(&request),
        };
        Ok(self.plan_ops(&request.ops, policy).await)
    }

    async fn apply_changes(&self, request: ChangeRequest) -> Result<ChangeOutcome, PatchbayError> {
        let missing = missing_of(&request);
        Ok(self.commit(request, missing).await.outcome)
    }

    async fn preset_changes(
        &self,
        name: String,
        exclusive: bool,
    ) -> Result<ChangeRequest, PatchbayError> {
        let preset = self
            .inner
            .presets
            .preset(&name)
            .ok_or_else(|| PatchbayError::not_found("preset", &name))?;
        Ok(self.preset_request(&preset, exclusive))
    }

    async fn history(&self, limit: u32) -> Result<Vec<JournalEntry>, PatchbayError> {
        Ok(self.history_entries(limit))
    }

    async fn undo(&self, request: UndoRequest) -> Result<ChangeOutcome, PatchbayError> {
        self.undo_entries(request).await
    }

    async fn list_scenes(&self) -> Result<Vec<SceneInfo>, PatchbayError> {
        Ok(self.scene_infos())
    }

    async fn scene(&self, name: String) -> Result<RigScene, PatchbayError> {
        self.scene_by_name(&name)
    }

    async fn save_scene(&self, save: SceneSave) -> Result<SceneInfo, PatchbayError> {
        self.scene_save(save).await
    }

    async fn recall_scene(
        &self,
        name: String,
        recall: SceneRecall,
    ) -> Result<SceneReport, PatchbayError> {
        self.scene_recall(&name, &recall).await
    }

    async fn delete_scene(&self, name: String) -> Result<(), PatchbayError> {
        self.scene_delete(name).await
    }

    async fn flow_graph(&self, rescan: bool) -> Result<crate::proto::FlowGraph, PatchbayError> {
        self.flow_now(rescan).await
    }

    async fn list_sources(&self) -> Result<Vec<crate::proto::SignalSource>, PatchbayError> {
        Ok(self.inner.presets.sources())
    }

    async fn save_source(
        &self,
        source: crate::proto::SignalSource,
    ) -> Result<crate::proto::SignalSource, PatchbayError> {
        self.source_save(source)
    }

    async fn delete_source(&self, name: String) -> Result<(), PatchbayError> {
        self.source_delete(&name)
    }

    async fn port_names(
        &self,
        device: String,
    ) -> Result<Vec<crate::proto::DevicePortNames>, PatchbayError> {
        let user: HashMap<String, String> = self
            .inner
            .presets
            .aliases()
            .into_iter()
            .map(|a| (a.target, a.alias))
            .collect();
        let store = self.inner.store.read();
        let all = self.inner.naming.views("", &store, &user);
        let query = device.trim();
        if query.is_empty() {
            return Ok(all);
        }
        // A device by any device addressing, else by its ALSA card or a
        // node's label (`Galaxy 32`, `Apollo x16D`), spaces and case
        // ignored.
        let by_device = self.inner.devices.device_name(query).ok();
        let norm = |s: &str| -> String {
            s.chars()
                .filter(char::is_ascii_alphanumeric)
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let q = norm(query);
        let label_of = |node: &str| {
            store
                .nodes
                .values()
                .find(|n| n.name == node)
                .map(|n| norm(&n.label))
                .unwrap_or_default()
        };
        let found: Vec<_> = all
            .into_iter()
            .filter(|v| {
                by_device.as_deref() == Some(v.device.as_str())
                    || norm(&v.device) == q
                    || v.names.as_ref().is_some_and(|n| norm(&n.card) == q)
                    || v.nodes.iter().any(|n| label_of(n) == q)
            })
            .collect();
        if found.is_empty() {
            return Err(PatchbayError::not_found("device with port names", &query));
        }
        Ok(found)
    }

    async fn refresh_port_names(&self, device: String, import: bool) -> Result<u32, PatchbayError> {
        self.inner
            .devices
            .refresh_port_names(device.trim(), import)
            .await
    }

    async fn set_channel_name(
        &self,
        device: String,
        channel: String,
        name: String,
    ) -> Result<(), PatchbayError> {
        self.inner
            .devices
            .set_channel_name(&device, channel, name)
            .await
    }

    async fn channel_names(
        &self,
        device: String,
    ) -> Result<Vec<crate::proto::ChannelNameEntry>, PatchbayError> {
        let name = self.inner.devices.device_name(&device)?;
        Ok(self
            .inner
            .presets
            .channel_names(&name)
            .into_iter()
            .map(|(channel, n)| crate::proto::ChannelNameEntry {
                device: name.clone(),
                channel,
                name: n,
            })
            .collect())
    }
}

#[cfg(test)]
mod derived_alias_tests {
    use super::*;
    use crate::naming::{Carried, ChannelSpec, build_side};
    use crate::proto::{DerivedNames, DeviceConfig, PortDirection, PortSide};
    use crate::server::plan::fixtures::{node, port, store_with};

    #[test]
    fn a_user_alias_wins_over_a_derived_name() {
        let dir = std::env::temp_dir().join(format!(
            "patchbay-derived-alias-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).ok();
        let path = dir.join("patchbay.styx");
        drop(std::fs::remove_file(&path));
        let presets = PresetStore::open_at(path);
        let mut n = node(1, "alsa_input.pci-0000_6f_00.0.multichannel-input");
        n.alsa_card = "Galaxy32".into();
        let store = store_with(
            &[n],
            &[
                port(10, 1, "capture_AUX0", PortDirection::Output),
                port(11, 1, "capture_AUX1", PortDirection::Output),
            ],
            &[],
        );
        let naming = PortNaming::default();
        naming.record(
            &DeviceConfig::new("galaxy32", "antelope-galaxy32"),
            "g",
            Ok(DerivedNames {
                card: "Galaxy32".into(),
                sides: vec![build_side(
                    PortSide::Capture,
                    "DAW In",
                    (0..2)
                        .map(|ch| ChannelSpec {
                            channel: ch,
                            carries: Some(Carried::new(format!("Line In {}", ch + 1), "")),
                        })
                        .collect(),
                )],
            }),
        );
        let target = "alsa_input.pci-0000_6f_00.0.multichannel-input:capture_AUX0";
        presets.set_alias(target.to_owned(), "Kick".to_owned());
        let all = alias_map(&presets, &naming, &store);
        assert_eq!(all.get(target).map(String::as_str), Some("Kick"));
        assert_eq!(
            all.get("alsa_input.pci-0000_6f_00.0.multichannel-input:capture_AUX1")
                .map(String::as_str),
            Some("DAW In 2 · Line In 2")
        );
        // Derived names never reach the user's own alias list.
        assert!(
            !presets
                .aliases()
                .iter()
                .any(|a| a.target.ends_with("capture_AUX1")),
            "a fresh config's seeded aliases only, plus the user's one"
        );
    }
}
