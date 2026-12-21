//! The skin of change planning: read the live rig into a [`World`], plan
//! with the pure planner ([`crate::server::plan::changes`]), execute the
//! `Change` steps, journal what was done.
//!
//! Every mutating RPC the journal covers goes through [`commit`]
//! (`PatchbayBackend::commit`): a dry run is the same plan with the
//! execute step left out, so the two can never disagree.

use std::collections::{BTreeSet, HashMap};

use crate::proto::{
    ChangeOp, ChangeOutcome, ChangePlan, ChangeRequest, JournalEntry, PatchbayError, PlanStep,
    PresetLink, StepStatus, UndoRequest, step_line,
};
use crate::server::engine::Command;
use crate::server::journal::NewEntry;
use crate::server::plan::changes::{self as planner, DeviceState, Missing, Policy, World};
use crate::server::store::GraphStore;
use crate::server::telemetry as tel;

use super::{PatchbayBackend, alias_map, apply_named_routes};

/// The origin legacy RPCs (the app's own calls) are journaled under.
pub(super) const RPC_ORIGIN: &str = "rpc";

/// What executing a plan did, plus the first error as a typed value for
/// the single-op RPCs that return it.
pub(super) struct Executed {
    pub outcome: ChangeOutcome,
    pub error: Option<PatchbayError>,
}

/// Who is changing what, for the journal.
struct Recording {
    origin: String,
    label: String,
    undoes: Vec<u64>,
}

impl PatchbayBackend {
    /// Plan `ops` against the rig as it is now. Touches nothing.
    pub(super) async fn plan_ops(&self, ops: &[ChangeOp], policy: Policy) -> ChangePlan {
        let mut world = self.world_for(ops).await;
        planner::plan(&mut world, ops, policy)
    }

    /// Plan `request` and, unless a step is blocked, execute it and
    /// journal it as ONE entry.
    pub(super) async fn commit(&self, request: ChangeRequest, missing: Missing) -> Executed {
        let policy = Policy {
            allow_disruptive: request.allow_disruptive,
            missing,
        };
        let plan = self.plan_ops(&request.ops, policy).await;
        let rec = Recording {
            origin: request.origin,
            label: request.label,
            undoes: Vec::new(),
        };
        self.execute_plan(plan, rec, request.allow_disruptive).await
    }

    /// Commit `ops` on behalf of one of the app's RPCs, turning a refusal
    /// or a failure into the error that RPC returns.
    pub(super) async fn commit_rpc(
        &self,
        ops: Vec<ChangeOp>,
        allow_disruptive: bool,
    ) -> Result<ChangeOutcome, PatchbayError> {
        let done = self
            .commit(
                ChangeRequest {
                    ops,
                    origin: RPC_ORIGIN.to_owned(),
                    allow_disruptive,
                    ..ChangeRequest::default()
                },
                Missing::Block,
            )
            .await;
        if let Some(e) = done.error {
            return Err(e);
        }
        if let Some(step) = done.outcome.plan.with(StepStatus::Blocked).next() {
            return Err(refusal(step));
        }
        Ok(done.outcome)
    }

    /// Record a bus edit made by the bus logic: `prior` is the bus before
    /// it, `after` the bus now (`None` = removed / absent). The planner
    /// decides the step line and the inverse, as for any other change.
    pub(super) fn record_bus_edit(
        &self,
        summary: String,
        prior: Option<crate::proto::InputBus>,
        after: Option<crate::proto::InputBus>,
        name: &str,
    ) {
        let op = after.map_or_else(
            || ChangeOp::RemoveInputBus {
                name: name.to_owned(),
            },
            |bus| ChangeOp::PutInputBus { bus },
        );
        let mut world = World::default();
        if let Some(b) = prior {
            world.buses.insert(b.name.to_lowercase(), b);
        }
        let plan = planner::plan(
            &mut world,
            &[op],
            Policy {
                allow_disruptive: false,
                missing: Missing::Block,
            },
        );
        let changes = plan.with(StepStatus::Change).map(step_line).collect();
        self.record_change(RPC_ORIGIN, summary, changes, plan.inverse());
    }

    /// Revert journal entries: plan their inverses like any request (so
    /// an inverse that no longer applies refuses the undo), then execute
    /// and record the undo as one entry.
    ///
    /// # Errors
    ///
    /// Nothing to undo (see [`crate::server::journal::Ring::select`]).
    pub(super) async fn undo_entries(
        &self,
        request: UndoRequest,
    ) -> Result<ChangeOutcome, PatchbayError> {
        let entries = self
            .inner
            .journal
            .select(request.target)
            .map_err(|e| PatchbayError::device("nothing_to_undo", e))?;
        let ops: Vec<ChangeOp> = entries.iter().flat_map(|e| e.inverse.clone()).collect();
        let policy = Policy {
            allow_disruptive: request.allow_disruptive,
            missing: Missing::Block,
        };
        let plan = self.plan_ops(&ops, policy).await;
        tel::set(tel::CHANGE_DRY_RUN, request.dry_run);
        if request.dry_run {
            return Ok(not_applied(plan));
        }
        let rec = Recording {
            origin: request.origin,
            label: undo_label(&entries),
            undoes: entries.iter().map(|e| e.id).collect(),
        };
        Ok(self
            .execute_plan(plan, rec, request.allow_disruptive)
            .await
            .outcome)
    }

    /// Record a change that was made outside the planner (a bus edit, a
    /// snapshot restore) with its inverse. Returns the entry id.
    pub(super) fn record_change(
        &self,
        origin: &str,
        summary: String,
        changes: Vec<String>,
        inverse: Vec<ChangeOp>,
    ) -> u64 {
        if inverse.is_empty() {
            return 0;
        }
        let id = self.inner.journal.record(NewEntry {
            at: unix_now(),
            origin: origin.to_owned(),
            summary,
            changes,
            inverse,
            undoes: Vec::new(),
        });
        tel::set(
            tel::CHANGE_JOURNAL_ID,
            i64::try_from(id).unwrap_or(i64::MAX),
        );
        id
    }

    /// The newest `limit` journal entries (0 = all), newest first.
    pub(super) fn history_entries(&self, limit: u32) -> Vec<JournalEntry> {
        self.inner
            .journal
            .newest(usize::try_from(limit).unwrap_or(usize::MAX))
    }

    // ── Reading the world ────────────────────────────────────────────

    /// The graph half of the world, under the graph lock (sync, so the
    /// guard can never be held across an await).
    fn graph_world(&self, ops: &[ChangeOp]) -> World {
        let graph = self.inner.store.read();
        World {
            route_links: route_links(self, &graph, ops),
            ..World::default()
        }
        .with_graph(&graph)
    }

    /// Everything `ops` can touch, read now.
    async fn world_for(&self, ops: &[ChangeOp]) -> World {
        let mut world = self.graph_world(ops);
        world.routes = self
            .inner
            .presets
            .routes()
            .into_iter()
            .map(|r| (r.name.clone(), r))
            .collect();
        world.aliases = self
            .inner
            .presets
            .aliases()
            .into_iter()
            .map(|a| (a.target, a.alias))
            .collect();
        world.buses = self
            .inner
            .presets
            .input_buses()
            .into_iter()
            .map(|b| (b.name.to_lowercase(), b))
            .collect();
        if ops
            .iter()
            .any(|op| matches!(op, ChangeOp::ForceQuantum { .. }))
        {
            // pw-metadata shell-out; zeros (= no force) without PipeWire,
            // which is what forcing would leave anyway.
            world.quantum = tokio::task::spawn_blocking(crate::server::clock::clock_info)
                .await
                .ok()
                .map(|c| c.force_quantum);
        }
        for query in device_queries(ops) {
            let state = self.device_state(&query).await;
            let id = state.as_ref().map(|s| s.id.clone()).map_err(String::clone);
            if let Ok(s) = state {
                world.devices.insert(s.id.clone(), s);
            }
            world.device_ids.insert(query, id);
        }
        world
    }

    /// A device as the planner sees it, or why it can't be reached.
    async fn device_state(&self, query: &str) -> Result<DeviceState, String> {
        self.inner
            .devices
            .plan_state(query)
            .await
            .map_err(|e| e.to_string())
    }

    // ── Executing ────────────────────────────────────────────────────

    /// Execute `plan`'s `Change` steps in order, stopping at the first
    /// failure, and journal the ones that succeeded.
    async fn execute_plan(
        &self,
        plan: ChangePlan,
        rec: Recording,
        allow_disruptive: bool,
    ) -> Executed {
        tel::set(tel::CHANGE_ORIGIN, rec.origin.clone());
        tel::set(
            tel::CHANGE_STEPS,
            i64::try_from(plan.steps.len()).unwrap_or(i64::MAX),
        );
        tel::set(
            tel::CHANGE_BLOCKED,
            i64::try_from(plan.count(StepStatus::Blocked)).unwrap_or(i64::MAX),
        );
        if plan.is_blocked() || (plan.count(StepStatus::Change) == 0 && rec.undoes.is_empty()) {
            return Executed {
                outcome: not_applied(plan),
                error: None,
            };
        }
        let (done, error) = self.execute_steps(&plan, allow_disruptive).await;
        let failed = failure_lines(&plan, done.len(), error.as_ref());
        tel::set(
            tel::CHANGE_CHANGED,
            i64::try_from(done.len()).unwrap_or(i64::MAX),
        );
        let entry = self.journal_steps(&plan, &done, rec);
        Executed {
            outcome: ChangeOutcome {
                plan,
                applied: true,
                entry,
                failed,
            },
            error,
        }
    }

    /// Run each `Change` step; the indices of the ones that succeeded,
    /// and the error that stopped the rest.
    async fn execute_steps(
        &self,
        plan: &ChangePlan,
        allow_disruptive: bool,
    ) -> (Vec<usize>, Option<PatchbayError>) {
        let mut done = Vec::new();
        let mut aliases: Vec<(usize, String, String)> = Vec::new();
        for (i, step) in plan.steps.iter().enumerate() {
            if step.status != StepStatus::Change {
                continue;
            }
            // A run of alias edits is ONE config write (a 128-port import
            // would otherwise rewrite the file 128 times).
            if let ChangeOp::SetAlias { target, alias } = &step.op {
                aliases.push((i, target.clone(), alias.clone()));
                continue;
            }
            done.extend(self.flush_aliases(&mut aliases).await);
            if let Err(e) = self.execute_op(&step.op, allow_disruptive).await {
                return (done, Some(e));
            }
            done.push(i);
        }
        done.extend(self.flush_aliases(&mut aliases).await);
        done.sort_unstable();
        (done, None)
    }

    async fn flush_aliases(&self, pending: &mut Vec<(usize, String, String)>) -> Vec<usize> {
        if pending.is_empty() {
            return Vec::new();
        }
        let batch = std::mem::take(pending);
        let indices = batch.iter().map(|(i, _, _)| *i).collect();
        let edits: Vec<(String, String)> = batch.into_iter().map(|(_, t, a)| (t, a)).collect();
        let presets = std::sync::Arc::clone(&self.inner.presets);
        // Config write: off the executor. A join error (a panic in it) is
        // the only failure and leaves nothing to report per alias.
        drop(tokio::task::spawn_blocking(move || presets.set_aliases(edits)).await);
        indices
    }

    /// Do one op.
    async fn execute_op(&self, op: &ChangeOp, allow_disruptive: bool) -> Result<(), PatchbayError> {
        match op.clone() {
            ChangeOp::Connect { link } => self.connect_by_names(&link),
            ChangeOp::Disconnect { link } => self.disconnect_by_names(&link),
            ChangeOp::SetRoute { route } => {
                self.blocking(move |this| this.inner.presets.set_route(route))
                    .await
            }
            ChangeOp::RemoveRoute { name } => {
                self.blocking(move |this| {
                    // Already gone is what was asked for.
                    let _ = this.inner.presets.delete_route(&name);
                })
                .await
            }
            ChangeOp::SetAlias { target, alias } => {
                self.blocking(move |this| this.inner.presets.set_alias(target, alias))
                    .await
            }
            ChangeOp::SetDeviceParam {
                device,
                path,
                value,
            } => self
                .inner
                .devices
                .set_param(&device, &path, &value, allow_disruptive)
                .await
                .map(drop),
            ChangeOp::SetDeviceRoute {
                device,
                output,
                source,
            } => self
                .inner
                .devices
                .set_route(&device, &output, source.as_ref())
                .await
                .map(drop),
            ChangeOp::PutInputBus { bus } => {
                self.bus_op(move |ctx| {
                    crate::server::input_buses::put(ctx, bus)?;
                    // Its bound slots are routes: wire them back up.
                    apply_named_routes(ctx.store, ctx.presets, ctx.naming, ctx.engine);
                    Ok(())
                })
                .await
            }
            ChangeOp::RemoveInputBus { name } => {
                self.bus_op(move |ctx| crate::server::input_buses::remove(ctx, &name))
                    .await
            }
            ChangeOp::ForceQuantum { frames } => {
                self.blocking(move |_| crate::server::clock::force_quantum(frames))
                    .await
            }
        }
    }

    /// Create the link between two named ports (already there = done).
    fn connect_by_names(&self, link: &PresetLink) -> Result<(), PatchbayError> {
        let Some(cmd) = create_command(&self.inner.store.read(), link)? else {
            return Ok(());
        };
        self.inner
            .engine
            .send(cmd)
            .map_err(PatchbayError::EngineUnavailable)
    }

    /// Destroy the link between two named ports (already gone = done).
    fn disconnect_by_names(&self, link: &PresetLink) -> Result<(), PatchbayError> {
        let id = {
            let store = self.inner.store.read();
            store
                .port_by_names(&link.output_node, &link.output_port)
                .zip(store.port_by_names(&link.input_node, &link.input_port))
                .and_then(|(out, inp)| store.link_between(out, inp))
        };
        let Some(id) = id else {
            return Ok(());
        };
        self.inner
            .engine
            .send(Command::DestroyLink { id })
            .map_err(PatchbayError::EngineUnavailable)
    }

    /// Journal the steps at `done` as one entry (none done = no entry,
    /// unless it is an undo, whose entries are marked undone either way).
    fn journal_steps(&self, plan: &ChangePlan, done: &[usize], rec: Recording) -> u64 {
        if done.is_empty() && rec.undoes.is_empty() {
            return 0;
        }
        let steps: Vec<&PlanStep> = done.iter().filter_map(|i| plan.steps.get(*i)).collect();
        let changes: Vec<String> = steps.iter().map(|s| step_line(s)).collect();
        let summary = if rec.label.is_empty() {
            derived_label(&changes)
        } else {
            rec.label
        };
        let id = self.inner.journal.record(NewEntry {
            at: unix_now(),
            origin: if rec.origin.is_empty() {
                RPC_ORIGIN.to_owned()
            } else {
                rec.origin
            },
            summary,
            changes,
            inverse: steps
                .iter()
                .rev()
                .flat_map(|s| s.inverse.iter().cloned())
                .collect(),
            undoes: rec.undoes,
        });
        tel::set(
            tel::CHANGE_JOURNAL_ID,
            i64::try_from(id).unwrap_or(i64::MAX),
        );
        id
    }
}

/// The command that creates `link` in `store`, `None` when it is
/// already there.
///
/// # Errors
///
/// An endpoint is not in the graph.
fn create_command(store: &GraphStore, link: &PresetLink) -> Result<Option<Command>, PatchbayError> {
    let port = |node: &str, port: &str, what: &str| {
        store
            .port_by_names(node, port)
            .ok_or_else(|| PatchbayError::not_found(what, &format!("{node}:{port}")))
    };
    let out = port(&link.output_node, &link.output_port, "output port")?;
    let inp = port(&link.input_node, &link.input_port, "input port")?;
    if store.link_between(out, inp).is_some() {
        return Ok(None);
    }
    let node = |port| store.node_of_port(port).map(|n| n.id);
    let (Some(output_node), Some(input_node)) = (node(out), node(inp)) else {
        return Err(PatchbayError::not_found("port's node", &out));
    };
    Ok(Some(Command::CreateLink {
        output_node,
        output_port: out,
        input_node,
        input_port: inp,
    }))
}

/// The links each enabled `SetRoute` op's route would create now.
fn route_links(
    backend: &PatchbayBackend,
    graph: &GraphStore,
    ops: &[ChangeOp],
) -> HashMap<String, Vec<PresetLink>> {
    let routes: Vec<&crate::proto::NamedRoute> = ops
        .iter()
        .filter_map(|op| match op {
            ChangeOp::SetRoute { route } if route.enabled => Some(route),
            _ => None,
        })
        .collect();
    if routes.is_empty() {
        return HashMap::new();
    }
    let aliases = alias_map(&backend.inner.presets, &backend.inner.naming, graph);
    routes
        .into_iter()
        .map(|route| {
            let planned =
                crate::server::plan::routes::plan(graph, std::slice::from_ref(route), &aliases);
            let links = planned
                .commands
                .iter()
                .filter_map(|cmd| link_of(graph, cmd))
                .collect();
            (route.name.clone(), links)
        })
        .collect()
}

/// A create-link command as names.
fn link_of(graph: &GraphStore, cmd: &Command) -> Option<PresetLink> {
    let Command::CreateLink {
        output_port,
        input_port,
        ..
    } = cmd
    else {
        return None;
    };
    let name = |port: &u32| {
        let p = graph.ports.get(port)?;
        Some((graph.nodes.get(&p.node_id)?.name.clone(), p.name.clone()))
    };
    let (output_node, output_port) = name(output_port)?;
    let (input_node, input_port) = name(input_port)?;
    Some(PresetLink {
        output_node,
        output_port,
        input_node,
        input_port,
    })
}

/// Every device addressing the ops use, once each.
fn device_queries(ops: &[ChangeOp]) -> BTreeSet<String> {
    ops.iter()
        .filter_map(|op| match op {
            ChangeOp::SetDeviceParam { device, .. } | ChangeOp::SetDeviceRoute { device, .. } => {
                Some(device.clone())
            }
            _ => None,
        })
        .collect()
}

/// A plan returned without being executed.
const fn not_applied(plan: ChangePlan) -> ChangeOutcome {
    ChangeOutcome {
        plan,
        applied: false,
        entry: 0,
        failed: Vec::new(),
    }
}

/// The error a single-op RPC returns for a blocked step.
fn refusal(step: &PlanStep) -> PatchbayError {
    let code = if step.reason.starts_with("disruptive") {
        "disruptive_write"
    } else {
        "refused"
    };
    PatchbayError::device(code, step_line(step))
}

/// The outcome's failure lines: the step that failed, and how many
/// changes after it were not attempted.
fn failure_lines(plan: &ChangePlan, done: usize, error: Option<&PatchbayError>) -> Vec<String> {
    let Some(e) = error else {
        return Vec::new();
    };
    let mut changes = plan.with(StepStatus::Change).skip(done);
    let mut out = changes
        .next()
        .map(|s| vec![format!("{}: {e}", step_line(s))])
        .unwrap_or_default();
    let rest = changes.count();
    if rest > 0 {
        out.push(format!("{rest} later change(s) not attempted"));
    }
    out
}

/// `undo #5, #4`.
fn undo_label(entries: &[JournalEntry]) -> String {
    let ids: Vec<String> = entries.iter().map(|e| format!("#{}", e.id)).collect();
    format!("undo {}", ids.join(", "))
}

/// A summary for an entry its caller didn't label.
fn derived_label(changes: &[String]) -> String {
    match changes {
        [] => "no changes".to_owned(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} (+{} more)", rest.len()),
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unlabelled_entry_reads_as_its_first_change() {
        assert_eq!(derived_label(&["a".into()]), "a");
        assert_eq!(
            derived_label(&["a".into(), "b".into(), "c".into()]),
            "a (+2 more)"
        );
    }
}
