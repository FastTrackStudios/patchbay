// patchbay — the scriptable / AI-friendly surface of the patchbay.
//
// Talks to a RUNNING Patchbay app over ws (default
// `ws://127.0.0.1:4046/vox`, override `PATCHBAY_ADDR`/`--url`); if none
// is up, spins its own in-process engine so it works headless too.
// Every read command takes `--json` for machine consumption; names
// accept node/port ALIASES everywhere, so "connect the Guitar channel
// into REAPER in 3" works without knowing `capture_23`.

mod cli_bus;
mod cli_changes;
mod cli_device;
mod cli_flow;
mod cli_meters;
mod cli_mix;
mod cli_names;
mod cli_rig;
mod cli_scene;

use std::collections::HashMap;
use std::sync::Arc;

use clap::{Parser, Subcommand};
use patchbay::proto::services::patchbay_service::PatchbayServiceStreamClient;
use patchbay::proto::{
    ChangeOp, DanteDevice, DanteStatus, GraphSnapshot, LatencyRule, NamedRoute,
    PatchbayServiceClient, PortDirection, PresetLink, PwNode, RouteEndpoint, ServiceAction,
};

#[derive(Parser)]
#[command(
    name = "patchbay",
    about = "Agent-friendly PipeWire and Dante studio routing control"
)]
struct Cli {
    /// ws endpoint of a running Patchbay app.
    #[arg(long, env = "PATCHBAY_ADDR", default_value = "ws://127.0.0.1:4046/vox")]
    url: String,

    /// Don't try `--url`; run a private in-process engine instead.
    /// Without this, failing to reach a running app is an ERROR — a
    /// silent fallback would quietly open a second `PipeWire` connection
    /// and edit the graph from a different process than you expected.
    #[arg(long, global = true)]
    local: bool,

    /// Machine-readable output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Engine + graph + clock + dante overview.
    Status,
    /// Full graph snapshot, including aliases when `--json` is used.
    #[command(alias = "snapshot")]
    Graph,
    /// Read-only rig and Dante health check. Exits successfully after
    /// printing findings so agents can consume the JSON report directly.
    #[command(alias = "doctor")]
    Health {
        /// Return exit code 1 when an error-level finding is present.
        #[arg(long)]
        strict: bool,
    },
    /// List nodes (aliases shown; `--json` for the full record).
    Nodes,
    /// List a node's ports with aliases (`node` = name, label, or alias).
    /// `--json` gives each port with its `alias` (the user's, else the
    /// name derived from the device's routing).
    Ports { node: String },
    /// Derived port names: what each interface channel carries, from the
    /// device's live routing, with stereo pairs. See `patchbay names --help`.
    Names {
        #[command(subcommand)]
        cmd: cli_names::NamesCmd,
    },
    /// List links in name form.
    Links,
    /// Link an output to an input: `connect <node>:<port> <node>:<port>`
    /// (names or aliases on both sides).
    Connect {
        output: String,
        input: String,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove one link (same addressing as `connect`).
    Disconnect {
        output: String,
        input: String,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
    },
    /// Link every numeric-suffix channel of one node into another 1:1.
    Connect1to1 {
        output_node: String,
        input_node: String,
    },
    /// Remove every link from one node into another.
    DisconnectNodes {
        output_node: String,
        input_node: String,
    },
    /// Routing presets.
    Preset {
        #[command(subcommand)]
        cmd: PresetCmd,
    },
    /// Display aliases (`target` = `node` or `node:port`).
    Alias {
        #[command(subcommand)]
        cmd: AliasCmd,
    },
    /// Named auto-connect routes: explicit, alias-addressed links the
    /// engine re-creates whenever both ends appear.
    Route {
        #[command(subcommand)]
        cmd: RouteCmd,
    },
    /// Input buses: fixed 1–64 channel recording slots the DAW records
    /// from, while patchbay links physical channels into them.
    Bus {
        #[command(subcommand)]
        cmd: cli_bus::BusCmd,
    },
    /// Follow a signal through the whole rig: devices, Dante, drivers and
    /// `PipeWire`. See `patchbay trace --help`.
    Trace(cli_flow::TraceArgs),
    /// Name what you're recording and the channels that are it ("Acoustic
    /// guitar" = two mics and a DI). See `patchbay source --help`.
    Source {
        #[command(subcommand)]
        cmd: cli_flow::SourceCmd,
    },
    /// Rig scenes: the clock, a snapshot per device, the input buses, the
    /// named routes and the links under one name. `scene diff` before
    /// `scene recall`; disruptive changes need `--allow-disruptive`.
    Scene {
        #[command(subcommand)]
        cmd: cli_scene::SceneCmd,
    },
    /// Alias a node's ports from a REAPER `ChanMap` file (channel names
    /// → port aliases). Empty path = the host's default chanmap.
    Chanmap {
        /// Node to name (name, label, or alias).
        node: String,
        /// `ChanMap` path; empty = `~/.fasttrackstudio/Reaper/ChanMaps/<host>.ReaperChanMap`.
        #[arg(long, default_value = "")]
        path: String,
    },
    /// Alias a node's ports from a live Dante device's channel names
    /// over ARC (channel N → port `*_N` by numeric suffix). The device
    /// must be one from `dante list` whose numbering matches the node's
    /// ports 1:1. NOTE: the local Inferno soundcard isn't in mDNS
    /// discovery yet (only remote consoles/interfaces are), so this
    /// can't name the local proxy from its own labels — see `dante list`.
    InfernoNames {
        /// Node to name (any node with numbered ports).
        node: String,
        /// `rx` (received channels → capture/input ports) or
        /// `tx` (transmitted channels → playback/output ports).
        direction: String,
        /// Dante device name (from `dante list`); empty = first discovered.
        #[arg(long, default_value = "")]
        device: String,
    },
    /// Show or force the graph quantum (`auto` clears the force).
    Quantum { frames: Option<String> },
    /// Apply a batch document of changes (device param sets, routes,
    /// connects/disconnects, aliases) as ONE journal entry: everything is
    /// validated and planned first, any blocked step refuses the whole
    /// batch, and one `patchbay undo` reverts it.
    ///
    /// JSON, a list of ops or `{"label": …, "ops": [ … ]}`, each op
    /// tagged by `op`: `connect` / `disconnect` `{link: {output_node,
    /// output_port, input_node, input_port}}`, `set_route` `{route}`,
    /// `remove_route` `{name}`, `set_alias` `{target, alias}`,
    /// `set_device_param` `{device, path, value: {type, value}}` (a
    /// `{"type": "text", "value": "-6 dB"}` value is read as the param's
    /// kind), `set_device_route` `{device, output: {group, channel},
    /// source}`, `force_quantum` `{frames}`. Or the same in styx, tagged by
    /// variant name: `ops (@ForceQuantum{frames 128})`.
    Apply(cli_changes::ApplyArgs),
    /// The change journal, newest first: who changed what, and the
    /// journal id `undo --to` takes.
    History {
        /// How many entries (0 = all the journal keeps).
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Revert the newest change (or N, or everything from `--to <id>`)
    /// by replaying the journaled inverses newest first. Refuses, and
    /// says why, when an inverse no longer applies (a node vanished, a
    /// device is offline).
    Undo(cli_changes::UndoArgs),
    /// The rig's clock and latency: the master, every device's sync
    /// source / lock / rate, ALSA buffering per hardware node, the graph
    /// clock, and clock warnings. Read-only.
    Clock,
    /// The recovery supervisor: restarts the user unit behind a device
    /// family that went offline (Manager Server, UA mixer daemon), with
    /// backoff. `status` (default), `enable`, `disable [--family <f>]`.
    Recovery {
        #[command(subcommand)]
        cmd: Option<cli_rig::RecoveryCmd>,
    },
    /// Managed systemd units (status, or `restart|start|stop <unit>`).
    #[command(alias = "service")]
    Services {
        action: Option<String>,
        unit: Option<String>,
    },
    /// Dante network (ARC): devices, channels, subscriptions.
    Dante {
        #[command(subcommand)]
        cmd: DanteCmd,
    },
    /// Per-app latency rules.
    Latency {
        #[command(subcommand)]
        cmd: LatencyCmd,
    },
    /// The device families this engine can connect: config kind, label,
    /// platforms, and whether each runs here.
    Families,
    /// External hardware (Antelope Galaxy32, …): list, params, routing,
    /// named snapshots. See `patchbay device --help`.
    Device {
        #[command(subcommand)]
        cmd: cli_device::DeviceCmd,
    },
    /// Every device's level meters at a glance: how many channels carry
    /// signal and which are clipping. Meters run only while something
    /// reads them; `--watch` keeps reading (ctrl-c to stop). Per channel:
    /// `patchbay device meters <id>`.
    Meters {
        /// Keep reading and redraw until interrupted (`--json`: one JSON
        /// array per line).
        #[arg(long)]
        watch: bool,
    },
    /// Loopback / OBS-style host audio mixes (macOS): apps, inputs and
    /// system audio summed into outputs like the "Broadcast" virtual mic.
    /// See `patchbay mix --help`.
    Mix {
        #[command(subcommand)]
        cmd: cli_mix::MixCmd,
    },
    /// What is making sound on this machine right now: every app with
    /// audio and the device it plays to, the devices, the mixes, and
    /// anything that needs attention. The dashboard, as text.
    Now {
        /// Include apps that hold an audio client but aren't playing.
        #[arg(long)]
        all: bool,
        /// Follow live app levels for this many seconds instead of
        /// printing once. Metering taps exist only while something is
        /// watching, so the first reading takes a moment to appear.
        #[arg(long, value_name = "SECONDS")]
        watch: Option<u64>,
    },
    /// Patchbay's virtual audio devices (macOS, `Patchbay.driver`):
    /// loopbacks created, renamed and removed at runtime.
    Virtual {
        #[command(subcommand)]
        cmd: cli_mix::VirtualCmd,
    },
    /// Where the RPC and the browser remote listen. With no argument,
    /// show it and the URLs other machines would use.
    ///
    /// The RPC is UNAUTHENTICATED: anything that can reach it can
    /// re-route this machine's audio and write to the consoles the
    /// device adapters are connected to. Only open it on a network you
    /// control.
    Listen {
        /// `lan` (every interface), `local` (this machine only), or an
        /// explicit `host:port`. Saved; takes effect on the next start.
        #[arg(value_name = "lan|local|HOST:PORT")]
        to: Option<String>,
    },
    /// macOS privacy permissions of the running app (System Audio
    /// Recording, Microphone, Local Network). `permissions request` asks
    /// the app to show the system prompts / System Settings alert again.
    Permissions {
        #[command(subcommand)]
        cmd: Option<PermissionsCmd>,
    },
    /// Run the engine headless (no window) and serve it at `--bind`
    /// (`/vox` ws for this CLI and remotes). Useful on hosts without a
    /// desktop session, and on macOS where only the device layer runs.
    Serve {
        /// Address to listen on (`0.0.0.0:4046` to expose on the LAN).
        #[arg(long, default_value = "127.0.0.1:4046")]
        bind: String,
    },
}

#[derive(Subcommand, Clone, Copy)]
enum PermissionsCmd {
    /// Show the current state (the default).
    Status,
    /// Ask the app to re-run its permission flow (returns at once; the
    /// prompts appear in the app — check again with `permissions`).
    Request,
}

#[derive(Subcommand)]
enum PresetCmd {
    List,
    /// Snapshot current connections under a name.
    Save {
        name: String,
    },
    /// Re-create a preset's links; `--exclusive` also removes others.
    Apply {
        name: String,
        #[arg(long)]
        exclusive: bool,
        /// Show exactly which links would be added/removed and stop.
        #[arg(long)]
        dry_run: bool,
    },
    Delete {
        name: String,
    },
}

#[derive(Subcommand)]
enum AliasCmd {
    List,
    /// Empty alias clears.
    Set {
        target: String,
        alias: String,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
enum RouteCmd {
    List,
    /// Add/replace a route: `<name> <from> <to>`, each endpoint written
    /// `Node:Port` (or just `Port`). Port is an alias or raw name,
    /// matched normalized — `"Engineer TB"` hits `"81 - Engineer TB
    /// [DSP]"`. E.g. `route set eng-tb "Inferno source:Engineer TB
    /// [DSP]" "REAPER:Engineer TB"`.
    Set {
        name: String,
        from: String,
        to: String,
        /// Store it disabled (won't auto-connect until re-set enabled).
        #[arg(long)]
        disabled: bool,
        /// Show the plan (the rule and the links it makes now) and stop.
        #[arg(long)]
        dry_run: bool,
    },
    /// Bank route: wire a whole output node to a whole input node 1:1
    /// by channel number (`out<N>`/`capture_N` → `in<N>`/`playback_N`), and keep
    /// it wired. `<name> <output-node> <input-node>` (node name or alias).
    /// E.g. `route bank inferno-to-reaper "Inferno source" REAPER`.
    Bank {
        name: String,
        output_node: String,
        input_node: String,
        /// Show the plan (the rule and the links it makes now) and stop.
        #[arg(long)]
        dry_run: bool,
    },
    Remove {
        name: String,
        /// Show the plan and stop.
        #[arg(long)]
        dry_run: bool,
    },
    /// Apply all enabled routes now; prints links created.
    Apply,
}

/// Parse `Node:Port` (or bare `Port`) into a route endpoint. Splits on
/// the FIRST colon — node names and port aliases don't contain colons.
pub(crate) fn parse_endpoint(s: &str) -> RouteEndpoint {
    match s.split_once(':') {
        Some((node, port)) => RouteEndpoint {
            node: node.trim().to_string(),
            port: port.trim().to_string(),
        },
        None => RouteEndpoint {
            node: String::new(),
            port: s.trim().to_string(),
        },
    }
}

#[derive(Subcommand)]
enum DanteCmd {
    /// Discover devices + channels + subscriptions (slow: mDNS + ARC).
    List,
    /// Show the Dante stack and live subscription health.
    Health {
        /// Return exit code 1 when an error-level finding is present.
        #[arg(long)]
        strict: bool,
    },
    /// Explicitly repair selected Dante/rig problems.
    Repair {
        /// Start dante.target when it is installed but inactive.
        #[arg(long)]
        start_stack: bool,
        /// Restart managed units currently in the failed state.
        #[arg(long)]
        restart_failed: bool,
        /// Re-apply the saved, non-destructive Dante subscription snapshot.
        #[arg(long)]
        apply_config: bool,
        /// Run all of the repair actions above.
        #[arg(long)]
        all: bool,
    },
    /// Subscribe `<rx_device> <rx_channel> <tx_device> <tx_channel>`.
    Subscribe {
        rx_device: String,
        rx_channel: u32,
        tx_device: String,
        tx_channel: String,
    },
    Unsubscribe {
        rx_device: String,
        rx_channel: u32,
    },
    /// Scan + persist the Dante routing snapshot (device channel names +
    /// subscriptions) to config.
    Save,
    /// Show the saved Dante config (`--json` for the full record).
    Config,
    /// Re-apply saved subscriptions to the live network (non-destructive).
    Apply,
    /// Receive-subscription cleanup: `prune` (stale ones; a dry run unless
    /// `--yes`) and `remove <rx_device> <rx_channel…>`.
    Subscriptions {
        #[command(subcommand)]
        cmd: cli_rig::SubscriptionsCmd,
    },
}

#[derive(Subcommand)]
enum LatencyCmd {
    List,
    /// Set a rule: `<node> <quantum>` (`--request` for a soft request
    /// instead of a hard pin).
    Set {
        pattern: String,
        quantum: u32,
        #[arg(long)]
        request: bool,
    },
    Remove {
        pattern: String,
    },
}

// ─── Client plumbing ────────────────────────────────────────────────────

/// Ws to the running app, or — with `--local` — a private in-process
/// engine (~1.5s settle): one connection, its lanes kept for the stream
/// client and for any family section a verb opens ([`lanes`]).
async fn client(url: &str, local: bool) -> eyre::Result<PatchbayServiceClient> {
    let lanes = if local {
        eprintln!("(--local: running a private in-process engine)");
        let backend = patchbay::server::PatchbayBackend::new();
        let scope = architect::Scope::new();
        let server = Arc::new(architect::LocalServer::serve(
            backend.router(),
            Arc::clone(&scope),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        // Leak so the acceptor + engine outlive this fn.
        Box::leak(Box::new((scope, backend)));
        patchbay::lanes::Lanes::Local(server)
    } else {
        let link = vox_websocket::WsLink::connect(url).await.map_err(|e| {
            eyre::eyre!(
                "no Patchbay app at {url} ({e}).\n\
                 Start the app, or pass --local to run a private in-process engine."
            )
        })?;
        vox_core::initiator_on(link)
            .establish_connection()
            .await
            .map(patchbay::lanes::Lanes::Remote)
            .map_err(|e| eyre::eyre!("handshake with {url} failed: {e:?}"))?
    };
    let client = lanes
        .open::<PatchbayServiceClient>()
        .await
        .map_err(|e| eyre::eyre!(e))?;
    let _ = LANES.set(lanes);
    Ok(client)
}

/// The connection `client` made.
static LANES: std::sync::OnceLock<patchbay::lanes::Lanes> = std::sync::OnceLock::new();

/// The connection `client` made: a family's own section is a lane on it
/// (`lanes()?.open::<DanteServiceClient>()`).
#[allow(dead_code)] // the first family section's verbs use it (studio#420)
fn lanes() -> eyre::Result<&'static patchbay::lanes::Lanes> {
    LANES.get().ok_or_else(|| eyre::eyre!("no connection yet"))
}

/// A `#[subscribe]` stream client, a lane on `client`'s connection.
async fn stream_client(_url: String) -> eyre::Result<PatchbayServiceStreamClient> {
    lanes()?
        .open::<PatchbayServiceStreamClient>()
        .await
        .map_err(|e| eyre::eyre!(e))
}

/// `patchbay serve`: the engine without a window.
async fn serve(bind: String) -> eyre::Result<()> {
    let backend = patchbay::server::PatchbayBackend::new();
    backend.start_recovery();
    eprintln!("patchbay engine serving ws://{bind}/vox (ctrl-c to stop)");
    // Ungated as before: no PermissionsGate on this engine yet (FastTrackStudios/studio#362).
    architect::host::EngineHost::ungated(backend.router(), bind)
        .serve()
        .await;
    Ok(())
}

/// Resolve a node by name, label, or alias (case-insensitive; exact
/// name wins, then unique substring-ish matches error out loudly).
fn find_node<'a>(
    graph: &'a GraphSnapshot,
    aliases: &HashMap<String, String>,
    query: &str,
) -> eyre::Result<&'a PwNode> {
    let q = query.to_lowercase();
    if let Some(n) = graph.nodes.iter().find(|n| n.name == query) {
        return Ok(n);
    }
    let matches: Vec<&PwNode> = graph
        .nodes
        .iter()
        .filter(|n| {
            n.name.to_lowercase() == q
                || n.label.to_lowercase() == q
                || aliases.get(&n.name).is_some_and(|a| a.to_lowercase() == q)
        })
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => eyre::bail!("no node matches '{query}' (try `patchbay-cli nodes`)"),
        many => eyre::bail!(
            "'{query}' is ambiguous ({} nodes match) — use the exact node.name",
            many.len()
        ),
    }
}

/// Resolve `<node>:<port>` (aliases OK on both halves) to a port id.
fn find_port(
    graph: &GraphSnapshot,
    aliases: &HashMap<String, String>,
    spec: &str,
    direction: PortDirection,
) -> eyre::Result<u32> {
    let (node_q, port_q) = spec
        .rsplit_once(':')
        .ok_or_else(|| eyre::eyre!("'{spec}' — expected <node>:<port>"))?;
    let node = find_node(graph, aliases, node_q)?;
    let pq = port_q.to_lowercase();
    let matches: Vec<u32> = graph
        .ports
        .iter()
        .filter(|p| p.node_id == node.id && p.direction == direction)
        .filter(|p| {
            p.name.to_lowercase() == pq
                || aliases
                    .get(&format!("{}:{}", node.name, p.name))
                    .is_some_and(|a| a.to_lowercase() == pq)
        })
        .map(|p| p.id)
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => eyre::bail!(
            "no {direction:?} port '{port_q}' on '{}' (try `patchbay-cli ports '{}'`)",
            node.name,
            node.name
        ),
        many => eyre::bail!("'{spec}' is ambiguous ({} ports match)", many.len()),
    }
}

/// The names of a link between two port ids, the form changes take.
fn link_names(graph: &GraphSnapshot, out: u32, inp: u32) -> eyre::Result<PresetLink> {
    let end = |id: u32| -> eyre::Result<(String, String)> {
        let port = graph
            .ports
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| eyre::eyre!("port {id} vanished"))?;
        let node = graph
            .nodes
            .iter()
            .find(|n| n.id == port.node_id)
            .ok_or_else(|| eyre::eyre!("node of port {id} vanished"))?;
        Ok((node.name.clone(), port.name.clone()))
    };
    let (output_node, output_port) = end(out)?;
    let (input_node, input_port) = end(inp)?;
    Ok(PresetLink {
        output_node,
        output_port,
        input_node,
        input_port,
    })
}

fn alias_map(entries: Vec<patchbay::proto::AliasEntry>) -> HashMap<String, String> {
    entries.into_iter().map(|a| (a.target, a.alias)).collect()
}

pub(crate) fn ok_or_msg<T, E: std::fmt::Display>(r: Result<T, E>) -> eyre::Result<T> {
    r.map_err(|e| eyre::eyre!("{e}"))
}

fn print_health(report: &patchbay::report::HealthReport, json: bool) -> eyre::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
        return Ok(());
    }
    println!(
        "health: {}",
        if report.ok {
            "ok"
        } else {
            "attention required"
        }
    );
    println!(
        "graph: {} nodes / {} ports / {} links ({} active)",
        report.graph.nodes, report.graph.ports, report.graph.links, report.graph.active_links
    );
    println!(
        "clock: {} Hz, quantum {} (force {})",
        report.clock.rate, report.clock.quantum, report.clock.force_quantum
    );
    if let Some(rig) = &report.rig_clock {
        println!(
            "master clock: {}",
            rig.master.as_deref().unwrap_or("(none named)")
        );
    }
    if let Some(recovery) = &report.recovery {
        println!(
            "recovery: {}{}",
            if recovery.config.disabled {
                "disabled"
            } else {
                "enabled"
            },
            if recovery.running {
                ""
            } else {
                " (not running in this engine)"
            }
        );
    }
    println!(
        "dante: stack {} / {} device(s) / {} subscription(s)",
        if report.dante.active {
            "active"
        } else {
            "inactive"
        },
        report.dante_devices.len(),
        report
            .dante_devices
            .iter()
            .map(|device| device.subscriptions.len())
            .sum::<usize>()
    );
    for finding in &report.issues {
        println!(
            "  [{}] {}: {} — {}",
            finding.severity, finding.target, finding.code, finding.detail
        );
    }
    if report.issues.is_empty() {
        println!("  no findings");
    }
    Ok(())
}

fn print_dante_health(
    dante: &DanteStatus,
    devices: &[DanteDevice],
    scan_error: Option<&str>,
    issues: &[patchbay::report::HealthIssue],
    json: bool,
) -> eyre::Result<()> {
    let ok = !issues.iter().any(|finding| finding.severity == "error");
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": ok,
                "dante": dante,
                "devices": devices,
                "scan_error": scan_error,
                "issues": issues,
            }))?
        );
        return Ok(());
    }
    println!(
        "dante health: {} (stack {}, {} device(s))",
        if ok { "ok" } else { "attention required" },
        if dante.active { "active" } else { "inactive" },
        devices.len()
    );
    if let Some(error) = scan_error {
        println!("  [error] network scan failed: {error}");
    }
    for device in devices {
        let unhealthy = device
            .subscriptions
            .iter()
            .filter(|subscription| !subscription.is_connected())
            .count();
        println!(
            "  {} @ {} — {} tx / {} rx / {} sub(s), {} unhealthy{}",
            device.name,
            device.ip,
            device.tx.len(),
            device.rx.len(),
            device.subscriptions.len(),
            unhealthy,
            if device.unreachable {
                " [ARC unreachable]"
            } else {
                ""
            }
        );
    }
    for finding in issues {
        println!(
            "  [{}] {}: {} — {}",
            finding.severity, finding.target, finding.code, finding.detail
        );
    }
    Ok(())
}

// One arm per subcommand: a flat dispatch table is the clearest shape
// for a CLI, and splitting it into 30 one-call helpers would only move
// the length around.
/// Worker stack size for the CLI's runtime (and so `patchbay serve`'s
/// engine): the RPC dispatch futures outgrow tokio's 2 MiB default in
/// debug builds. Same as [`patchbay::server::RUNTIME_STACK`].
fn main() -> eyre::Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(patchbay::server::RUNTIME_STACK)
        .build()?
        .block_on(run())
}

#[allow(clippy::too_many_lines)]
async fn run() -> eyre::Result<()> {
    let cli = Cli::parse();
    patchbay_antelope::register();
    patchbay_apollo::register();
    // The families that are extensions of their own, for the engines this
    // CLI runs (`serve`, `--local`).
    patchbay_yamaha_tf::register();
    if let Cmd::Serve { bind } = cli.cmd {
        return serve(bind).await;
    }
    let c = client(&cli.url, cli.local).await?;

    match cli.cmd {
        Cmd::Serve { .. } => {}
        Cmd::Names { cmd } => {
            if cli.local {
                cli_device::settle_local(&c).await;
            }
            cli_names::run(&c, cmd, cli.json).await?;
        }
        Cmd::Device { cmd } => {
            if cli.local {
                cli_device::settle_local(&c).await;
            }
            let url = cli.url.clone();
            cli_device::run(&c, || stream_client(url), cmd, cli.json).await?;
        }
        Cmd::Meters { watch } => {
            if cli.local {
                cli_device::settle_local(&c).await;
            }
            cli_meters::all(&c, watch, cli.json).await?;
        }
        Cmd::Status => {
            if cli.json {
                println!("{}", ok_or_msg(patchbay::report::status(&c).await)?);
            } else {
                let g = ok_or_msg(c.graph().await)?;
                let clock = ok_or_msg(c.clock().await)?;
                let dante = ok_or_msg(c.dante_status().await)?;
                println!(
                    "graph: {} nodes / {} ports / {} links",
                    g.nodes.len(),
                    g.ports.len(),
                    g.links.len()
                );
                println!(
                    "clock: {} Hz, quantum {} (force {}), range {}–{}",
                    clock.rate,
                    clock.quantum,
                    clock.force_quantum,
                    clock.min_quantum,
                    clock.max_quantum
                );
                println!(
                    "dante stack: {}",
                    if dante.active { "active" } else { "inactive" }
                );
                let pipewire = c
                    .engine_info()
                    .await
                    .map_or_else(|_| "unknown".to_owned(), |i| i.pipewire);
                println!("pipewire: {pipewire}");
                if let Ok(rig) = c.clock_report().await {
                    let summary = patchbay::report::clock_summary(&rig);
                    println!(
                        "master clock: {}",
                        summary.master.as_deref().unwrap_or("(none named)")
                    );
                    for device in &summary.devices {
                        println!("  {device}");
                    }
                    if !summary.findings.is_empty() {
                        println!(
                            "clock warnings: {} (see `patchbay clock`)",
                            summary.findings.join(", ")
                        );
                    }
                }
            }
        }
        Cmd::Graph => {
            let graph = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "graph": graph,
                        "aliases": aliases,
                    }))?
                );
            } else {
                println!(
                    "graph: {} nodes / {} ports / {} links",
                    graph.nodes.len(),
                    graph.ports.len(),
                    graph.links.len()
                );
                println!("use `patchbay nodes`, `patchbay ports <node>`, or `patchbay links`");
            }
        }
        Cmd::Trace(args) => {
            if cli.local {
                cli_device::settle_local(&c).await;
            }
            Box::pin(cli_flow::trace(&c, args, cli.json)).await?;
        }
        Cmd::Source { cmd } => {
            if cli.local {
                cli_device::settle_local(&c).await;
            }
            Box::pin(cli_flow::source(&c, cmd, cli.json)).await?;
        }
        Cmd::Scene { cmd } => {
            if cli.local {
                cli_device::settle_local(&c).await;
            }
            Box::pin(cli_scene::run(&c, cmd, cli.json)).await?;
        }
        Cmd::Bus { cmd } => {
            Box::pin(cli_bus::run(&c, cmd, cli.json)).await?;
        }
        Cmd::Mix { cmd } => {
            Box::pin(cli_mix::run(&c, cmd, cli.json)).await?;
        }
        Cmd::Virtual { cmd } => {
            Box::pin(cli_mix::run_virtual(&c, cmd, cli.json)).await?;
        }
        Cmd::Now { all, watch } => match watch {
            Some(secs) => Box::pin(cli_mix::watch_now(&c, all, secs)).await?,
            None => Box::pin(cli_mix::run_now(&c, all, cli.json)).await?,
        },
        Cmd::Listen { to } => {
            Box::pin(cli_mix::run_listen(&c, to, cli.json)).await?;
        }
        Cmd::Permissions { cmd } => {
            let status = match cmd.unwrap_or(PermissionsCmd::Status) {
                PermissionsCmd::Status => ok_or_msg(c.permissions().await)?,
                PermissionsCmd::Request => ok_or_msg(c.request_permissions().await)?,
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!(
                    "platform: {}{}",
                    status.platform,
                    if status.bundled {
                        " (Patchbay.app)"
                    } else {
                        ""
                    }
                );
                println!("system audio recording: {}", status.system_audio_recording);
                println!("microphone:             {}", status.microphone);
                println!("local network:          {}", status.local_network);
                if status.requesting {
                    println!("request in progress:    yes");
                }
                println!("{}", status.note);
            }
        }
        Cmd::Families => {
            let families = ok_or_msg(c.families().await)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&families)?);
            } else {
                for f in &families {
                    let platforms = if f.platforms.is_empty() {
                        "every platform".to_owned()
                    } else {
                        f.platforms.join(", ")
                    };
                    let here = if f.available {
                        "runs here".to_owned()
                    } else {
                        format!("not here: {}", f.unavailable)
                    };
                    println!(
                        "{:<20} {:<20} {} ({platforms}; {here})",
                        f.kind, f.label, f.origin
                    );
                }
            }
        }
        Cmd::Health { strict } => {
            let report = ok_or_msg(patchbay::report::collect_health(&c).await)?;
            print_health(&report, cli.json)?;
            if strict && !report.ok {
                eyre::bail!("health check has error-level findings");
            }
        }
        Cmd::Nodes => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&g.nodes)?);
                return Ok(());
            }
            let mut nodes = g.nodes.clone();
            nodes.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
            for n in nodes {
                let ins = g
                    .ports
                    .iter()
                    .filter(|p| p.node_id == n.id && p.direction == PortDirection::Input)
                    .count();
                let outs = g
                    .ports
                    .iter()
                    .filter(|p| p.node_id == n.id && p.direction == PortDirection::Output)
                    .count();
                let alias = aliases
                    .get(&n.name)
                    .map(|a| format!(" (alias: {a})"))
                    .unwrap_or_default();
                println!(
                    "[{:>4}] {:<44} {:<22} in:{:<4} out:{:<4}{}",
                    n.id, n.label, n.media_class, ins, outs, alias
                );
                if n.label != n.name {
                    println!("       node.name = {}", n.name);
                }
            }
        }
        Cmd::Ports { node } => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            // An interface's source and sink share one label ("Galaxy
            // 32"): a label that names several nodes lists them all.
            let by_label: Vec<&PwNode> = g
                .nodes
                .iter()
                .filter(|n| n.label.eq_ignore_ascii_case(node.trim()))
                .collect();
            let nodes = if by_label.len() > 1 {
                by_label
            } else {
                vec![find_node(&g, &aliases, &node)?]
            };
            // Inputs before outputs, then by channel number, then name.
            let dir_rank = |d: PortDirection| u8::from(d == PortDirection::Output);
            let order = |p: &&patchbay::proto::PwPort| {
                (
                    dir_rank(p.direction),
                    patchbay::proto::split_port_number(&p.name)
                        .map(|(prefix, n)| (prefix.to_owned(), n)),
                    p.name.clone(),
                )
            };
            let mut out: Vec<serde_json::Value> = Vec::new();
            for n in nodes {
                let mut ports: Vec<_> = g.ports.iter().filter(|p| p.node_id == n.id).collect();
                ports.sort_by_key(order);
                let alias_of = |p: &patchbay::proto::PwPort| {
                    aliases
                        .get(&format!("{}:{}", n.name, p.name))
                        .cloned()
                        .unwrap_or_default()
                };
                if cli.json {
                    // Each port as the engine has it, plus its node and
                    // alias (the user's, else the derived name).
                    for p in ports {
                        let mut v = serde_json::to_value(p).unwrap_or_default();
                        if let Some(obj) = v.as_object_mut() {
                            obj.insert("node".to_owned(), serde_json::Value::from(n.name.clone()));
                            obj.insert("alias".to_owned(), serde_json::Value::from(alias_of(p)));
                        }
                        out.push(v);
                    }
                    continue;
                }
                println!("{} [{}] — {} ports", n.label, n.name, ports.len());
                for p in ports {
                    let alias = alias_of(p);
                    println!(
                        "  [{:>4}] {:<4} {:<28}{}",
                        p.id,
                        if p.direction == PortDirection::Input {
                            "in"
                        } else {
                            "out"
                        },
                        p.name,
                        if alias.is_empty() {
                            String::new()
                        } else {
                            format!("  → {alias}")
                        }
                    );
                }
            }
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&out)?);
            }
        }
        Cmd::Links => {
            let g = ok_or_msg(c.graph().await)?;
            let node = |id: u32| {
                g.nodes
                    .iter()
                    .find(|n| n.id == id)
                    .map_or("?", |n| n.name.as_str())
            };
            let port = |id: u32| {
                g.ports
                    .iter()
                    .find(|p| p.id == id)
                    .map_or("?", |p| p.name.as_str())
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&g.links)?);
                return Ok(());
            }
            for l in &g.links {
                println!(
                    "[{:>4}] {}:{} -> {}:{}{}",
                    l.id,
                    node(l.output_node),
                    port(l.output_port),
                    node(l.input_node),
                    port(l.input_port),
                    if l.active { "" } else { "  (inactive)" }
                );
            }
        }
        Cmd::Connect {
            output,
            input,
            dry_run,
        } => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            let out = find_port(&g, &aliases, &output, PortDirection::Output)?;
            let inp = find_port(&g, &aliases, &input, PortDirection::Input)?;
            let link = link_names(&g, out, inp)?;
            let req = cli_changes::request(
                vec![ChangeOp::Connect { link }],
                format!("connect {output} → {input}"),
            );
            cli_changes::submit(&c, req, dry_run, cli.json).await?;
        }
        Cmd::Disconnect {
            output,
            input,
            dry_run,
        } => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            let out = find_port(&g, &aliases, &output, PortDirection::Output)?;
            let inp = find_port(&g, &aliases, &input, PortDirection::Input)?;
            if !g
                .links
                .iter()
                .any(|l| l.output_port == out && l.input_port == inp)
            {
                eyre::bail!("no link between {output} and {input}");
            }
            let link = link_names(&g, out, inp)?;
            let req = cli_changes::request(
                vec![ChangeOp::Disconnect { link }],
                format!("disconnect {output} → {input}"),
            );
            cli_changes::submit(&c, req, dry_run, cli.json).await?;
        }
        Cmd::Apply(args) => cli_changes::apply(&c, args, cli.json).await?,
        Cmd::History { limit } => cli_changes::history(&c, limit, cli.json).await?,
        Cmd::Undo(args) => cli_changes::undo(&c, args, cli.json).await?,
        Cmd::Connect1to1 {
            output_node,
            input_node,
        } => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            let on = find_node(&g, &aliases, &output_node)?.name.clone();
            let inn = find_node(&g, &aliases, &input_node)?.name.clone();
            let n = ok_or_msg(c.connect_one_to_one(on, inn).await)?;
            println!("created {n} link(s)");
        }
        Cmd::DisconnectNodes {
            output_node,
            input_node,
        } => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            let on = find_node(&g, &aliases, &output_node)?.name.clone();
            let inn = find_node(&g, &aliases, &input_node)?.name.clone();
            let n = ok_or_msg(c.disconnect_nodes(on, inn).await)?;
            println!("removed {n} link(s)");
        }
        Cmd::Preset { cmd } => match cmd {
            PresetCmd::List => {
                let presets = ok_or_msg(c.list_presets().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&presets)?);
                } else {
                    for p in presets {
                        println!("{:<28} {} link(s)", p.name, p.links.len());
                    }
                }
            }
            PresetCmd::Save { name } => {
                let p = ok_or_msg(c.save_preset(name, String::new()).await)?;
                println!("saved '{}' with {} link(s)", p.name, p.links.len());
            }
            PresetCmd::Apply {
                name,
                exclusive,
                dry_run,
            } => {
                let mut req = ok_or_msg(c.preset_changes(name, exclusive).await)?;
                req.origin = cli_changes::origin();
                cli_changes::submit(&c, req, dry_run, cli.json).await?;
            }
            PresetCmd::Delete { name } => {
                ok_or_msg(c.delete_preset(name.clone()).await)?;
                println!("deleted '{name}'");
            }
        },
        Cmd::Alias { cmd } => match cmd {
            AliasCmd::List => {
                let aliases = ok_or_msg(c.aliases().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&aliases)?);
                } else {
                    for a in aliases {
                        println!("{:<52} → {}", a.target, a.alias);
                    }
                }
            }
            AliasCmd::Set {
                target,
                alias,
                dry_run,
            } => {
                let req =
                    cli_changes::request(vec![ChangeOp::SetAlias { target, alias }], String::new());
                cli_changes::submit(&c, req, dry_run, cli.json).await?;
            }
        },
        Cmd::Route { cmd } => match cmd {
            RouteCmd::List => {
                let routes = ok_or_msg(c.routes().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&routes)?);
                } else if routes.is_empty() {
                    println!("(no routes)");
                } else {
                    for r in routes {
                        let fmt = |e: &RouteEndpoint| {
                            if e.node.is_empty() {
                                e.port.clone()
                            } else {
                                format!("{}:{}", e.node, e.port)
                            }
                        };
                        let flag = if r.enabled { "" } else { "  (disabled)" };
                        println!("{:<24} {}  →  {}{}", r.name, fmt(&r.from), fmt(&r.to), flag);
                    }
                }
            }
            RouteCmd::Set {
                name,
                from,
                to,
                disabled,
                dry_run,
            } => {
                let route = NamedRoute {
                    name: name.clone(),
                    from: parse_endpoint(&from),
                    to: parse_endpoint(&to),
                    enabled: !disabled,
                };
                let req = cli_changes::request(
                    vec![ChangeOp::SetRoute { route }],
                    format!("route set '{name}'"),
                );
                cli_changes::submit(&c, req, dry_run, cli.json).await?;
            }
            RouteCmd::Bank {
                name,
                output_node,
                input_node,
                dry_run,
            } => {
                let route = NamedRoute {
                    name: name.clone(),
                    from: RouteEndpoint {
                        node: output_node,
                        port: "*".into(),
                    },
                    to: RouteEndpoint {
                        node: input_node,
                        port: "*".into(),
                    },
                    enabled: true,
                };
                let req = cli_changes::request(
                    vec![ChangeOp::SetRoute { route }],
                    format!("route bank '{name}' (whole-node 1:1)"),
                );
                cli_changes::submit(&c, req, dry_run, cli.json).await?;
            }
            RouteCmd::Remove { name, dry_run } => {
                if !ok_or_msg(c.routes().await)?.iter().any(|r| r.name == name) {
                    eyre::bail!("no route '{name}' (try `patchbay route list`)");
                }
                let req = cli_changes::request(
                    vec![ChangeOp::RemoveRoute { name: name.clone() }],
                    format!("route remove '{name}'"),
                );
                cli_changes::submit(&c, req, dry_run, cli.json).await?;
            }
            RouteCmd::Apply => {
                let n = ok_or_msg(c.apply_routes().await)?;
                println!("applied routes: {n} link(s) created");
            }
        },
        Cmd::Chanmap { node, path } => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            let n = find_node(&g, &aliases, &node)?.name.clone();
            let written = ok_or_msg(c.import_chanmap(n.clone(), path).await)?;
            println!("aliased {written} port(s) on {n} from the ChanMap");
        }
        Cmd::InfernoNames {
            node,
            direction,
            device,
        } => {
            let g = ok_or_msg(c.graph().await)?;
            let aliases = alias_map(ok_or_msg(c.aliases().await)?);
            let n = find_node(&g, &aliases, &node)?.name.clone();
            let written = ok_or_msg(c.import_inferno_names(n.clone(), device, direction).await)?;
            println!("aliased {written} port(s) on {n} from Inferno ARC names");
        }
        Cmd::Quantum { frames } => match frames {
            None => {
                let clock = ok_or_msg(c.clock().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&clock)?);
                } else {
                    println!(
                        "{} Hz, quantum {} (force {}), range {}–{}",
                        clock.rate,
                        clock.quantum,
                        clock.force_quantum,
                        clock.min_quantum,
                        clock.max_quantum
                    );
                }
            }
            Some(f) => {
                let frames = if f == "auto" { 0 } else { f.parse()? };
                let req =
                    cli_changes::request(vec![ChangeOp::ForceQuantum { frames }], String::new());
                cli_changes::submit(&c, req, false, cli.json).await?;
            }
        },
        Cmd::Services { action, unit } => match (action.as_deref(), unit) {
            (None, _) | (Some("status"), None) => {
                let services = ok_or_msg(c.services().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&services)?);
                } else {
                    for s in services {
                        println!(
                            "[{}] {:<28} {}/{}",
                            if !s.present {
                                "?"
                            } else if s.state == "active" {
                                "+"
                            } else {
                                "-"
                            },
                            s.label,
                            s.state,
                            s.sub_state
                        );
                    }
                }
            }
            (Some(verb), Some(unit)) => {
                let action = match verb {
                    "start" => ServiceAction::Start,
                    "stop" => ServiceAction::Stop,
                    "restart" => ServiceAction::Restart,
                    other => eyre::bail!("unknown action '{other}' (start|stop|restart)"),
                };
                ok_or_msg(c.service_action(unit.clone(), action).await)?;
                println!("{verb} {unit}: ok");
            }
            (Some(_), None) => eyre::bail!("usage: services <start|stop|restart> <unit>"),
        },
        Cmd::Clock => Box::pin(cli_rig::clock(&c, cli.json)).await?,
        Cmd::Recovery { cmd } => Box::pin(cli_rig::recovery(&c, cmd, cli.json)).await?,
        Cmd::Dante { cmd } => match cmd {
            DanteCmd::Subscriptions { cmd } => {
                Box::pin(cli_rig::subscriptions(&c, cmd, cli.json)).await?;
            }
            DanteCmd::List => {
                let devices = ok_or_msg(c.dante_network().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&devices)?);
                    return Ok(());
                }
                for d in &devices {
                    println!(
                        "{} @ {}:{} — {} tx / {} rx / {} sub(s){}",
                        d.name,
                        d.ip,
                        d.arc_port,
                        d.tx.len(),
                        d.rx.len(),
                        d.subscriptions.len(),
                        if d.unreachable {
                            "  [ARC unreachable]"
                        } else {
                            ""
                        }
                    );
                    for s in &d.subscriptions {
                        let rx_name =
                            d.rx.iter()
                                .find(|ch| ch.number == s.rx_channel)
                                .map_or("?", |ch| ch.name.as_str());
                        println!(
                            "   rx {:>3} {:<26} <- {}@{}  status={}",
                            s.rx_channel, rx_name, s.tx_channel, s.tx_device, s.status
                        );
                    }
                }
            }
            DanteCmd::Health { strict } => {
                let dante = ok_or_msg(c.dante_status().await)?;
                let network = c.dante_network().await;
                let (devices, scan_error) = match network {
                    Ok(devices) => (devices, None),
                    Err(error) => (Vec::new(), Some(error.to_string())),
                };
                let mut issues = Vec::new();
                patchbay::report::add_dante_issues(
                    &dante,
                    &devices,
                    scan_error.as_deref(),
                    &mut issues,
                );
                print_dante_health(&dante, &devices, scan_error.as_deref(), &issues, cli.json)?;
                if strict && issues.iter().any(|finding| finding.severity == "error") {
                    eyre::bail!("Dante health has error-level findings");
                }
            }
            DanteCmd::Repair {
                start_stack,
                restart_failed,
                apply_config,
                all,
            } => {
                if !(all || start_stack || restart_failed || apply_config) {
                    eyre::bail!(
                        "choose at least one repair action: --start-stack, --restart-failed, --apply-config, or --all"
                    );
                }
                let mut actions = Vec::new();
                let dante = ok_or_msg(c.dante_status().await)?;
                if (all || start_stack) && dante.installed && !dante.active {
                    ok_or_msg(c.set_dante(true).await)?;
                    actions.push("started dante.target".to_owned());
                }
                if all || restart_failed {
                    let services = ok_or_msg(c.services().await)?;
                    for service in services
                        .iter()
                        .filter(|service| service.present && service.state == "failed")
                    {
                        if service.unit == "dante.target" {
                            if !actions
                                .iter()
                                .any(|action| action == "started dante.target")
                            {
                                ok_or_msg(c.set_dante(true).await)?;
                                actions.push("started dante.target".to_owned());
                            }
                        } else {
                            ok_or_msg(
                                c.service_action(service.unit.clone(), ServiceAction::Restart)
                                    .await,
                            )?;
                            actions.push(format!("restarted {}", service.unit));
                        }
                    }
                }
                if all || apply_config {
                    let applied = ok_or_msg(c.apply_dante_config().await)?;
                    actions.push(format!("applied {applied} saved subscription(s)"));
                }
                if cli.json {
                    println!("{}", serde_json::json!({"actions": actions}));
                } else if actions.is_empty() {
                    println!("no Dante repair actions were needed");
                } else {
                    for action in actions {
                        println!("{action}");
                    }
                }
            }
            DanteCmd::Subscribe {
                rx_device,
                rx_channel,
                tx_device,
                tx_channel,
            } => {
                ok_or_msg(
                    c.dante_subscribe(rx_device, rx_channel, tx_device, tx_channel)
                        .await,
                )?;
                println!("subscribed");
            }
            DanteCmd::Unsubscribe {
                rx_device,
                rx_channel,
            } => {
                ok_or_msg(c.dante_unsubscribe(rx_device, rx_channel).await)?;
                println!("unsubscribed");
            }
            DanteCmd::Save => {
                let n = ok_or_msg(c.save_dante_config().await)?;
                println!("saved Dante config: {n} device(s)");
            }
            DanteCmd::Config => {
                let devices = ok_or_msg(c.dante_config().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&devices)?);
                    return Ok(());
                }
                if devices.is_empty() {
                    println!("(no saved Dante config — run `dante save`)");
                }
                for d in &devices {
                    let subs = d
                        .subscriptions
                        .iter()
                        .filter(|s| !s.tx_channel.is_empty())
                        .count();
                    println!(
                        "{} — {} tx / {} rx / {} sub(s)",
                        d.name,
                        d.tx.len(),
                        d.rx.len(),
                        subs
                    );
                    for s in d.subscriptions.iter().filter(|s| !s.tx_channel.is_empty()) {
                        let rx_name =
                            d.rx.iter()
                                .find(|ch| ch.number == s.rx_channel)
                                .map_or("?", |ch| ch.name.as_str());
                        println!(
                            "   rx {:>3} {:<26} <- {}@{}",
                            s.rx_channel, rx_name, s.tx_channel, s.tx_device
                        );
                    }
                }
            }
            DanteCmd::Apply => {
                let n = ok_or_msg(c.apply_dante_config().await)?;
                println!("applied Dante config: {n} subscription(s) (re)set");
            }
        },
        Cmd::Latency { cmd } => match cmd {
            LatencyCmd::List => {
                let rules = ok_or_msg(c.latency_rules().await)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&rules)?);
                } else {
                    for r in rules {
                        println!(
                            "{:<32} {} frames ({})",
                            r.pattern,
                            r.quantum,
                            if r.force { "pin" } else { "request" }
                        );
                    }
                }
            }
            LatencyCmd::Set {
                pattern,
                quantum,
                request,
            } => {
                ok_or_msg(
                    c.set_latency_rule(LatencyRule {
                        pattern: pattern.clone(),
                        quantum,
                        force: !request,
                    })
                    .await,
                )?;
                println!("{pattern} → {quantum} frames (restart the app or WirePlumber to apply)");
            }
            LatencyCmd::Remove { pattern } => {
                ok_or_msg(c.remove_latency_rule(pattern.clone()).await)?;
                println!("removed rule for {pattern}");
            }
        },
    }
    Ok(())
}
