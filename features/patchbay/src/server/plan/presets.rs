//! Preset application — connection memory, à la `RaySession`'s jackpatch.
//!
//! A preset remembers links by stable `(node.name, port.name)` pairs and
//! re-applies them against whatever half of the graph currently exists.
//! Endpoints that aren't present are REPORTED, not fatal.
//!
//! `exclusive` additionally tears down live links the preset doesn't
//! contain. That is the one destructive operation in the whole crate, so
//! it is planned here where it can be tested exhaustively rather than
//! decided inline against a live graph, and every link it removes is
//! journaled with the inverse that puts it back.

use std::collections::HashSet;

use crate::proto::{ApplyReport, ChangeOp, ChangePlan, PresetLink, RoutingPreset, StepStatus};

use crate::server::plan::changes::links_by_names;
use crate::server::store::GraphStore;

/// The ops applying `preset` asks for: a `Connect` for every remembered
/// link and, in `exclusive` mode, a `Disconnect` for every live link the
/// preset does not name.
///
/// The change planner decides what each one does (a link already there
/// is unchanged, one whose endpoints are absent is skipped), so a dry
/// run and an apply read the same plan. Plan it with `Missing::Skip`:
/// absent endpoints are reported, not fatal.
pub(crate) fn ops(store: &GraphStore, preset: &RoutingPreset, exclusive: bool) -> Vec<ChangeOp> {
    let connects = preset
        .links
        .iter()
        .map(|link| ChangeOp::Connect { link: link.clone() });
    let mut extras: Vec<PresetLink> = if exclusive {
        let wanted: HashSet<&PresetLink> = preset.links.iter().collect();
        links_by_names(store)
            .filter(|l| !wanted.contains(l))
            .collect()
    } else {
        Vec::new()
    };
    // Deterministic order so the plan reads the same every time.
    extras.sort_by_key(crate::proto::link_label);
    extras.dedup();
    connects
        .chain(extras.into_iter().map(|link| ChangeOp::Disconnect { link }))
        .collect()
}

/// The preset report of a plan made from [`ops`].
#[must_use]
pub(crate) fn report(plan: &ChangePlan) -> ApplyReport {
    let mut out = ApplyReport::default();
    for step in &plan.steps {
        match (&step.op, step.status) {
            (ChangeOp::Connect { .. }, StepStatus::Change) => {
                out.created = out.created.saturating_add(1);
            }
            (ChangeOp::Connect { .. }, StepStatus::Unchanged) => {
                out.existing = out.existing.saturating_add(1);
            }
            (ChangeOp::Connect { link }, StepStatus::Skipped | StepStatus::Blocked) => {
                out.missing.push(link.clone());
            }
            (ChangeOp::Disconnect { .. }, StepStatus::Change) => {
                out.destroyed = out.destroyed.saturating_add(1);
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::PortDirection;
    use crate::server::plan::changes::{self, Missing, Policy, World};
    use crate::server::plan::fixtures::{insert_link, node, port, store_with};

    fn preset(links: &[PresetLink]) -> RoutingPreset {
        RoutingPreset {
            name: "FOH".to_owned(),
            description: String::new(),
            links: links.to_vec(),
        }
    }

    fn plink(on: &str, op: &str, inn: &str, ip: &str) -> PresetLink {
        PresetLink {
            output_node: on.to_owned(),
            output_port: op.to_owned(),
            input_node: inn.to_owned(),
            input_port: ip.to_owned(),
        }
    }

    fn rig() -> GraphStore {
        store_with(
            &[node(1, "REAPER"), node(2, "Inferno sink")],
            &[
                port(10, 1, "out1", PortDirection::Output),
                port(11, 1, "out2", PortDirection::Output),
                port(20, 2, "playback_1", PortDirection::Input),
                port(21, 2, "playback_2", PortDirection::Input),
            ],
            &[],
        )
    }

    /// Plan a preset the way the service does.
    fn plan(store: &GraphStore, p: &RoutingPreset, exclusive: bool) -> ChangePlan {
        changes::plan(
            &mut World::default().with_graph(store),
            &ops(store, p, exclusive),
            Policy {
                allow_disruptive: false,
                missing: Missing::Skip,
            },
        )
    }

    fn changes_of(plan: &ChangePlan) -> Vec<ChangeOp> {
        plan.with(StepStatus::Change)
            .map(|s| s.op.clone())
            .collect()
    }

    #[test]
    fn creates_links_whose_endpoints_are_live() {
        let link = plink("REAPER", "out1", "Inferno sink", "playback_1");
        let out = plan(&rig(), &preset(std::slice::from_ref(&link)), false);
        let r = report(&out);
        assert_eq!(r.created, 1);
        assert_eq!(r.existing, 0);
        assert!(r.missing.is_empty());
        assert_eq!(changes_of(&out), vec![ChangeOp::Connect { link }]);
    }

    #[test]
    fn an_absent_endpoint_is_reported_not_fatal() {
        let p = preset(&[
            plink("REAPER", "out1", "Inferno sink", "playback_1"),
            plink("REAPER", "out99", "Inferno sink", "playback_99"),
        ]);
        let out = plan(&rig(), &p, false);
        assert!(!out.is_blocked(), "a preset over half a rig still applies");
        let r = report(&out);
        assert_eq!(r.created, 1, "the live half still applies");
        assert_eq!(r.missing.len(), 1);
        assert_eq!(r.missing[0].output_port, "out99");
    }

    #[test]
    fn an_existing_link_counts_as_existing_and_changes_nothing() {
        let mut store = rig();
        insert_link(&mut store, 50, 10, 20);

        let p = preset(&[plink("REAPER", "out1", "Inferno sink", "playback_1")]);
        let out = plan(&store, &p, false);
        let r = report(&out);
        assert_eq!(r.existing, 1);
        assert_eq!(r.created, 0);
        assert!(changes_of(&out).is_empty());
    }

    /// Exclusive mode is the only destructive path in the crate. It must
    /// destroy exactly the links the preset does NOT name — never the
    /// ones it does — and each removal is put back by its inverse.
    #[test]
    fn exclusive_destroys_only_links_outside_the_preset() {
        let mut store = rig();
        insert_link(&mut store, 50, 10, 20);
        insert_link(&mut store, 51, 11, 21);
        // Preset names only the first link.
        let p = preset(&[plink("REAPER", "out1", "Inferno sink", "playback_1")]);
        let out = plan(&store, &p, true);
        let r = report(&out);

        assert_eq!(r.existing, 1, "the named link is kept");
        assert_eq!(r.destroyed, 1);
        let extra = plink("REAPER", "out2", "Inferno sink", "playback_2");
        assert_eq!(
            changes_of(&out),
            vec![ChangeOp::Disconnect {
                link: extra.clone()
            }],
            "only the unnamed link is torn down"
        );
        assert_eq!(out.inverse(), vec![ChangeOp::Connect { link: extra }]);
    }

    #[test]
    fn non_exclusive_never_destroys_anything() {
        let mut store = rig();
        insert_link(&mut store, 51, 11, 21);

        let p = preset(&[plink("REAPER", "out1", "Inferno sink", "playback_1")]);
        let out = plan(&store, &p, false);
        assert_eq!(report(&out).destroyed, 0);
        assert!(
            out.steps
                .iter()
                .all(|s| !matches!(s.op, ChangeOp::Disconnect { .. }))
        );
    }

    /// Applying an empty preset exclusively clears the graph — that is
    /// the intended "wipe to nothing", and it should be unambiguous.
    #[test]
    fn empty_exclusive_preset_tears_everything_down() {
        let mut store = rig();
        insert_link(&mut store, 50, 10, 20);

        let out = plan(&store, &preset(&[]), true);
        assert_eq!(report(&out).destroyed, 1);
        assert_eq!(
            changes_of(&out),
            vec![ChangeOp::Disconnect {
                link: plink("REAPER", "out1", "Inferno sink", "playback_1")
            }]
        );
    }

    #[test]
    fn is_idempotent_across_a_second_apply() {
        let store = rig();
        let p = preset(&[plink("REAPER", "out1", "Inferno sink", "playback_1")]);
        let first = plan(&store, &p, false);
        assert_eq!(report(&first).created, 1);

        // Apply the plan's effect, then re-plan.
        let mut after = store;
        insert_link(&mut after, 50, 10, 20);

        let second = plan(&after, &p, false);
        assert!(changes_of(&second).is_empty());
        assert_eq!(report(&second).existing, 1);
        assert_eq!(report(&second).created, 0);
    }
}
