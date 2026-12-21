//! Rig scene diffs: saved scene part vs live state → the changes recall
//! would make, each with the write that makes it.
//!
//! Pure like every planner here. The caller reads the live side (clock,
//! config, graph) and hands it in; execution and the recall order live
//! in `service/scenes.rs`. The device part is planned by the device
//! snapshot planner ([`super::devices`]); [`device_changes`] only turns
//! its report into scene lines.
//!
//! Self-contained on purpose: a plan here is `changes` (what a person
//! reads) plus `ops` (what the executor sends, each naming the changes it
//! carries), so a later journal / plan-then-apply layer can take these
//! plans as they are.
//!
//! Idempotent: re-planning against the state a plan's ops produced
//! yields no `Planned` changes.

use std::collections::{BTreeSet, HashSet};

use crate::proto::{
    BusSlot, ClockDefaults, DeviceRestoreReport, DeviceRestoreStatus, InputBus, NamedRoute,
    PresetLink, RigScene, RouteEndpoint, SceneBus, SceneChange, SceneChangeStatus, SceneClock,
    SceneSection, SceneSectionReport, SceneSectionState, SlotPair,
};
use crate::server::engine::Command;
use crate::server::store::GraphStore;

/// One write, and the indices of the changes in [`SectionPlan::changes`]
/// it carries.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PlannedOp<Op> {
    pub op: Op,
    pub changes: Vec<usize>,
}

/// A section's diff: what differs, and how to fix it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SectionPlan<Op> {
    /// Items already equal to live.
    pub unchanged: u32,
    pub changes: Vec<SceneChange>,
    pub ops: Vec<PlannedOp<Op>>,
}

impl<Op> Default for SectionPlan<Op> {
    fn default() -> Self {
        Self {
            unchanged: 0,
            changes: Vec::new(),
            ops: Vec::new(),
        }
    }
}

impl<Op> SectionPlan<Op> {
    const fn same(&mut self) {
        self.unchanged = self.unchanged.saturating_add(1);
    }

    /// Record a change that needs no write (skipped, or reported only).
    fn note(&mut self, change: SceneChange) -> usize {
        self.changes.push(change);
        self.changes.len().saturating_sub(1)
    }

    /// Record a planned change and the op that makes it.
    fn plan(&mut self, change: SceneChange, op: Op) {
        let at = self.note(change);
        self.ops.push(PlannedOp {
            op,
            changes: vec![at],
        });
    }
}

fn change(
    item: impl Into<String>,
    current: impl Into<String>,
    target: impl Into<String>,
    status: SceneChangeStatus,
) -> SceneChange {
    SceneChange {
        item: item.into(),
        current: current.into(),
        target: target.into(),
        status,
        error: String::new(),
    }
}

const NONE: &str = "(none)";

// ── Recall flow ─────────────────────────────────────────────────────

/// The sections a recall walks, in recall order: every section the scene
/// holds, or the ones in `only`.
///
/// # Errors
///
/// The first section in `only` the scene doesn't hold: asking for it is
/// a mistake worth saying, not a silent no-op.
pub(crate) fn selected_sections(
    scene: &RigScene,
    only: &[SceneSection],
) -> Result<Vec<SceneSection>, SceneSection> {
    if let Some(absent) = only.iter().find(|s| !scene.has(**s)) {
        return Err(*absent);
    }
    Ok(scene
        .sections()
        .into_iter()
        .filter(|s| only.is_empty() || only.contains(s))
        .collect())
}

/// Where a section ended up, from its changes and whether it errored as
/// a whole.
#[must_use]
pub(crate) fn section_state(changes: &[SceneChange], errored: bool) -> SceneSectionState {
    let any = |status| changes.iter().any(|c| c.status == status);
    if errored || any(SceneChangeStatus::Failed) {
        SceneSectionState::Failed
    } else if any(SceneChangeStatus::Planned) {
        SceneSectionState::Planned
    } else if any(SceneChangeStatus::Applied) {
        SceneSectionState::Applied
    } else {
        SceneSectionState::Unchanged
    }
}

/// The report line of a section recall never reached.
#[must_use]
pub(crate) const fn not_run(section: SceneSection) -> SceneSectionReport {
    SceneSectionReport {
        section,
        state: SceneSectionState::NotRun,
        unchanged: 0,
        changes: Vec::new(),
        error: String::new(),
        note: String::new(),
    }
}

// ── Clock ───────────────────────────────────────────────────────────

/// A clock write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClockOp {
    /// `clock.force-quantum` (0 = automatic), live.
    ForceQuantum(u32),
    /// Rewrite the clock-defaults drop-in.
    Defaults(ClockDefaults),
}

/// The live clock, as far as a scene cares.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LiveClock {
    pub force_quantum: u32,
    pub defaults: ClockDefaults,
}

fn quantum_text(frames: u32) -> String {
    if frames == 0 {
        "auto".to_owned()
    } else {
        frames.to_string()
    }
}

fn defaults_text(d: ClockDefaults) -> String {
    if d == ClockDefaults::default() {
        return NONE.to_owned();
    }
    format!(
        "quantum {} min {} max {}",
        quantum_text(d.quantum),
        quantum_text(d.min_quantum),
        quantum_text(d.max_quantum)
    )
}

/// Plan the clock part of a scene against the live clock.
pub(crate) fn plan_clock(target: &SceneClock, live: LiveClock) -> SectionPlan<ClockOp> {
    let mut out = SectionPlan::default();
    if target.force_quantum == live.force_quantum {
        out.same();
    } else {
        out.plan(
            change(
                "quantum",
                quantum_text(live.force_quantum),
                quantum_text(target.force_quantum),
                SceneChangeStatus::Planned,
            ),
            ClockOp::ForceQuantum(target.force_quantum),
        );
    }
    match target.defaults {
        None => {}
        Some(d) if d == live.defaults => out.same(),
        Some(d) => out.plan(
            change(
                "clock defaults",
                defaults_text(live.defaults),
                defaults_text(d),
                SceneChangeStatus::Planned,
            ),
            ClockOp::Defaults(d),
        ),
    }
    out
}

// ── Devices ─────────────────────────────────────────────────────────

/// A device snapshot's restore report (or plan) as scene lines, each
/// item prefixed with the device (`galaxy32 mixer/1/strip/3/level`).
pub(crate) fn device_changes(device: &str, report: &DeviceRestoreReport) -> Vec<SceneChange> {
    report
        .items
        .iter()
        .map(|i| SceneChange {
            item: format!("{device} {}", i.path),
            current: i.current.clone(),
            target: i.target.clone(),
            status: match i.status {
                DeviceRestoreStatus::Planned => SceneChangeStatus::Planned,
                DeviceRestoreStatus::Applied => SceneChangeStatus::Applied,
                DeviceRestoreStatus::Failed => SceneChangeStatus::Failed,
                DeviceRestoreStatus::SkippedDisruptive => SceneChangeStatus::SkippedDisruptive,
                DeviceRestoreStatus::SkippedReadOnly => SceneChangeStatus::SkippedReadOnly,
                DeviceRestoreStatus::SkippedMissing => SceneChangeStatus::SkippedMissing,
            },
            error: i.error.clone(),
        })
        .collect()
}

// ── Input buses ─────────────────────────────────────────────────────

fn endpoint_text(e: &RouteEndpoint) -> String {
    match (e.node.trim().is_empty(), e.port.trim().is_empty()) {
        (_, true) => String::new(),
        (true, false) => e.port.clone(),
        (false, false) => format!("{}:{}", e.node, e.port),
    }
}

fn slot_text(slot: Option<&BusSlot>) -> String {
    let Some(s) = slot else {
        return NONE.to_owned();
    };
    let source = endpoint_text(&s.source);
    match (s.name.trim().is_empty(), source.is_empty()) {
        (true, true) => NONE.to_owned(),
        (false, true) => s.name.clone(),
        (true, false) => format!("← {source}"),
        (false, false) => format!("{} ← {source}", s.name),
    }
}

/// A slot record that says nothing (no name, no source) is a spare,
/// the same as no record at all.
fn meaningful(slot: Option<&BusSlot>) -> Option<&BusSlot> {
    slot.filter(|s| !s.name.trim().is_empty() || s.is_bound())
}

fn pairs_text(pairs: &[SlotPair]) -> String {
    if pairs.is_empty() {
        return NONE.to_owned();
    }
    sorted_pairs(pairs)
        .iter()
        .map(|p| format!("{}/{}", p.left, p.right))
        .collect::<Vec<_>>()
        .join(", ")
}

fn sorted_pairs(pairs: &[SlotPair]) -> Vec<SlotPair> {
    let mut v = pairs.to_vec();
    v.sort_by_key(|p| (p.left, p.right));
    v
}

/// The slot-by-slot diff of one bus. Changes are pushed onto `out`;
/// returns their indices.
fn diff_bus(live: &InputBus, target: &SceneBus, out: &mut SectionPlan<InputBus>) -> Vec<usize> {
    let numbers: BTreeSet<u32> = live
        .slots
        .iter()
        .chain(&target.slots)
        .map(|s| s.slot)
        .collect();
    let mut at = Vec::new();
    for n in numbers {
        let now = meaningful(live.slot(n));
        let want = meaningful(target.slots.iter().find(|s| s.slot == n));
        if now == want {
            out.same();
            continue;
        }
        at.push(out.note(change(
            format!("{}/{n}", target.bus),
            slot_text(now),
            slot_text(want),
            SceneChangeStatus::Planned,
        )));
    }
    if sorted_pairs(&live.pairs) == sorted_pairs(&target.pairs) {
        out.same();
    } else {
        at.push(out.note(change(
            format!("{} pairs", target.bus),
            pairs_text(&live.pairs),
            pairs_text(&target.pairs),
            SceneChangeStatus::Planned,
        )));
    }
    at
}

/// Plan the input-bus part of a scene against the configured buses.
///
/// One op per bus that differs: the bus with the scene's slots and pairs
/// (its channels and numbering stay as configured). A scene bus that
/// isn't configured is reported missing — recall doesn't create buses.
pub(crate) fn plan_buses(live: &[InputBus], target: &[SceneBus]) -> SectionPlan<InputBus> {
    let mut out = SectionPlan::default();
    for t in target {
        let Some(bus) = live.iter().find(|b| b.name.eq_ignore_ascii_case(&t.bus)) else {
            out.note(change(
                t.bus.clone(),
                "(no such bus)",
                format!("{} slot(s)", t.slots.len()),
                SceneChangeStatus::SkippedMissing,
            ));
            continue;
        };
        let changes = diff_bus(bus, t, &mut out);
        if changes.is_empty() {
            continue;
        }
        out.ops.push(PlannedOp {
            op: InputBus {
                slots: t.slots.clone(),
                pairs: t.pairs.clone(),
                ..bus.clone()
            },
            changes,
        });
    }
    out
}

// ── Named routes ────────────────────────────────────────────────────

fn route_text(r: &NamedRoute) -> String {
    format!(
        "{} → {}{}",
        endpoint_text(&r.from),
        endpoint_text(&r.to),
        if r.enabled { "" } else { " (disabled)" }
    )
}

/// Plan the named-route part of a scene: upsert every route that is
/// missing or differs. Additive — routes the scene doesn't name are left
/// as they are.
pub(crate) fn plan_routes(live: &[NamedRoute], target: &[NamedRoute]) -> SectionPlan<NamedRoute> {
    let mut out = SectionPlan::default();
    for t in target {
        let now = live.iter().find(|r| r.name == t.name);
        if now == Some(t) {
            out.same();
            continue;
        }
        out.plan(
            change(
                t.name.clone(),
                now.map_or_else(|| NONE.to_owned(), route_text),
                route_text(t),
                SceneChangeStatus::Planned,
            ),
            t.clone(),
        );
    }
    out
}

// ── Links ───────────────────────────────────────────────────────────

fn link_text(l: &PresetLink) -> String {
    format!(
        "{}:{} → {}:{}",
        l.output_node, l.output_port, l.input_node, l.input_port
    )
}

/// Every live link with both endpoints known, by names, sorted by id.
fn live_links(store: &GraphStore) -> Vec<(u32, PresetLink)> {
    let mut v: Vec<(u32, PresetLink)> = store
        .links
        .values()
        .filter_map(|l| {
            Some((
                l.id,
                PresetLink {
                    output_node: store.nodes.get(&l.output_node)?.name.clone(),
                    output_port: store.ports.get(&l.output_port)?.name.clone(),
                    input_node: store.nodes.get(&l.input_node)?.name.clone(),
                    input_port: store.ports.get(&l.input_port)?.name.clone(),
                },
            ))
        })
        .collect();
    v.sort_by_key(|(id, _)| *id);
    v
}

/// How the links part treats links the scene doesn't hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Extras {
    /// Leave them (the scene isn't exclusive).
    Keep,
    /// List them as skipped-disruptive: exclusive, but removal not allowed.
    Report,
    /// Remove them: exclusive and `allow_disruptive`.
    Remove,
}

impl Extras {
    #[must_use]
    pub(crate) const fn new(exclusive: bool, allow_disruptive: bool) -> Self {
        match (exclusive, allow_disruptive) {
            (false, _) => Self::Keep,
            (true, false) => Self::Report,
            (true, true) => Self::Remove,
        }
    }
}

/// Plan the links part of a scene against the live graph: create each
/// link whose endpoints exist (missing endpoints are reported), and per
/// `extras`, remove the live links the scene doesn't hold.
pub(crate) fn plan_links(
    store: &GraphStore,
    links: &[PresetLink],
    extras: Extras,
) -> SectionPlan<Command> {
    let mut out = SectionPlan::default();
    let mut seen = HashSet::new();
    for link in links.iter().filter(|l| seen.insert(*l)) {
        plan_one_link(store, link, &mut out);
    }
    if extras == Extras::Keep {
        return out;
    }
    for (id, named) in live_links(store) {
        if seen.contains(&named) {
            continue;
        }
        let removal = |status| change(link_text(&named), "linked", "unlinked", status);
        if extras == Extras::Remove {
            out.plan(
                removal(SceneChangeStatus::Planned),
                Command::DestroyLink { id },
            );
        } else {
            out.note(removal(SceneChangeStatus::SkippedDisruptive));
        }
    }
    out
}

fn plan_one_link(store: &GraphStore, link: &PresetLink, out: &mut SectionPlan<Command>) {
    let ports = store
        .port_by_names(&link.output_node, &link.output_port)
        .zip(store.port_by_names(&link.input_node, &link.input_port));
    let nodes = ports.and_then(|(o, i)| store.node_of_port(o).zip(store.node_of_port(i)));
    let (Some((output_port, input_port)), Some((on, inn))) = (ports, nodes) else {
        out.note(change(
            link_text(link),
            "(endpoint missing)",
            "linked",
            SceneChangeStatus::SkippedMissing,
        ));
        return;
    };
    if store.link_between(output_port, input_port).is_some() {
        out.same();
        return;
    }
    out.plan(
        change(
            link_text(link),
            "unlinked",
            "linked",
            SceneChangeStatus::Planned,
        ),
        Command::CreateLink {
            output_node: on.id,
            output_port,
            input_node: inn.id,
            input_port,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{DeviceRestoreItem, PortDirection};
    use crate::server::plan::fixtures::{insert_link, node, port, store_with};

    fn planned<Op>(p: &SectionPlan<Op>) -> usize {
        p.changes
            .iter()
            .filter(|c| c.status == SceneChangeStatus::Planned)
            .count()
    }

    // ── recall flow ──

    fn scene_with(links: bool, devices: bool) -> RigScene {
        RigScene {
            name: "s".into(),
            description: String::new(),
            created: 0,
            clock: Some(SceneClock::default()),
            devices: if devices {
                vec![crate::proto::SceneDevice {
                    device: "d".into(),
                    snapshot: "s@d".into(),
                    owned: true,
                }]
            } else {
                Vec::new()
            },
            buses: None,
            routes: Some(Vec::new()),
            links: links.then(crate::proto::SceneLinks::default),
        }
    }

    #[test]
    fn sections_come_in_recall_order_whatever_order_only_names_them() {
        let scene = scene_with(true, true);
        assert_eq!(
            selected_sections(&scene, &[]),
            Ok(vec![
                SceneSection::Clock,
                SceneSection::Devices,
                SceneSection::Routes,
                SceneSection::Links
            ])
        );
        assert_eq!(
            selected_sections(&scene, &[SceneSection::Links, SceneSection::Clock]),
            Ok(vec![SceneSection::Clock, SceneSection::Links])
        );
    }

    #[test]
    fn asking_for_a_section_the_scene_lacks_is_an_error() {
        let scene = scene_with(false, false);
        assert_eq!(
            selected_sections(&scene, &[SceneSection::Clock, SceneSection::Links]),
            Err(SceneSection::Links)
        );
    }

    #[test]
    fn section_state_reads_the_worst_change() {
        let c = |status| change("x", "a", "b", status);
        use SceneChangeStatus as S;
        assert_eq!(section_state(&[], false), SceneSectionState::Unchanged);
        assert_eq!(
            section_state(&[c(S::SkippedDisruptive)], false),
            SceneSectionState::Unchanged
        );
        assert_eq!(
            section_state(&[c(S::Planned), c(S::SkippedMissing)], false),
            SceneSectionState::Planned
        );
        assert_eq!(
            section_state(&[c(S::Applied), c(S::SkippedDisruptive)], false),
            SceneSectionState::Applied
        );
        assert_eq!(
            section_state(&[c(S::Applied), c(S::Failed), c(S::Planned)], false),
            SceneSectionState::Failed
        );
        assert_eq!(section_state(&[], true), SceneSectionState::Failed);
    }

    // ── clock ──

    #[test]
    fn clock_plans_only_what_differs() {
        let live = LiveClock {
            force_quantum: 0,
            defaults: ClockDefaults::default(),
        };
        let target = SceneClock {
            force_quantum: 128,
            defaults: Some(ClockDefaults::default()),
        };
        let p = plan_clock(&target, live);
        assert_eq!(p.unchanged, 1, "defaults already match");
        assert_eq!(p.ops.len(), 1);
        assert_eq!(p.ops[0].op, ClockOp::ForceQuantum(128));
        assert_eq!(p.changes[0].current, "auto");
        assert_eq!(p.changes[0].target, "128");
    }

    #[test]
    fn clock_without_defaults_leaves_the_drop_in_alone() {
        let live = LiveClock {
            force_quantum: 64,
            defaults: ClockDefaults {
                quantum: 1024,
                min_quantum: 32,
                max_quantum: 2048,
            },
        };
        let target = SceneClock {
            force_quantum: 64,
            defaults: None,
        };
        let p = plan_clock(&target, live);
        assert!(p.ops.is_empty());
        assert!(p.changes.is_empty());
    }

    #[test]
    fn clock_defaults_change_is_planned_and_described() {
        let target = SceneClock {
            force_quantum: 0,
            defaults: Some(ClockDefaults {
                quantum: 256,
                min_quantum: 0,
                max_quantum: 0,
            }),
        };
        let p = plan_clock(&target, LiveClock::default());
        assert_eq!(p.ops.len(), 1);
        assert_eq!(p.changes[0].current, "(none)");
        assert_eq!(p.changes[0].target, "quantum 256 min auto max auto");
    }

    // ── devices ──

    #[test]
    fn device_items_keep_their_status_and_name_the_device() {
        let report = DeviceRestoreReport {
            snapshot: "s".into(),
            device: "antelope:galaxy32:1".into(),
            dry_run: true,
            unchanged: 4,
            items: vec![
                DeviceRestoreItem {
                    path: "mixer/1/strip/3/level".into(),
                    current: "-6.0 dB".into(),
                    target: "-12.0 dB".into(),
                    status: DeviceRestoreStatus::Planned,
                    error: String::new(),
                },
                DeviceRestoreItem {
                    path: "preamp/1/phantom".into(),
                    current: "off".into(),
                    target: "on".into(),
                    status: DeviceRestoreStatus::SkippedDisruptive,
                    error: String::new(),
                },
            ],
        };
        let c = device_changes("galaxy32", &report);
        assert_eq!(c[0].item, "galaxy32 mixer/1/strip/3/level");
        assert_eq!(c[0].status, SceneChangeStatus::Planned);
        assert_eq!(c[1].status, SceneChangeStatus::SkippedDisruptive);
    }

    // ── buses ──

    fn slot(n: u32, name: &str, node: &str, port: &str) -> BusSlot {
        BusSlot {
            slot: n,
            name: name.into(),
            source: RouteEndpoint {
                node: node.into(),
                port: port.into(),
            },
        }
    }

    fn bus(slots: Vec<BusSlot>, pairs: Vec<SlotPair>) -> InputBus {
        InputBus {
            name: "Studio Inputs".into(),
            channels: 64,
            first_channel: 1,
            slots,
            pairs,
        }
    }

    #[test]
    fn bus_diff_lists_each_changed_slot_and_replaces_the_bindings() {
        let live = bus(
            vec![
                slot(1, "Kick", "Galaxy 32", "capture_AUX0"),
                slot(3, "Gtr DI", "Galaxy 32", "capture_AUX4"),
            ],
            vec![],
        );
        let target = SceneBus {
            bus: "Studio Inputs".into(),
            slots: vec![
                slot(1, "Kick", "Galaxy 32", "capture_AUX0"),
                slot(3, "Vox", "TF", "capture_2"),
                slot(5, "Spare name", "", ""),
            ],
            pairs: vec![SlotPair { left: 7, right: 8 }],
        };
        let p = plan_buses(&[live], &[target]);
        let items: Vec<&str> = p.changes.iter().map(|c| c.item.as_str()).collect();
        assert_eq!(
            items,
            ["Studio Inputs/3", "Studio Inputs/5", "Studio Inputs pairs"]
        );
        assert_eq!(p.changes[0].current, "Gtr DI ← Galaxy 32:capture_AUX4");
        assert_eq!(p.changes[0].target, "Vox ← TF:capture_2");
        assert_eq!(p.changes[2].target, "7/8");
        assert_eq!(p.ops.len(), 1, "one write per bus");
        assert_eq!(p.ops[0].changes, vec![0, 1, 2]);
        assert_eq!(p.ops[0].op.channels, 64, "the bus shape stays");
        assert_eq!(p.ops[0].op.slots.len(), 3);
    }

    #[test]
    fn empty_slot_records_are_spares_and_never_a_change() {
        let live = bus(vec![slot(2, "", "", "")], vec![]);
        let target = SceneBus {
            bus: "studio inputs".into(),
            slots: vec![],
            pairs: vec![],
        };
        let p = plan_buses(&[live], &[target]);
        assert!(p.ops.is_empty());
        assert_eq!(planned(&p), 0);
    }

    #[test]
    fn bus_missing_from_config_is_reported_not_created() {
        let target = SceneBus {
            bus: "Second Bank".into(),
            slots: vec![slot(1, "Room", "", "")],
            pairs: vec![],
        };
        let p = plan_buses(&[], &[target]);
        assert!(p.ops.is_empty());
        assert_eq!(p.changes[0].status, SceneChangeStatus::SkippedMissing);
    }

    #[test]
    fn bus_plan_is_idempotent() {
        let target = SceneBus {
            bus: "Studio Inputs".into(),
            slots: vec![slot(3, "Vox", "TF", "capture_2")],
            pairs: vec![SlotPair { left: 1, right: 2 }],
        };
        let p = plan_buses(&[bus(vec![], vec![])], std::slice::from_ref(&target));
        let after = p.ops[0].op.clone();
        let again = plan_buses(&[after], &[target]);
        assert!(again.ops.is_empty());
        assert_eq!(planned(&again), 0);
    }

    // ── routes ──

    fn route(name: &str, port: &str, enabled: bool) -> NamedRoute {
        NamedRoute {
            name: name.into(),
            from: RouteEndpoint {
                node: String::new(),
                port: port.into(),
            },
            to: RouteEndpoint {
                node: "REAPER".into(),
                port: "in1".into(),
            },
            enabled,
        }
    }

    #[test]
    fn routes_upsert_missing_and_changed_and_leave_the_rest() {
        let live = vec![
            route("TB", "Engineer TB", true),
            route("Click", "out3", true),
            route("Other", "x", true),
        ];
        let target = vec![
            route("TB", "Engineer TB", false),
            route("Click", "out3", true),
            route("New", "out9", true),
        ];
        let p = plan_routes(&live, &target);
        assert_eq!(p.unchanged, 1);
        let names: Vec<&str> = p.ops.iter().map(|o| o.op.name.as_str()).collect();
        assert_eq!(names, ["TB", "New"]);
        assert_eq!(p.changes[0].target, "Engineer TB → REAPER:in1 (disabled)");
        assert_eq!(p.changes[1].current, "(none)");
    }

    // ── links ──

    fn plink(on: &str, op: &str, inn: &str, ip: &str) -> PresetLink {
        PresetLink {
            output_node: on.into(),
            output_port: op.into(),
            input_node: inn.into(),
            input_port: ip.into(),
        }
    }

    fn rig() -> GraphStore {
        store_with(
            &[node(1, "REAPER"), node(2, "TF")],
            &[
                port(10, 1, "out1", PortDirection::Output),
                port(11, 1, "out2", PortDirection::Output),
                port(20, 2, "in_1", PortDirection::Input),
                port(21, 2, "in_2", PortDirection::Input),
            ],
            &[],
        )
    }

    #[test]
    fn links_create_what_is_missing_and_report_absent_endpoints() {
        let mut store = rig();
        insert_link(&mut store, 50, 10, 20);
        let want = [
            plink("REAPER", "out1", "TF", "in_1"),
            plink("REAPER", "out2", "TF", "in_2"),
            plink("REAPER", "out2", "TF", "in_2"),
            plink("Ghost", "out1", "TF", "in_1"),
        ];
        let p = plan_links(&store, &want, Extras::Keep);
        assert_eq!(p.unchanged, 1);
        assert_eq!(p.ops.len(), 1, "duplicates are planned once");
        assert_eq!(
            p.ops[0].op,
            Command::CreateLink {
                output_node: 1,
                output_port: 11,
                input_node: 2,
                input_port: 21
            }
        );
        assert_eq!(p.changes[1].status, SceneChangeStatus::SkippedMissing);
    }

    #[test]
    fn exclusive_removal_is_disruptive() {
        let mut store = rig();
        insert_link(&mut store, 50, 10, 20);
        insert_link(&mut store, 51, 11, 21);
        let want = [plink("REAPER", "out1", "TF", "in_1")];

        let report = plan_links(&store, &want, Extras::new(true, false));
        assert!(report.ops.is_empty(), "nothing removed without permission");
        assert_eq!(
            report.changes[0].status,
            SceneChangeStatus::SkippedDisruptive
        );
        assert_eq!(report.changes[0].item, "REAPER:out2 → TF:in_2");

        let remove = plan_links(&store, &want, Extras::new(true, true));
        assert_eq!(remove.ops[0].op, Command::DestroyLink { id: 51 });

        let keep = plan_links(&store, &want, Extras::new(false, true));
        assert!(keep.ops.is_empty() && keep.changes.is_empty());
    }

    #[test]
    fn link_plan_is_idempotent() {
        let mut store = rig();
        let want = [plink("REAPER", "out1", "TF", "in_1")];
        assert_eq!(plan_links(&store, &want, Extras::Keep).ops.len(), 1);
        insert_link(&mut store, 60, 10, 20);
        let again = plan_links(&store, &want, Extras::Remove);
        assert!(again.ops.is_empty());
        assert_eq!(again.unchanged, 1);
    }
}
