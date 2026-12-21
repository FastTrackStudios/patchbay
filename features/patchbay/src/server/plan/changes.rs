//! Change planning: live state + a list of [`ChangeOp`]s → a
//! [`ChangePlan`] saying exactly what each op would do, old → new, and
//! how to put it back.
//!
//! Pure like every planner here. The skin (`server::changes`) reads the
//! live rig once into a [`World`]; [`plan`] walks the ops in order and
//! updates that `World` as each step would, so a batch that connects a
//! link and then disconnects it plans as two changes, not as a change
//! and a no-op. Applying a request is this plan plus executing its
//! `Change` steps, so a dry run and an apply can never disagree.

use std::collections::{HashMap, HashSet};

use crate::proto::{
    ChangeOp, ChangePlan, DeviceChannel, DeviceCrosspoint, DeviceParamKind, DeviceParamValue,
    InputBus, NamedRoute, ParamView, PlanStep, PortDirection, PresetLink, StepStatus, link_label,
    source_label,
};
use crate::server::store::GraphStore;

/// One device as the planner sees it: its canonical id and what it
/// holds now.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct DeviceState {
    /// The id inverses are written with (`vendor:model:serial`).
    pub id: String,
    pub params: Vec<ParamView>,
    pub routes: Vec<DeviceCrosspoint>,
    /// Router source groups, for checking a route's source exists.
    pub input_groups: Vec<String>,
}

/// The part of the rig a request can touch, read once before planning.
#[derive(Debug, Clone, Default)]
pub(crate) struct World {
    /// Live links, by names.
    pub links: HashSet<PresetLink>,
    /// `(node, port)` of every live output port.
    pub outputs: HashSet<(String, String)>,
    /// `(node, port)` of every live input port.
    pub inputs: HashSet<(String, String)>,
    /// Named routes, by name.
    pub routes: HashMap<String, NamedRoute>,
    /// The links each `SetRoute` op's route would create right now, by
    /// route name (computed by the route planner, cycle guard included).
    pub route_links: HashMap<String, Vec<PresetLink>>,
    /// The user's aliases (`target → alias`), not the derived ones.
    pub aliases: HashMap<String, String>,
    /// Input buses, by lower-cased name.
    pub buses: HashMap<String, InputBus>,
    /// The forced quantum (0 = none); `None` when it can't be read.
    pub quantum: Option<u32>,
    /// Each device addressing an op used → its canonical id, or why it
    /// can't be reached.
    pub device_ids: HashMap<String, Result<String, String>>,
    /// Devices by canonical id.
    pub devices: HashMap<String, DeviceState>,
}

impl World {
    /// The graph half of a `World`, from the engine's mirror.
    pub(crate) fn with_graph(mut self, store: &GraphStore) -> Self {
        self.links = links_by_names(store).collect();
        for p in store.ports.values() {
            let Some(node) = store.nodes.get(&p.node_id) else {
                continue;
            };
            let key = (node.name.clone(), p.name.clone());
            match p.direction {
                PortDirection::Output => self.outputs.insert(key),
                PortDirection::Input => self.inputs.insert(key),
            };
        }
        self
    }
}

/// Every live link whose four names resolve.
pub(crate) fn links_by_names(store: &GraphStore) -> impl Iterator<Item = PresetLink> + '_ {
    store.links.values().filter_map(|l| {
        Some(PresetLink {
            output_node: store.nodes.get(&l.output_node)?.name.clone(),
            output_port: store.ports.get(&l.output_port)?.name.clone(),
            input_node: store.nodes.get(&l.input_node)?.name.clone(),
            input_port: store.ports.get(&l.input_port)?.name.clone(),
        })
    })
}

/// What happens to a link whose endpoints are not in the graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Missing {
    /// Reported, the rest applies (a preset over half a rig).
    Skip,
    /// The whole request is refused (a batch, an undo).
    Block,
}

/// How strict a plan is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Policy {
    pub allow_disruptive: bool,
    pub missing: Missing,
}

/// Plan `ops` in order against `world`, updating it as each step would.
pub(crate) fn plan(world: &mut World, ops: &[ChangeOp], policy: Policy) -> ChangePlan {
    let mut steps = Vec::with_capacity(ops.len());
    for op in ops {
        plan_op(world, op, policy, &mut steps);
    }
    ChangePlan { steps }
}

/// One op's steps (a route may bring the links it creates with it).
fn plan_op(world: &mut World, op: &ChangeOp, policy: Policy, out: &mut Vec<PlanStep>) {
    let step = match op {
        ChangeOp::Connect { link } => connect(world, link, policy.missing),
        ChangeOp::Disconnect { link } => disconnect(world, link),
        ChangeOp::SetRoute { route } => {
            // The links first, then the rule: undo then removes the rule
            // before the links, so nothing re-creates them in between.
            for link in world
                .route_links
                .get(&route.name)
                .cloned()
                .unwrap_or_default()
            {
                let mut step = connect(world, &link, Missing::Skip);
                step.summary = format!("{} (route '{}')", step.summary, route.name);
                out.push(step);
            }
            set_route(world, route)
        }
        ChangeOp::RemoveRoute { name } => remove_route(world, name),
        ChangeOp::SetAlias { target, alias } => set_alias(world, target, alias),
        ChangeOp::SetDeviceParam {
            device,
            path,
            value,
        } => set_param(world, device, path, value, policy.allow_disruptive),
        ChangeOp::SetDeviceRoute {
            device,
            output,
            source,
        } => set_device_route(world, device, output, source.as_ref()),
        ChangeOp::PutInputBus { bus } => put_bus(world, bus),
        ChangeOp::RemoveInputBus { name } => remove_bus(world, name),
        ChangeOp::ForceQuantum { frames } => force_quantum(world, *frames),
    };
    out.push(step);
}

/// A step with no value change yet; the planners fill in the rest.
const fn step(op: ChangeOp, summary: String) -> PlanStep {
    PlanStep {
        op,
        status: StepStatus::Unchanged,
        summary,
        before: String::new(),
        after: String::new(),
        reason: String::new(),
        inverse: Vec::new(),
    }
}

/// `step` turned into a change from `before` to `after`, put back by
/// `inverse`.
fn changed(mut s: PlanStep, before: String, after: String, inverse: ChangeOp) -> PlanStep {
    s.status = StepStatus::Change;
    s.before = before;
    s.after = after;
    s.inverse = vec![inverse];
    s
}

fn unchanged(mut s: PlanStep, value: String) -> PlanStep {
    s.before.clone_from(&value);
    s.after = value;
    s
}

fn refused(mut s: PlanStep, status: StepStatus, reason: impl Into<String>) -> PlanStep {
    s.status = status;
    s.reason = reason.into();
    s
}

// ── Graph ───────────────────────────────────────────────────────────

fn connect(world: &mut World, link: &PresetLink, missing: Missing) -> PlanStep {
    let s = step(
        ChangeOp::Connect { link: link.clone() },
        format!("link {}", link_label(link)),
    );
    if world.links.contains(link) {
        return unchanged(s, "linked".into());
    }
    let out = (link.output_node.clone(), link.output_port.clone());
    let inp = (link.input_node.clone(), link.input_port.clone());
    let absent: Vec<String> = [
        (!world.outputs.contains(&out)).then(|| format!("{}:{}", out.0, out.1)),
        (!world.inputs.contains(&inp)).then(|| format!("{}:{}", inp.0, inp.1)),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !absent.is_empty() {
        let status = match missing {
            Missing::Skip => StepStatus::Skipped,
            Missing::Block => StepStatus::Blocked,
        };
        let s = unchanged(s, "unlinked".into());
        return refused(
            s,
            status,
            format!("not in the graph: {}", absent.join(", ")),
        );
    }
    world.links.insert(link.clone());
    changed(
        s,
        "unlinked".into(),
        "linked".into(),
        ChangeOp::Disconnect { link: link.clone() },
    )
}

fn disconnect(world: &mut World, link: &PresetLink) -> PlanStep {
    let s = step(
        ChangeOp::Disconnect { link: link.clone() },
        format!("unlink {}", link_label(link)),
    );
    if !world.links.remove(link) {
        return unchanged(s, "unlinked".into());
    }
    changed(
        s,
        "linked".into(),
        "unlinked".into(),
        ChangeOp::Connect { link: link.clone() },
    )
}

// ── Config ──────────────────────────────────────────────────────────

fn route_label(r: &NamedRoute) -> String {
    let end = |e: &crate::proto::RouteEndpoint| {
        if e.node.is_empty() {
            e.port.clone()
        } else {
            format!("{}:{}", e.node, e.port)
        }
    };
    let off = if r.enabled { "" } else { " (disabled)" };
    format!("{} → {}{off}", end(&r.from), end(&r.to))
}

fn set_route(world: &mut World, route: &NamedRoute) -> PlanStep {
    let s = step(
        ChangeOp::SetRoute {
            route: route.clone(),
        },
        format!("route '{}'", route.name),
    );
    let prior = world.routes.insert(route.name.clone(), route.clone());
    match prior {
        Some(p) if p == *route => unchanged(s, route_label(route)),
        Some(p) => changed(
            s,
            route_label(&p),
            route_label(route),
            ChangeOp::SetRoute { route: p },
        ),
        None => changed(
            s,
            "(none)".into(),
            route_label(route),
            ChangeOp::RemoveRoute {
                name: route.name.clone(),
            },
        ),
    }
}

fn remove_route(world: &mut World, name: &str) -> PlanStep {
    let s = step(
        ChangeOp::RemoveRoute {
            name: name.to_owned(),
        },
        format!("route '{name}'"),
    );
    match world.routes.remove(name) {
        None => unchanged(s, "(none)".into()),
        Some(p) => changed(
            s,
            route_label(&p),
            "(none)".into(),
            ChangeOp::SetRoute { route: p },
        ),
    }
}

fn shown(alias: &str) -> String {
    if alias.is_empty() {
        "(none)".to_owned()
    } else {
        format!("'{alias}'")
    }
}

fn set_alias(world: &mut World, target: &str, alias: &str) -> PlanStep {
    let s = step(
        ChangeOp::SetAlias {
            target: target.to_owned(),
            alias: alias.to_owned(),
        },
        format!("alias {target}"),
    );
    let prior = world.aliases.get(target).cloned().unwrap_or_default();
    if prior == alias {
        return unchanged(s, shown(alias));
    }
    if alias.is_empty() {
        world.aliases.remove(target);
    } else {
        world.aliases.insert(target.to_owned(), alias.to_owned());
    }
    changed(
        s,
        shown(&prior),
        shown(alias),
        ChangeOp::SetAlias {
            target: target.to_owned(),
            alias: prior,
        },
    )
}

fn bus_label(bus: &InputBus) -> String {
    let bound = bus.slots.iter().filter(|s| s.is_bound()).count();
    format!(
        "{} ch, {} slot(s) named or bound, {bound} bound, {} pair(s)",
        bus.channels,
        bus.slots.len(),
        bus.pairs.len()
    )
}

fn put_bus(world: &mut World, bus: &InputBus) -> PlanStep {
    let s = step(
        ChangeOp::PutInputBus { bus: bus.clone() },
        format!("input bus '{}'", bus.name),
    );
    let prior = world.buses.insert(bus.name.to_lowercase(), bus.clone());
    match prior {
        Some(p) if p == *bus => unchanged(s, bus_label(bus)),
        Some(p) => changed(
            s,
            bus_label(&p),
            bus_label(bus),
            ChangeOp::PutInputBus { bus: p },
        ),
        None => changed(
            s,
            "(none)".into(),
            bus_label(bus),
            ChangeOp::RemoveInputBus {
                name: bus.name.clone(),
            },
        ),
    }
}

fn remove_bus(world: &mut World, name: &str) -> PlanStep {
    let s = step(
        ChangeOp::RemoveInputBus {
            name: name.to_owned(),
        },
        format!("input bus '{name}'"),
    );
    match world.buses.remove(&name.trim().to_lowercase()) {
        None => unchanged(s, "(none)".into()),
        Some(p) => changed(
            s,
            bus_label(&p),
            "(none)".into(),
            ChangeOp::PutInputBus { bus: p },
        ),
    }
}

fn frames_label(frames: u32) -> String {
    if frames == 0 {
        "auto".to_owned()
    } else {
        frames.to_string()
    }
}

fn force_quantum(world: &mut World, frames: u32) -> PlanStep {
    let s = step(
        ChangeOp::ForceQuantum { frames },
        "force-quantum".to_owned(),
    );
    let Some(prior) = world.quantum else {
        return refused(
            s,
            StepStatus::Blocked,
            "the graph clock can't be read (pw-metadata)",
        );
    };
    if prior == frames {
        return unchanged(s, frames_label(frames));
    }
    world.quantum = Some(frames);
    changed(
        s,
        frames_label(prior),
        frames_label(frames),
        ChangeOp::ForceQuantum { frames: prior },
    )
}

// ── Devices ─────────────────────────────────────────────────────────

/// The device an op addresses, or why it can't be planned.
fn device<'w>(world: &'w mut World, query: &str) -> Result<&'w mut DeviceState, String> {
    let id = world
        .device_ids
        .get(query)
        .cloned()
        .unwrap_or_else(|| Err(format!("device '{query}' was not read")))?;
    world
        .devices
        .get_mut(&id)
        .ok_or_else(|| format!("device '{id}' was not read"))
}

fn set_param(
    world: &mut World,
    query: &str,
    path: &str,
    value: &DeviceParamValue,
    allow_disruptive: bool,
) -> PlanStep {
    let s = step(
        ChangeOp::SetDeviceParam {
            device: query.to_owned(),
            path: path.to_owned(),
            value: value.clone(),
        },
        format!("{query} {path}"),
    );
    let dev = match device(world, query) {
        Ok(d) => d,
        Err(why) => return refused(s, StepStatus::Blocked, why),
    };
    let id = dev.id.clone();
    let Some(param) = dev.params.iter_mut().find(|p| p.path == path) else {
        return refused(s, StepStatus::Blocked, format!("{id} has no param {path}"));
    };
    let value = match typed(value, &param.kind) {
        Ok(v) => v,
        Err(why) => return refused(s, StepStatus::Blocked, format!("{path}: {why}")),
    };
    let value = &value;
    let mut s = s;
    s.op = ChangeOp::SetDeviceParam {
        device: query.to_owned(),
        path: path.to_owned(),
        value: value.clone(),
    };
    let before = param.value.display(Some(&param.kind));
    let after = value.display(Some(&param.kind));
    if param.value == *value {
        return unchanged(s, after);
    }
    s.before.clone_from(&before);
    s.after.clone_from(&after);
    if !param.writable {
        return refused(s, StepStatus::Blocked, "read-only");
    }
    if param.disruptive && !allow_disruptive {
        return refused(
            s,
            StepStatus::Blocked,
            "disruptive (interrupts audio): pass --allow-disruptive",
        );
    }
    let prior = std::mem::replace(&mut param.value, value.clone());
    changed(
        s,
        before,
        after,
        ChangeOp::SetDeviceParam {
            device: id,
            path: path.to_owned(),
            value: prior,
        },
    )
}

/// `value` as `kind` takes it: text written the way `device set` takes
/// it (`-6 dB`, `on`) is parsed; a typed value passes as it is.
fn typed(value: &DeviceParamValue, kind: &DeviceParamKind) -> Result<DeviceParamValue, String> {
    match (value, kind) {
        (DeviceParamValue::Text(text), k) if *k != DeviceParamKind::Text => k.parse_value(text),
        (v, _) => Ok(v.clone()),
    }
}

fn set_device_route(
    world: &mut World,
    query: &str,
    output: &DeviceChannel,
    source: Option<&DeviceChannel>,
) -> PlanStep {
    let s = step(
        ChangeOp::SetDeviceRoute {
            device: query.to_owned(),
            output: output.clone(),
            source: source.cloned(),
        },
        format!("{query} route {}", output.label()),
    );
    let dev = match device(world, query) {
        Ok(d) => d,
        Err(why) => return refused(s, StepStatus::Blocked, why),
    };
    let id = dev.id.clone();
    if let Some(src) = source
        && !dev.input_groups.contains(&src.group)
    {
        return refused(
            s,
            StepStatus::Blocked,
            format!("{id} has no input group {}", src.group),
        );
    }
    let Some(cell) = dev.routes.iter_mut().find(|c| c.output == *output) else {
        return refused(
            s,
            StepStatus::Blocked,
            format!("{id} has no router output {}", output.label()),
        );
    };
    let before = source_label(cell.source.as_ref());
    let after = source_label(source);
    if cell.source.as_ref() == source {
        return unchanged(s, after);
    }
    let prior = std::mem::replace(&mut cell.source, source.cloned());
    changed(
        s,
        before,
        after,
        ChangeOp::SetDeviceRoute {
            device: id,
            output: output.clone(),
            source: prior,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::RouteEndpoint;
    use crate::server::plan::fixtures::{insert_link, node, port, store_with};

    const STRICT: Policy = Policy {
        allow_disruptive: false,
        missing: Missing::Block,
    };

    fn plink(on: &str, op: &str, inn: &str, ip: &str) -> PresetLink {
        PresetLink {
            output_node: on.into(),
            output_port: op.into(),
            input_node: inn.into(),
            input_port: ip.into(),
        }
    }

    fn rig() -> World {
        let mut store = store_with(
            &[node(1, "REAPER"), node(2, "TF")],
            &[
                port(10, 1, "out1", PortDirection::Output),
                port(11, 1, "out2", PortDirection::Output),
                port(20, 2, "in1", PortDirection::Input),
                port(21, 2, "in2", PortDirection::Input),
            ],
            &[],
        );
        insert_link(&mut store, 50, 11, 21);
        World::default().with_graph(&store)
    }

    fn galaxy() -> World {
        let param = |path: &str, value: DeviceParamValue, disruptive: bool| ParamView {
            path: path.into(),
            label: path.into(),
            kind: DeviceParamKind::Level {
                min_db: -96.0,
                max_db: 12.0,
            },
            value,
            writable: true,
            disruptive,
        };
        let mut w = World::default();
        w.device_ids
            .insert("galaxy32".into(), Ok("antelope:galaxy32:1".into()));
        w.device_ids
            .insert("tf".into(), Err("device 'tf' is offline".into()));
        w.devices.insert(
            "antelope:galaxy32:1".into(),
            DeviceState {
                id: "antelope:galaxy32:1".into(),
                params: vec![
                    param("mixer/1/level", DeviceParamValue::Level(-12.0), false),
                    param("clock/rate", DeviceParamValue::Level(0.0), true),
                ],
                routes: vec![DeviceCrosspoint {
                    output: DeviceChannel::new("DIGI_OUT0", 0),
                    source: None,
                }],
                input_groups: vec!["AD".into()],
            },
        );
        w
    }

    #[test]
    fn a_connect_then_disconnect_of_the_same_link_plans_as_two_changes() {
        let link = plink("REAPER", "out1", "TF", "in1");
        let plan = plan(
            &mut rig(),
            &[
                ChangeOp::Connect { link: link.clone() },
                ChangeOp::Disconnect { link: link.clone() },
            ],
            STRICT,
        );
        assert_eq!(plan.count(StepStatus::Change), 2);
        assert_eq!(
            plan.inverse(),
            vec![
                ChangeOp::Connect { link: link.clone() },
                ChangeOp::Disconnect { link },
            ]
        );
    }

    #[test]
    fn an_existing_link_is_unchanged_and_an_absent_one_unlinked() {
        let plan = plan(
            &mut rig(),
            &[
                ChangeOp::Connect {
                    link: plink("REAPER", "out2", "TF", "in2"),
                },
                ChangeOp::Disconnect {
                    link: plink("REAPER", "out1", "TF", "in1"),
                },
            ],
            STRICT,
        );
        assert_eq!(plan.count(StepStatus::Unchanged), 2);
        assert!(plan.inverse().is_empty());
    }

    #[test]
    fn a_vanished_endpoint_blocks_a_strict_plan_and_skips_a_lenient_one() {
        let ops = [ChangeOp::Connect {
            link: plink("REAPER", "out9", "TF", "in1"),
        }];
        let strict = plan(&mut rig(), &ops, STRICT);
        assert!(strict.is_blocked());
        assert_eq!(strict.steps[0].reason, "not in the graph: REAPER:out9");

        let lenient = plan(
            &mut rig(),
            &ops,
            Policy {
                missing: Missing::Skip,
                ..STRICT
            },
        );
        assert!(!lenient.is_blocked());
        assert_eq!(lenient.count(StepStatus::Skipped), 1);
    }

    #[test]
    fn a_route_brings_its_links_before_the_rule_and_undoes_them_after() {
        let route = NamedRoute {
            name: "click".into(),
            from: RouteEndpoint {
                node: "REAPER".into(),
                port: "out1".into(),
            },
            to: RouteEndpoint {
                node: "TF".into(),
                port: "in1".into(),
            },
            enabled: true,
        };
        let link = plink("REAPER", "out1", "TF", "in1");
        let mut world = rig();
        world.route_links.insert("click".into(), vec![link.clone()]);
        let plan = plan(&mut world, &[ChangeOp::SetRoute { route }], STRICT);
        assert_eq!(plan.steps.len(), 2);
        assert_eq!(
            plan.steps[0].summary,
            "link REAPER:out1 → TF:in1 (route 'click')"
        );
        assert_eq!(
            plan.inverse(),
            vec![
                ChangeOp::RemoveRoute {
                    name: "click".into()
                },
                ChangeOp::Disconnect { link },
            ],
            "the rule goes first, so nothing re-creates the link"
        );
    }

    #[test]
    fn replacing_a_route_is_put_back_by_the_old_route() {
        let old = NamedRoute {
            name: "r".into(),
            from: RouteEndpoint::default(),
            to: RouteEndpoint::default(),
            enabled: true,
        };
        let new = NamedRoute {
            enabled: false,
            ..old.clone()
        };
        let mut world = World::default();
        world.routes.insert("r".into(), old.clone());
        let p = plan(&mut world, &[ChangeOp::SetRoute { route: new }], STRICT);
        assert_eq!(p.inverse(), vec![ChangeOp::SetRoute { route: old }]);
    }

    #[test]
    fn an_alias_change_is_put_back_by_the_old_alias_and_a_new_one_by_clearing() {
        let mut world = World::default();
        world.aliases.insert("REAPER".into(), "DAW".into());
        let p = plan(
            &mut world,
            &[
                ChangeOp::SetAlias {
                    target: "REAPER".into(),
                    alias: "Reaper".into(),
                },
                ChangeOp::SetAlias {
                    target: "TF".into(),
                    alias: "Console".into(),
                },
            ],
            STRICT,
        );
        assert_eq!(p.steps[0].before, "'DAW'");
        assert_eq!(
            p.inverse(),
            vec![
                ChangeOp::SetAlias {
                    target: "TF".into(),
                    alias: String::new()
                },
                ChangeOp::SetAlias {
                    target: "REAPER".into(),
                    alias: "DAW".into()
                },
            ]
        );
    }

    #[test]
    fn a_param_write_shows_old_to_new_and_is_undone_by_the_old_value_on_the_canonical_id() {
        let p = plan(
            &mut galaxy(),
            &[ChangeOp::SetDeviceParam {
                device: "galaxy32".into(),
                path: "mixer/1/level".into(),
                value: DeviceParamValue::Level(-6.0),
            }],
            STRICT,
        );
        assert_eq!(p.steps[0].status, StepStatus::Change);
        assert_ne!(p.steps[0].before, p.steps[0].after);
        assert_eq!(
            p.inverse(),
            vec![ChangeOp::SetDeviceParam {
                device: "antelope:galaxy32:1".into(),
                path: "mixer/1/level".into(),
                value: DeviceParamValue::Level(-12.0),
            }]
        );
    }

    #[test]
    fn a_text_value_is_read_as_the_params_kind() {
        let p = plan(
            &mut galaxy(),
            &[ChangeOp::SetDeviceParam {
                device: "galaxy32".into(),
                path: "mixer/1/level".into(),
                value: DeviceParamValue::Text("-6 dB".into()),
            }],
            STRICT,
        );
        assert_eq!(p.steps[0].status, StepStatus::Change);
        assert_eq!(
            p.steps[0].op,
            ChangeOp::SetDeviceParam {
                device: "galaxy32".into(),
                path: "mixer/1/level".into(),
                value: DeviceParamValue::Level(-6.0),
            },
            "the executed op carries the typed value"
        );
    }

    #[test]
    fn a_disruptive_write_blocks_without_permission_and_changes_with_it() {
        let op = ChangeOp::SetDeviceParam {
            device: "galaxy32".into(),
            path: "clock/rate".into(),
            value: DeviceParamValue::Level(1.0),
        };
        let refused = plan(&mut galaxy(), std::slice::from_ref(&op), STRICT);
        assert!(refused.is_blocked());
        assert!(refused.steps[0].reason.contains("--allow-disruptive"));

        let allowed = plan(
            &mut galaxy(),
            &[op],
            Policy {
                allow_disruptive: true,
                ..STRICT
            },
        );
        assert_eq!(allowed.count(StepStatus::Change), 1);
    }

    #[test]
    fn an_offline_device_or_unknown_param_blocks() {
        let p = plan(
            &mut galaxy(),
            &[
                ChangeOp::SetDeviceParam {
                    device: "tf".into(),
                    path: "x".into(),
                    value: DeviceParamValue::Toggle(true),
                },
                ChangeOp::SetDeviceParam {
                    device: "galaxy32".into(),
                    path: "nope".into(),
                    value: DeviceParamValue::Toggle(true),
                },
            ],
            STRICT,
        );
        assert_eq!(p.count(StepStatus::Blocked), 2);
        assert_eq!(p.steps[0].reason, "device 'tf' is offline");
    }

    #[test]
    fn a_device_route_is_undone_by_its_old_source_and_checks_the_source_group() {
        let out = DeviceChannel::new("DIGI_OUT0", 0);
        let p = plan(
            &mut galaxy(),
            &[
                ChangeOp::SetDeviceRoute {
                    device: "galaxy32".into(),
                    output: out.clone(),
                    source: Some(DeviceChannel::new("AD", 3)),
                },
                ChangeOp::SetDeviceRoute {
                    device: "galaxy32".into(),
                    output: out.clone(),
                    source: Some(DeviceChannel::new("NOPE", 0)),
                },
            ],
            STRICT,
        );
        assert_eq!(p.steps[0].status, StepStatus::Change);
        assert_eq!(p.steps[1].status, StepStatus::Blocked);
        assert_eq!(
            p.steps[0].inverse,
            vec![ChangeOp::SetDeviceRoute {
                device: "antelope:galaxy32:1".into(),
                output: out,
                source: None,
            }]
        );
    }

    #[test]
    fn force_quantum_is_undone_by_the_previous_force_and_blocks_without_a_clock() {
        let mut world = World {
            quantum: Some(0),
            ..World::default()
        };
        let p = plan(
            &mut world,
            &[ChangeOp::ForceQuantum { frames: 256 }],
            STRICT,
        );
        assert_eq!(p.steps[0].before, "auto");
        assert_eq!(p.inverse(), vec![ChangeOp::ForceQuantum { frames: 0 }]);

        let none = plan(
            &mut World::default(),
            &[ChangeOp::ForceQuantum { frames: 256 }],
            STRICT,
        );
        assert!(none.is_blocked());
    }

    #[test]
    fn a_new_bus_is_undone_by_removing_it_and_a_removed_one_by_putting_it_back() {
        let bus = InputBus {
            name: "Studio Inputs".into(),
            channels: 8,
            first_channel: 1,
            slots: Vec::new(),
            pairs: Vec::new(),
        };
        let mut world = World::default();
        let added = plan(
            &mut world,
            &[ChangeOp::PutInputBus { bus: bus.clone() }],
            STRICT,
        );
        assert_eq!(
            added.inverse(),
            vec![ChangeOp::RemoveInputBus {
                name: "Studio Inputs".into()
            }]
        );
        let removed = plan(
            &mut world,
            &[ChangeOp::RemoveInputBus {
                name: "studio inputs".into(),
            }],
            STRICT,
        );
        assert_eq!(removed.inverse(), vec![ChangeOp::PutInputBus { bus }]);
    }
}
