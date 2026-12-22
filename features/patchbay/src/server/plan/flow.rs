//! Join every router into one signal graph ([`FlowGraph`]).
//!
//! Four things carry audio in the rig, and each knows only its own part:
//! device crosspoints (and what a device does inside, from its family's
//! [`DeviceTopology`]), Dante subscriptions, the driver between an
//! interface and this computer, and the `PipeWire` links. The builder
//! gives every channel one id and adds each part's edges between them.
//!
//! A Dante subscription whose transmitter is gone still gets its edge:
//! from a stand-in point that says what is missing.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::naming::aux_channel;
use crate::proto::{
    DanteDevice, DanteSubscription, DeviceChannel, DevicePortGroup, DeviceView, FlowDevice,
    FlowEdge, FlowEdgeKind, FlowGraph, FlowGroup, FlowPoint, FlowStage, MediaKind, PortDirection,
    PortSide, PwNode, PwPort, SignalSource,
};
use crate::server::store::GraphStore;
use crate::topology::DeviceTopology;

/// The id of this computer in point ids (`host/REAPER:in1`).
const HOST: &str = "host";
const CAPTURE_UNIT: &str = "Into the computer";
const PLAYBACK_UNIT: &str = "Out of the computer";

/// One online device and what is known about it.
#[derive(Debug, Clone)]
pub(crate) struct DeviceFlow {
    pub view: DeviceView,
    pub topology: DeviceTopology,
    /// The ALSA card its host nodes are on; empty = none known.
    pub card: String,
    /// `<GROUP>:<1-based channel>` → name.
    pub names: BTreeMap<String, String>,
}

/// Everything the graph is built from.
pub(crate) struct FlowInput<'a> {
    pub devices: &'a [DeviceFlow],
    pub dante: &'a [DanteDevice],
    pub store: &'a GraphStore,
    /// `node.name:port.name` → the user's name for it.
    pub aliases: &'a HashMap<String, String>,
    pub sources: Vec<SignalSource>,
    pub notes: Vec<String>,
}

/// Where a group goes in the picture.
struct Seat {
    unit: String,
    stage: FlowStage,
    out: bool,
    through: bool,
    offset: u32,
}

/// The graph as it grows, with the lookups that keep ids unique.
#[derive(Default)]
struct Builder {
    graph: FlowGraph,
    points: HashMap<String, u32>,
    groups: HashMap<(u32, String), u32>,
    edges: HashSet<(u32, u32)>,
    /// Points that stay even with nothing connected (someone named them).
    named: HashSet<u32>,
}

fn index(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

impl Builder {
    fn device(&mut self, id: &str, name: &str, note: &str) -> u32 {
        if let Some(at) = self.graph.devices.iter().position(|d| d.id == id) {
            // First met as the source of a missing channel, before its own.
            if let Some(d) = self.graph.devices.get_mut(at)
                && d.note.is_empty()
            {
                note.clone_into(&mut d.note);
            }
            return index(at);
        }
        self.graph.devices.push(FlowDevice {
            id: id.to_owned(),
            name: name.to_owned(),
            note: note.to_owned(),
        });
        index(self.graph.devices.len().saturating_sub(1))
    }

    fn group(&mut self, device: u32, id: &str, name: &str, seat: Seat) -> u32 {
        *self
            .groups
            .entry((device, id.to_owned()))
            .or_insert_with(|| {
                self.graph.groups.push(FlowGroup {
                    device,
                    id: id.to_owned(),
                    name: name.to_owned(),
                    unit: seat.unit,
                    stage: seat.stage,
                    out: seat.out,
                    through: seat.through,
                    offset: seat.offset,
                });
                index(self.graph.groups.len().saturating_sub(1))
            })
    }

    /// The point `id`, made on first sight.
    fn point(&mut self, id: String, group: u32, channel: u32, name: &str) -> u32 {
        if let Some(at) = self.points.get(&id) {
            return *at;
        }
        let at = index(self.graph.points.len());
        self.points.insert(id.clone(), at);
        self.graph.points.push(FlowPoint {
            id,
            group,
            channel,
            name: name.to_owned(),
            carries: String::new(),
            problem: String::new(),
        });
        at
    }

    fn edge(&mut self, from: u32, to: u32, kind: FlowEdgeKind, stopped: String, broken: bool) {
        if from != to && self.edges.insert((from, to)) {
            self.graph.edges.push(FlowEdge {
                from,
                to,
                kind,
                stopped,
                broken,
            });
        }
    }

    fn pass(&mut self, from: u32, to: u32, kind: FlowEdgeKind) {
        self.edge(from, to, kind, String::new(), false);
    }
}

fn device_point_id(device: &str, channel: &DeviceChannel) -> String {
    format!("{device}/{}", channel.label())
}

/// The channel a run of groups gives number `n` (0-based), and how many
/// channels come before each group.
fn nth(groups: &[String], sizes: &HashMap<&str, u16>, n: u32) -> Option<DeviceChannel> {
    let mut left = n;
    for g in groups {
        let size = u32::from(sizes.get(g.as_str()).copied().unwrap_or(0));
        if left < size {
            return Some(DeviceChannel::new(g.clone(), u16::try_from(left).ok()?));
        }
        left = left.saturating_sub(size);
    }
    None
}

/// Channels before `group` in `run`; `None` when it isn't in it.
fn offset_in(run: &[String], sizes: &HashMap<&str, u16>, group: &str) -> Option<u32> {
    let at = run.iter().position(|g| g == group)?;
    Some(
        run.iter()
            .take(at)
            .map(|g| u32::from(sizes.get(g.as_str()).copied().unwrap_or(0)))
            .sum(),
    )
}

fn sizes(view: &DeviceView) -> HashMap<&str, u16> {
    view.inputs
        .iter()
        .chain(&view.outputs)
        .map(|g| (g.id.as_str(), g.channels))
        .collect()
}

/// Where a device's own group sits: in a unit, on the way to or from the
/// computer, else at the device's edge. `out` = signal comes out of it
/// (it is a source of the router).
fn seat(
    group: &DevicePortGroup,
    out: bool,
    topology: &DeviceTopology,
    sizes: &HashMap<&str, u16>,
) -> Seat {
    for (run, unit, stage) in [
        (&topology.capture, CAPTURE_UNIT, FlowStage::Capture),
        (&topology.playback, PLAYBACK_UNIT, FlowStage::Playback),
    ] {
        if let Some(offset) = offset_in(run, sizes, &group.id) {
            return Seat {
                unit: unit.to_owned(),
                stage,
                out,
                through: true,
                offset,
            };
        }
    }
    for unit in &topology.units {
        let run = if out { &unit.outputs } else { &unit.inputs };
        if let Some(offset) = offset_in(run, sizes, &group.id) {
            return Seat {
                unit: unit.name.clone(),
                stage: unit.stage,
                out,
                through: unit.through,
                offset,
            };
        }
    }
    let offset = [&topology.dante_rx, &topology.dante_tx]
        .into_iter()
        .find_map(|run| offset_in(run, sizes, &group.id))
        .unwrap_or(0);
    Seat {
        unit: group.name.clone(),
        stage: if out {
            FlowStage::Input
        } else {
            FlowStage::Output
        },
        out,
        through: false,
        offset,
    }
}

/// A device's channels, crosspoints and inside.
fn add_device(b: &mut Builder, d: &DeviceFlow) {
    let id = d.view.summary.name.as_str();
    let model = d.view.summary.model.as_str();
    let device = b.device(id, if model.is_empty() { id } else { model }, "");
    let sizes = sizes(&d.view);
    let banks = [(&d.view.inputs, true), (&d.view.outputs, false)];
    for (groups, out) in banks {
        for g in groups {
            let at = b.group(device, &g.id, &g.name, seat(g, out, &d.topology, &sizes));
            for ch in 0..g.channels {
                let channel = DeviceChannel::new(g.id.clone(), ch);
                let name = d.names.get(&channel.label()).map_or("", String::as_str);
                let number = u32::from(ch).saturating_add(1);
                let p = b.point(device_point_id(id, &channel), at, number, name);
                if !name.is_empty() {
                    b.named.insert(p);
                }
            }
        }
    }
    let find = |b: &Builder, c: &DeviceChannel| b.points.get(&device_point_id(id, c)).copied();
    for route in &d.view.routes {
        let Some(source) = &route.source else {
            continue;
        };
        if let (Some(from), Some(to)) = (find(b, source), find(b, &route.output)) {
            b.pass(from, to, FlowEdgeKind::Route);
        }
    }
    // A strip nothing is patched to adds nothing to its mix: leaving its
    // hop out keeps "what feeds this mix" to what does.
    let fed: HashSet<u32> = b.graph.edges.iter().map(|e| e.to).collect();
    for hop in &d.topology.hops {
        if let (Some(from), Some(to)) = (find(b, &hop.from), find(b, &hop.to))
            && fed.contains(&from)
        {
            b.edge(from, to, FlowEdgeKind::Internal, hop.stopped.clone(), false);
        }
    }
}

/// `Apollo x16D` and `Apollo-x16D` are the same model.
fn squash(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The device Patchbay controls that is `dante` on the network: same
/// model name, and it has Dante ports.
fn control_of<'a>(devices: &'a [DeviceFlow], dante: &str) -> Option<&'a DeviceFlow> {
    let name = squash(dante);
    devices.iter().find(|d| {
        let model = squash(&d.view.summary.model);
        !model.is_empty()
            && name.ends_with(&model)
            && !(d.topology.dante_rx.is_empty() && d.topology.dante_tx.is_empty())
    })
}

/// Which end of a Dante device a channel is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Tx,
    Rx,
}

/// The point of `dante`'s channel `number` (1-based) at `end`: on the
/// device Patchbay controls when it is one, else on the network device.
fn dante_point(
    b: &mut Builder,
    devices: &[DeviceFlow],
    dante: &DanteDevice,
    end: End,
    number: u32,
) -> Option<u32> {
    if let Some(d) = control_of(devices, &dante.name) {
        let run = match end {
            End::Tx => &d.topology.dante_tx,
            End::Rx => &d.topology.dante_rx,
        };
        let channel = nth(run, &sizes(&d.view), number.checked_sub(1)?)?;
        return b
            .points
            .get(&device_point_id(&d.view.summary.name, &channel))
            .copied();
    }
    let (id, name, channels) = match end {
        End::Tx => ("tx", "Dante sends", &dante.tx),
        End::Rx => ("rx", "Dante receives", &dante.rx),
    };
    let called = channels.iter().find(|c| c.number == number)?.name.clone();
    let device = b.device(
        &dante.name,
        &dante.name,
        "a Dante device: Patchbay sees its network channels, not its own patching",
    );
    let group = b.group(
        device,
        id,
        name,
        Seat {
            unit: name.to_owned(),
            stage: if end == End::Tx {
                FlowStage::Network
            } else {
                FlowStage::Receiver
            },
            out: end == End::Tx,
            through: false,
            offset: 0,
        },
    );
    Some(b.point(
        format!("{}/{id}:{number}", dante.name),
        group,
        number,
        &called,
    ))
}

/// A stand-in for a transmit channel a subscription asks for that isn't
/// there, and why.
fn missing_tx(b: &mut Builder, sub: &DanteSubscription, problem: &str) -> u32 {
    // Its broken connections say what is wrong with it.
    let device = b.device(&sub.tx_device, &sub.tx_device, "");
    let group = b.group(
        device,
        "missing",
        "Missing Dante sends",
        Seat {
            unit: "Missing Dante sends".to_owned(),
            stage: FlowStage::Network,
            out: true,
            through: false,
            offset: 0,
        },
    );
    let id = format!("{}/missing:{}", sub.tx_device, sub.tx_channel);
    let channel = index(
        b.graph
            .points
            .iter()
            .filter(|p| p.group == group && p.id != id)
            .count(),
    )
    .saturating_add(1);
    let at = b.point(id, group, channel, &sub.tx_channel);
    if let Some(p) = b.graph.points.get_mut(at as usize) {
        problem.clone_into(&mut p.problem);
    }
    at
}

/// Where a subscription's audio comes from: a real transmit channel, or
/// a stand-in and the reason nothing arrives.
fn subscription_source(
    b: &mut Builder,
    input: &FlowInput<'_>,
    sub: &DanteSubscription,
) -> (u32, String) {
    let Some(tx) = input
        .dante
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(&sub.tx_device))
    else {
        let why = format!("{} is not on the Dante network", sub.tx_device);
        return (missing_tx(b, sub, &why), why);
    };
    let number = tx.tx.iter().find(|c| c.name == sub.tx_channel);
    if let Some(from) = number.and_then(|c| dante_point(b, input.devices, tx, End::Tx, c.number)) {
        let why = if sub.is_connected() {
            String::new()
        } else {
            format!("Dante has not connected it (status {})", sub.status)
        };
        return (from, why);
    }
    let why = if tx.unreachable {
        format!("{} did not answer", tx.name)
    } else {
        format!("{} has no channel called \"{}\"", tx.name, sub.tx_channel)
    };
    (missing_tx(b, sub, &why), why)
}

fn add_dante(b: &mut Builder, input: &FlowInput<'_>) {
    for rx in input.dante {
        for sub in rx.subscriptions.iter().filter(|s| !s.tx_device.is_empty()) {
            let Some(to) = dante_point(b, input.devices, rx, End::Rx, sub.rx_channel) else {
                continue;
            };
            let (from, why) = subscription_source(b, input, sub);
            let broken = !why.is_empty();
            b.edge(from, to, FlowEdgeKind::Dante, why, broken);
        }
    }
}

/// `capture_AUX3` → `AUX3`.
fn suffix(port: &str) -> &str {
    port.rsplit_once('_').map_or(port, |(_, s)| s)
}

fn is_monitor(port: &PwPort) -> bool {
    port.name.starts_with("monitor")
}

/// Ports of one node on one side, in channel order.
fn ports_of(store: &GraphStore, node: u32, direction: PortDirection) -> Vec<&PwPort> {
    let mut ports: Vec<&PwPort> = store
        .ports
        .values()
        .filter(|p| {
            p.node_id == node && p.direction == direction && p.media_kind == MediaKind::Audio
        })
        .collect();
    ports.sort_by_key(|p| (crate::proto::channel_of_port(&p.name), p.id));
    ports
}

/// The `PipeWire` side: which node is where, and its points.
struct Host<'a> {
    input: &'a FlowInput<'a>,
    linked: HashSet<u32>,
}

impl Host<'_> {
    /// The device `node` is the driver's end of, when Patchbay knows it.
    fn hardware(&self, node: &PwNode) -> Option<&DeviceFlow> {
        self.input.devices.iter().find(|d| {
            !d.card.is_empty()
                && d.card == node.alsa_card
                && !(d.topology.capture.is_empty() && d.topology.playback.is_empty())
        })
    }

    fn point(&self, b: &mut Builder, node: &PwNode, port: &PwPort) -> u32 {
        let out = port.direction == PortDirection::Output;
        let hardware = self
            .hardware(node)
            .filter(|_| !is_monitor(port))
            .zip(PortSide::of_port(&port.name));
        let (device, name, seat) = if let Some((d, side)) = hardware {
            let device = b.device(&d.view.summary.name, &d.view.summary.model, "");
            let (unit, stage) = match side {
                PortSide::Capture => (CAPTURE_UNIT, FlowStage::Capture),
                PortSide::Playback => (PLAYBACK_UNIT, FlowStage::Playback),
            };
            (
                device,
                match side {
                    PortSide::Capture => "computer capture",
                    PortSide::Playback => "computer playback",
                },
                Seat {
                    unit: unit.to_owned(),
                    stage,
                    out,
                    through: true,
                    offset: 0,
                },
            )
        } else {
            let stage = match (node.alsa_card.is_empty(), PortSide::of_port(&port.name)) {
                (false, Some(PortSide::Capture)) => FlowStage::Capture,
                (false, Some(PortSide::Playback)) => FlowStage::Playback,
                _ if !passes_through(node) => FlowStage::Computer,
                _ if node.media_class.contains("Source") => FlowStage::RecordBus,
                _ => FlowStage::PlayBus,
            };
            (
                b.device(HOST, "This computer", ""),
                node.label.as_str(),
                Seat {
                    unit: node.name.clone(),
                    stage,
                    out,
                    through: passes_through(node),
                    offset: 0,
                },
            )
        };
        let side = if out { "out" } else { "in" };
        let group = b.group(device, &format!("{}#{side}", node.name), name, seat);
        let key = format!("{}:{}", node.name, port.name);
        let channel = aux_channel(&port.name).map_or_else(
            || {
                let ports = ports_of(self.input.store, node.id, port.direction);
                index(ports.iter().position(|p| p.id == port.id).unwrap_or(0)).saturating_add(1)
            },
            |aux| aux.saturating_add(1),
        );
        let name = self.input.aliases.get(&key).map_or("", String::as_str);
        b.point(format!("{HOST}/{key}"), group, channel, name)
    }

    /// The driver's edges: device channel `n` is ALSA channel `n`.
    fn add_driver(&self, b: &mut Builder, node: &PwNode) {
        let Some(d) = self.hardware(node) else { return };
        let sizes = sizes(&d.view);
        for direction in [PortDirection::Output, PortDirection::Input] {
            let capture = direction == PortDirection::Output;
            let run = if capture {
                &d.topology.capture
            } else {
                &d.topology.playback
            };
            for port in ports_of(self.input.store, node.id, direction) {
                if is_monitor(port) {
                    continue;
                }
                let Some(channel) = aux_channel(&port.name).and_then(|n| nth(run, &sizes, n))
                else {
                    continue;
                };
                let id = device_point_id(&d.view.summary.name, &channel);
                let Some(at) = b.points.get(&id).copied() else {
                    continue;
                };
                // Only channels in use: an interface has 64 each way.
                let used = b.graph.edges.iter().any(|e| e.to == at || e.from == at);
                if !used && !self.linked.contains(&port.id) {
                    continue;
                }
                let host = self.point(b, node, port);
                if capture {
                    b.pass(at, host, FlowEdgeKind::Host);
                } else {
                    b.pass(host, at, FlowEdgeKind::Host);
                }
            }
        }
    }

    /// Signal through a node: a bus or sink hands what it gets to its
    /// output (or monitor) of the same channel.
    fn add_through(&self, b: &mut Builder, from: &PwNode, to: &PwNode) {
        let ins = ports_of(self.input.store, from.id, PortDirection::Input);
        for out in ports_of(self.input.store, to.id, PortDirection::Output) {
            let Some(inp) = ins.iter().find(|i| suffix(&i.name) == suffix(&out.name)) else {
                continue;
            };
            let out_used = self.linked.contains(&out.id);
            let used = out_used || (!is_monitor(out) && self.linked.contains(&inp.id));
            if used {
                let a = self.point(b, from, inp);
                let z = self.point(b, to, out);
                b.pass(a, z, FlowEdgeKind::Internal);
            }
        }
    }
}

/// Whether a node's outputs are its inputs: Patchbay's buses, virtual
/// devices, and any sink (its monitor). An app's are not.
fn passes_through(node: &PwNode) -> bool {
    node.virtual_sink
        || node.media_class.contains("Virtual")
        || node.media_class.starts_with("Audio/Sink")
}

/// The two halves of a loopback: a sink and the stream that plays it on.
fn is_loopback(from: &PwNode, to: &PwNode) -> bool {
    from.id != to.id
        && !from.group.is_empty()
        && from.group == to.group
        && from.alsa_card.is_empty()
        && to.alsa_card.is_empty()
}

fn add_host(b: &mut Builder, input: &FlowInput<'_>) {
    let host = Host {
        input,
        linked: input
            .store
            .links
            .values()
            .flat_map(|l| [l.output_port, l.input_port])
            .collect(),
    };
    let mut nodes: Vec<&PwNode> = input
        .store
        .nodes
        .values()
        .filter(|n| n.media_kind == MediaKind::Audio)
        .collect();
    nodes.sort_by(|a, z| a.name.cmp(&z.name).then(a.id.cmp(&z.id)));
    let mut links: Vec<_> = input.store.links.values().collect();
    links.sort_by_key(|l| l.id);
    for link in links {
        let end = |port: u32| {
            let port = input
                .store
                .ports
                .get(&port)
                .filter(|p| p.media_kind == MediaKind::Audio)?;
            Some((input.store.nodes.get(&port.node_id)?, port))
        };
        if let (Some((out_node, out)), Some((in_node, inp))) =
            (end(link.output_port), end(link.input_port))
        {
            let from = host.point(b, out_node, out);
            let to = host.point(b, in_node, inp);
            b.pass(from, to, FlowEdgeKind::Link);
        }
    }
    for node in &nodes {
        host.add_driver(b, node);
        if passes_through(node) {
            host.add_through(b, node, node);
        }
        for other in nodes.iter().filter(|o| is_loopback(node, o)) {
            host.add_through(b, node, other);
        }
    }
}

/// Fill in what each unnamed point carries: up the one signal feeding
/// it, to the first point with a name.
fn name_what_is_carried(graph: &mut FlowGraph) {
    let mut feeds: HashMap<u32, Vec<u32>> = HashMap::new();
    for e in &graph.edges {
        feeds.entry(e.to).or_default().push(e.from);
    }
    let carried: Vec<String> = (0..index(graph.points.len()))
        .map(|start| {
            let mut at = start;
            // Bounded: a feedback loop of unnamed channels has no origin.
            for _ in 0..32 {
                let Some([from]) = feeds.get(&at).map(Vec::as_slice) else {
                    return String::new();
                };
                at = *from;
                match graph.point(at) {
                    Some(p) if !p.name.is_empty() => return p.name.clone(),
                    Some(_) => {}
                    None => return String::new(),
                }
            }
            String::new()
        })
        .collect();
    for (p, c) in graph.points.iter_mut().zip(carried) {
        if p.name.is_empty() {
            p.carries = c;
        }
    }
}

/// Drop the channels nothing is connected to, unless someone named them
/// or a source holds them, and the groups that leaves empty.
fn prune(b: Builder) -> FlowGraph {
    let Builder {
        mut graph, named, ..
    } = b;
    let members: HashSet<String> = graph
        .sources
        .iter()
        .flat_map(|s| s.members.iter().map(|m| m.point.to_lowercase()))
        .collect();
    let mut keep = named;
    keep.extend(graph.edges.iter().flat_map(|e| [e.from, e.to]));
    let mut moved: HashMap<u32, u32> = HashMap::new();
    let mut points = Vec::with_capacity(keep.len());
    for (old, p) in (0_u32..).zip(std::mem::take(&mut graph.points)) {
        if keep.contains(&old) || members.contains(&p.id.to_lowercase()) {
            moved.insert(old, index(points.len()));
            points.push(p);
        }
    }
    graph.points = points;
    for e in &mut graph.edges {
        e.from = moved.get(&e.from).copied().unwrap_or(e.from);
        e.to = moved.get(&e.to).copied().unwrap_or(e.to);
    }
    let used: HashSet<u32> = graph.points.iter().map(|p| p.group).collect();
    let mut regrouped: HashMap<u32, u32> = HashMap::new();
    let mut groups = Vec::with_capacity(used.len());
    for (old, g) in (0_u32..).zip(std::mem::take(&mut graph.groups)) {
        if used.contains(&old) {
            regrouped.insert(old, index(groups.len()));
            groups.push(g);
        }
    }
    graph.groups = groups;
    for p in &mut graph.points {
        p.group = regrouped.get(&p.group).copied().unwrap_or(p.group);
    }
    graph
}

/// The whole rig as one graph.
pub(crate) fn build(input: FlowInput<'_>) -> FlowGraph {
    let mut b = Builder::default();
    for d in input.devices {
        add_device(&mut b, d);
    }
    add_dante(&mut b, &input);
    add_host(&mut b, &input);
    b.graph.sources = input.sources;
    b.graph.notes = input.notes;
    let mut graph = prune(b);
    name_what_is_carried(&mut graph);
    graph
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{
        DanteChannel, DeviceCrosspoint, DeviceLinkState, DeviceSummary, Direction, FlowIndex,
        SourceMember, trace,
    };
    use crate::server::plan::fixtures::{link, node, port, store_with};
    use crate::topology::{Hop, Unit};

    fn bank(id: &str, channels: u16) -> DevicePortGroup {
        DevicePortGroup {
            id: id.into(),
            name: id.replace('_', " "),
            channels,
        }
    }

    fn at(label: &str) -> DeviceChannel {
        DeviceChannel::parse_label(label).expect("GROUP:n")
    }

    /// A small Galaxy: two banks of Dante each way, one mixer whose strip
    /// 2 is muted, the DAW pages. `routes` are `(output, source)`.
    fn galaxy(routes: &[(&str, &str)], names: &[(&str, &str)]) -> DeviceFlow {
        let two = |a: &str, b: &str| vec![a.to_owned(), b.to_owned()];
        let hop = |strip: u16, stopped: &str| Hop {
            from: DeviceChannel::new("MIXER_IN0", strip),
            to: DeviceChannel::new("MIXER_OUT0", 0),
            stopped: stopped.into(),
        };
        DeviceFlow {
            view: DeviceView {
                summary: DeviceSummary {
                    id: "antelope:galaxy32:1".into(),
                    name: "galaxy32".into(),
                    kind: "antelope-galaxy32".into(),
                    vendor: "Antelope".into(),
                    model: "Galaxy32".into(),
                    serial: String::new(),
                    firmware: String::new(),
                    transport: String::new(),
                    state: DeviceLinkState::Online,
                    error: String::new(),
                },
                inputs: vec![
                    bank("ADAT_IN0", 8),
                    bank("DANTE_IN0", 32),
                    bank("DANTE_IN1", 32),
                    bank("COM_PLAY0", 32),
                    bank("MIXER_OUT0", 2),
                ],
                outputs: vec![
                    bank("LINE_OUT0", 32),
                    bank("COM_REC0", 32),
                    bank("DANTE_OUT0", 32),
                    bank("DANTE_OUT1", 32),
                    bank("MIXER_IN0", 32),
                ],
                routes: routes
                    .iter()
                    .map(|(output, source)| DeviceCrosspoint {
                        output: at(output),
                        source: Some(at(source)),
                    })
                    .collect(),
                params: Vec::new(),
            },
            topology: DeviceTopology {
                units: vec![Unit {
                    name: "Mix 1".into(),
                    stage: FlowStage::Mix,
                    inputs: vec!["MIXER_IN0".into()],
                    outputs: vec!["MIXER_OUT0".into()],
                    through: false,
                }],
                hops: vec![hop(0, ""), hop(1, "muted"), hop(2, "")],
                dante_rx: two("DANTE_IN0", "DANTE_IN1"),
                dante_tx: two("DANTE_OUT0", "DANTE_OUT1"),
                capture: vec!["COM_REC0".into()],
                playback: vec!["COM_PLAY0".into()],
            },
            card: "Galaxy32".into(),
            names: names
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    fn dante(
        name: &str,
        tx: &[(u32, &str)],
        rx: u32,
        subs: &[(u32, &str, &str, u32)],
    ) -> DanteDevice {
        DanteDevice {
            name: name.into(),
            ip: String::new(),
            arc_port: 4440,
            tx: tx
                .iter()
                .map(|(number, name)| DanteChannel {
                    number: *number,
                    name: (*name).into(),
                })
                .collect(),
            rx: (1..=rx)
                .map(|number| DanteChannel {
                    number,
                    name: format!("rx {number}"),
                })
                .collect(),
            subscriptions: subs
                .iter()
                .map(
                    |(rx_channel, tx_channel, tx_device, status)| DanteSubscription {
                        rx_channel: *rx_channel,
                        tx_channel: (*tx_channel).into(),
                        tx_device: (*tx_device).into(),
                        status: *status,
                    },
                )
                .collect(),
            unreachable: false,
        }
    }

    fn graph(
        devices: &[DeviceFlow],
        dante: &[DanteDevice],
        store: &GraphStore,
        sources: Vec<SignalSource>,
    ) -> FlowGraph {
        build(FlowInput {
            devices,
            dante,
            store,
            aliases: &HashMap::new(),
            sources,
            notes: Vec::new(),
        })
    }

    fn ids(g: &FlowGraph, points: impl IntoIterator<Item = u32>) -> Vec<String> {
        let mut v: Vec<String> = points
            .into_iter()
            .filter_map(|p| g.point(p).map(|p| p.id.clone()))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn a_line_output_is_traced_through_the_mix_and_past_a_mute() {
        let g = graph(
            &[galaxy(
                &[
                    ("LINE_OUT0:1", "MIXER_OUT0:1"),
                    ("MIXER_IN0:1", "ADAT_IN0:1"),
                    ("MIXER_IN0:2", "ADAT_IN0:2"),
                ],
                &[("ADAT_IN0:1", "Evo DI 1")],
            )],
            &[],
            &GraphStore::default(),
            Vec::new(),
        );
        let ix = FlowIndex::new(&g);
        let out = g.index_of("galaxy32/LINE_OUT0:1").expect("the output");
        let t = trace(&g, &ix, &[out], Direction::Up);
        assert_eq!(
            ids(&g, t.live),
            [
                "galaxy32/ADAT_IN0:1",
                "galaxy32/LINE_OUT0:1",
                "galaxy32/MIXER_IN0:1",
                "galaxy32/MIXER_OUT0:1",
            ]
        );
        // Strip 2 is muted; strip 3 has nothing patched to it.
        assert_eq!(
            ids(&g, t.stopped),
            ["galaxy32/ADAT_IN0:2", "galaxy32/MIXER_IN0:2"]
        );
    }

    #[test]
    fn dante_lands_on_the_devices_own_channels() {
        // Dante rx 34 of the Galaxy is DANTE_IN1 channel 2; its tx 33 is
        // DANTE_OUT1 channel 1.
        let net = [
            dante(
                "Galaxy32",
                &[(33, "Out 33")],
                64,
                &[(34, "CH1", "Y000-a-TF-1", 9)],
            ),
            dante(
                "Y000-a-TF-1",
                &[(1, "CH1")],
                32,
                &[(5, "Out 33", "galaxy32", 10)],
            ),
        ];
        let g = graph(
            &[galaxy(&[], &[])],
            &net,
            &GraphStore::default(),
            Vec::new(),
        );
        let mut hops: Vec<(String, String, bool)> = g
            .edges
            .iter()
            .map(|e| {
                (
                    g.points[e.from as usize].id.clone(),
                    g.points[e.to as usize].id.clone(),
                    e.broken,
                )
            })
            .collect();
        hops.sort();
        assert_eq!(
            hops,
            [
                (
                    "Y000-a-TF-1/tx:1".to_owned(),
                    "galaxy32/DANTE_IN1:2".to_owned(),
                    false
                ),
                (
                    "galaxy32/DANTE_OUT1:1".to_owned(),
                    "Y000-a-TF-1/rx:5".to_owned(),
                    false
                ),
            ]
        );
        let rx = g.index_of("galaxy32/DANTE_IN1:2").expect("rx 34");
        assert_eq!(g.number(rx), 34);
        assert_eq!(g.point(rx).expect("rx").carries, "CH1");
    }

    #[test]
    fn a_subscription_to_something_gone_is_a_broken_edge() {
        let net = [
            dante(
                "Galaxy32",
                &[],
                64,
                &[
                    (1, "Out 1", "THEBATTLESHIP", 1),
                    (2, "CH15 DIRECT OUT", "Y000-a-TF-1", 1),
                    (3, "CH3", "Y000-a-TF-1", 1),
                ],
            ),
            dante(
                "Y000-a-TF-1",
                &[(3, "CH3"), (15, "15 - CH15 DIRECT OUT")],
                32,
                &[],
            ),
        ];
        let g = graph(
            &[galaxy(&[], &[])],
            &net,
            &GraphStore::default(),
            Vec::new(),
        );
        let mut why: Vec<&str> = crate::proto::faults(&g)
            .map(|e| e.stopped.as_str())
            .collect();
        why.sort_unstable();
        assert_eq!(
            why,
            [
                "Dante has not connected it (status 1)",
                "THEBATTLESHIP is not on the Dante network",
                "Y000-a-TF-1 has no channel called \"CH15 DIRECT OUT\"",
            ]
        );
    }

    /// The Galaxy's capture node into a Patchbay bus into REAPER.
    fn recording() -> GraphStore {
        let mut card = node(1, "alsa_input.galaxy");
        card.alsa_card = "Galaxy32".into();
        let mut bus = node(2, "patchbay.input.studio_inputs");
        bus.virtual_sink = true;
        bus.media_class = "Audio/Source/Virtual".into();
        store_with(
            &[card, bus, node(3, "REAPER")],
            &[
                port(10, 1, "capture_AUX0", PortDirection::Output),
                port(11, 1, "capture_AUX1", PortDirection::Output),
                port(20, 2, "input_AUX0", PortDirection::Input),
                port(21, 2, "capture_AUX0", PortDirection::Output),
                port(22, 2, "input_AUX1", PortDirection::Input),
                port(23, 2, "capture_AUX1", PortDirection::Output),
                port(30, 3, "in1", PortDirection::Input),
                port(31, 3, "out1", PortDirection::Output),
            ],
            &[link(100, 10, 20), link(101, 21, 30)],
        )
    }

    #[test]
    fn an_input_is_followed_into_the_computer_and_its_app() {
        let source = SignalSource {
            name: "Acoustic guitar".into(),
            color: 0,
            members: vec![
                SourceMember {
                    role: "DI".into(),
                    point: "galaxy32/ADAT_IN0:1".into(),
                },
                SourceMember {
                    role: "Mic L".into(),
                    point: "galaxy32/ADAT_IN0:3".into(),
                },
            ],
        };
        let g = graph(
            &[galaxy(
                &[("COM_REC0:1", "ADAT_IN0:1")],
                &[("ADAT_IN0:1", "Evo DI 1")],
            )],
            &[],
            &recording(),
            vec![source],
        );
        let ix = FlowIndex::new(&g);
        let t = trace(&g, &ix, &g.find("acoustic guitar"), Direction::Down);
        assert_eq!(
            ids(&g, t.live),
            [
                "galaxy32/ADAT_IN0:1",
                "galaxy32/ADAT_IN0:3",
                "galaxy32/COM_REC0:1",
                "host/REAPER:in1",
                "host/alsa_input.galaxy:capture_AUX0",
                "host/patchbay.input.studio_inputs:capture_AUX0",
                "host/patchbay.input.studio_inputs:input_AUX0",
            ]
        );
        let reaper = g.index_of("host/REAPER:in1").expect("in1");
        assert_eq!(g.point(reaper).expect("in1").carries, "Evo DI 1");
        // The driver's port shares the interface's card.
        let port = g
            .index_of("host/alsa_input.galaxy:capture_AUX0")
            .expect("port");
        assert_eq!(g.group_of(port).expect("group").unit, CAPTURE_UNIT);
        assert_eq!(g.device_of(port).expect("device").id, "galaxy32");
    }

    #[test]
    fn unused_channels_are_left_out_and_every_index_still_holds() {
        let g = graph(
            &[galaxy(
                &[("LINE_OUT0:7", "DANTE_IN1:32")],
                &[("ADAT_IN0:8", "Ray")],
            )],
            &[],
            &recording(),
            Vec::new(),
        );
        assert!(g.index_of("galaxy32/ADAT_IN0:8").is_some(), "named");
        assert!(g.index_of("galaxy32/ADAT_IN0:7").is_none(), "idle");
        assert!(g.points.iter().all(|p| (p.group as usize) < g.groups.len()));
        let e = &g.edges[0];
        assert_eq!(g.points[e.from as usize].id, "galaxy32/DANTE_IN1:32");
        assert_eq!(g.points[e.to as usize].id, "galaxy32/LINE_OUT0:7");
    }
}
