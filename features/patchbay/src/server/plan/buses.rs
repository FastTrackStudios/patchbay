//! Input-bus reconciliation: which bus nodes to create, which slot
//! bindings to wire, which port aliases to show.
//!
//! An input bus is a lingering `support.null-audio-sink` with class
//! `Audio/Source/Virtual`. It outlives patchbay, so on every settle the
//! plan only creates a bus whose node is NOT already live — a restarted
//! patchbay adopts the node it left behind. Slot bindings ride the
//! named-route planner as synthetic routes (never persisted as routes),
//! so they get the same alias-addressed resolution, idempotence and
//! feedback-loop guard.

use crate::proto::{
    INPUT_BUS_MAX_CHANNELS, InputBus, NamedRoute, RouteEndpoint, input_bus_in_port,
    input_bus_node_name, input_bus_out_port,
};

use crate::server::engine::Command;
use crate::server::store::GraphStore;

/// Commands to create every configured bus that isn't already live.
///
/// Pure and idempotent: re-planning against a graph containing these
/// buses returns an empty list.
pub(crate) fn plan(store: &GraphStore, buses: &[InputBus]) -> Vec<Command> {
    buses
        .iter()
        .filter_map(|bus| {
            let node_name = input_bus_node_name(&bus.name);
            if store.nodes.values().any(|n| n.name == node_name) {
                return None;
            }
            Some(Command::CreateInputBus {
                node_name,
                description: bus.name.clone(),
                channels: bus.channels.clamp(1, INPUT_BUS_MAX_CHANNELS),
            })
        })
        .collect()
}

/// The route name a slot binding plans under (shows up in "unresolved").
pub(crate) fn route_name(bus: &str, slot: u32) -> String {
    format!("bus:{bus}:{slot}")
}

/// One synthetic route per bound slot: source → the slot's `input_AUXn`.
pub(crate) fn routes(buses: &[InputBus]) -> Vec<NamedRoute> {
    buses
        .iter()
        .flat_map(|bus| {
            let node = input_bus_node_name(&bus.name);
            bus.slots
                .iter()
                .filter(|s| s.is_bound() && (1..=bus.channels).contains(&s.slot))
                .map(move |s| NamedRoute {
                    name: route_name(&bus.name, s.slot),
                    from: s.source.clone(),
                    to: RouteEndpoint {
                        node: node.clone(),
                        port: input_bus_in_port(s.slot),
                    },
                    enabled: true,
                })
        })
        .collect()
}

/// `"<daw channel> - <name>"`, or empty (clears the alias) for a spare.
pub(crate) fn slot_alias(bus: &InputBus, slot: u32) -> String {
    let name = bus.slot_name(slot).trim();
    if name.is_empty() {
        String::new()
    } else {
        format!(
            "{} - {name}",
            bus.first().saturating_add(slot.saturating_sub(1))
        )
    }
}

/// Every `(target, alias)` the bus wants on its ports — both sides of
/// every slot, empty for spares so stale names are cleared.
pub(crate) fn aliases(bus: &InputBus) -> Vec<(String, String)> {
    let node = input_bus_node_name(&bus.name);
    (1..=bus.channels)
        .flat_map(|slot| {
            let alias = slot_alias(bus, slot);
            [
                (format!("{node}:{}", input_bus_in_port(slot)), alias.clone()),
                (format!("{node}:{}", input_bus_out_port(slot)), alias),
            ]
        })
        .collect()
}

/// Check a bus is well formed on its own and against the others.
///
/// # Errors
/// A human-readable reason when it is not.
pub(crate) fn validate(bus: &InputBus, others: &[InputBus]) -> Result<(), String> {
    if bus.name.trim().is_empty() {
        return Err("bus name is empty".to_owned());
    }
    if !(1..=INPUT_BUS_MAX_CHANNELS).contains(&bus.channels) {
        return Err(format!(
            "channel count {} out of range (1–{INPUT_BUS_MAX_CHANNELS}; PipeWire refuses one \
             null-audio node much past 76)",
            bus.channels
        ));
    }
    for s in &bus.slots {
        if !(1..=bus.channels).contains(&s.slot) {
            return Err(format!("slot {} outside 1–{}", s.slot, bus.channels));
        }
    }
    let mut seen = std::collections::HashSet::new();
    for p in &bus.pairs {
        if p.left == p.right
            || !(1..=bus.channels).contains(&p.left)
            || !(1..=bus.channels).contains(&p.right)
        {
            return Err(format!("bad stereo pair {}/{}", p.left, p.right));
        }
        if !seen.insert(p.left) || !seen.insert(p.right) {
            return Err(format!(
                "slot {} is in more than one stereo pair",
                if seen.contains(&p.left) {
                    p.left
                } else {
                    p.right
                }
            ));
        }
    }
    let node = input_bus_node_name(&bus.name);
    let (first, last) = (
        bus.first(),
        bus.first().saturating_add(bus.channels).saturating_sub(1),
    );
    for o in others.iter().filter(|o| o.name != bus.name) {
        if input_bus_node_name(&o.name) == node {
            return Err(format!("'{}' and '{}' share a node name", bus.name, o.name));
        }
        let (of, ol) = (
            o.first(),
            o.first().saturating_add(o.channels).saturating_sub(1),
        );
        if first <= ol && of <= last {
            return Err(format!(
                "DAW channels {first}–{last} overlap '{}' ({of}–{ol})",
                o.name
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{BusSlot, PortDirection, SlotPair};
    use crate::server::plan::fixtures::{aliases as alias_map, node, port, store_with};
    use crate::server::plan::routes;

    fn bus(name: &str, first: u32) -> InputBus {
        InputBus {
            name: name.to_owned(),
            channels: 64,
            first_channel: first,
            slots: Vec::new(),
            pairs: Vec::new(),
        }
    }

    #[test]
    fn creates_a_bus_that_is_not_live() {
        let store = store_with(&[], &[], &[]);
        assert_eq!(
            plan(&store, &[bus("Studio Inputs", 1)]),
            vec![Command::CreateInputBus {
                node_name: "patchbay.input.studio_inputs".to_owned(),
                description: "Studio Inputs".to_owned(),
                channels: 64,
            }]
        );
    }

    /// A restarted patchbay must adopt the lingering node, not add one.
    #[test]
    fn adopts_a_live_bus() {
        let store = store_with(&[node(9, "patchbay.input.studio_inputs")], &[], &[]);
        assert!(plan(&store, &[bus("Studio Inputs", 1)]).is_empty());
    }

    #[test]
    fn slot_aliases_carry_the_daw_channel_number() {
        let mut b = bus("Studio Processed", 65);
        b.slots.push(BusSlot {
            slot: 1,
            name: "Kick [DSP]".to_owned(),
            ..BusSlot::default()
        });
        let a = aliases(&b);
        assert_eq!(a.len(), 128);
        assert_eq!(
            a[0],
            (
                "patchbay.input.studio_processed:input_AUX0".to_owned(),
                "65 - Kick [DSP]".to_owned()
            )
        );
        assert_eq!(a[1].0, "patchbay.input.studio_processed:capture_AUX0");
        assert_eq!(a[1].1, "65 - Kick [DSP]");
        // Spares clear.
        assert_eq!(a[2].1, "");
    }

    #[test]
    fn validation_rejects_too_many_channels_and_overlap() {
        let mut big = bus("Big", 1);
        big.channels = 65;
        assert!(validate(&big, &[]).is_err());
        assert!(validate(&bus("B", 64), &[bus("A", 1)]).is_err());
        assert!(validate(&bus("B", 65), &[bus("A", 1)]).is_ok());
        let mut paired = bus("P", 1);
        paired.pairs = vec![
            SlotPair { left: 1, right: 2 },
            SlotPair { left: 2, right: 3 },
        ];
        assert!(validate(&paired, &[]).is_err());
    }

    /// A bound slot wires source → its `input_AUXn` (raw name, even
    /// though the bus port carries a pretty alias) and nothing else.
    #[test]
    fn a_bound_slot_links_only_into_its_own_input() {
        let mut b = bus("Studio Inputs", 1);
        b.slots.push(BusSlot {
            slot: 25,
            name: "Guitar 1 DI".to_owned(),
            source: RouteEndpoint {
                node: "Galaxy 32".to_owned(),
                port: "capture_AUX4".to_owned(),
            },
        });
        let mut galaxy = node(1, "alsa_input.pci-0000_6f_00.0.pro-input-0");
        galaxy.label = "Galaxy 32".to_owned();
        let store = store_with(
            &[galaxy, node(2, "patchbay.input.studio_inputs")],
            &[
                port(10, 1, "capture_AUX4", PortDirection::Output),
                port(20, 2, "input_AUX24", PortDirection::Input),
                port(21, 2, "capture_AUX24", PortDirection::Output),
            ],
            &[],
        );
        let names = alias_map(&[(
            "patchbay.input.studio_inputs:input_AUX24",
            "25 - Guitar 1 DI",
        )]);
        let planned = routes::plan(&store, &routes(&[b]), &names);
        assert_eq!(
            planned.commands,
            vec![Command::CreateLink {
                output_node: 1,
                output_port: 10,
                input_node: 2,
                input_port: 20,
            }]
        );
    }
}
