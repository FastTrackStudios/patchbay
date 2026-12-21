//! Input buses: the service side (config edits, binding, chanmap I/O).
//!
//! The decisions live in [`crate::server::plan::buses`] (pure); this
//! module reads the live graph, edits the persisted config and hands
//! commands to the engine. Every edit re-writes the bus's port aliases
//! in the same persist, so slot names and aliases never disagree.

use std::collections::HashMap;

use parking_lot::RwLock;

use crate::proto::{
    InputBus, PatchbayError, PortDirection, RouteEndpoint, SlotPair, infer_pairs,
    input_bus_in_port, input_bus_node_name, stereo_names,
};
use crate::server::chanmap;
use crate::server::engine::{Command, EngineHandle};
use crate::server::plan::{self, routes::norm_name};
use crate::server::presets::PresetStore;
use crate::server::store::GraphStore;

/// Everything an input-bus operation touches.
pub(crate) struct Ctx<'a> {
    pub store: &'a RwLock<GraphStore>,
    pub presets: &'a PresetStore,
    pub engine: &'a EngineHandle,
    /// Device-derived port names, so routes re-applied after a bus edit
    /// resolve the same aliases the settle pass does.
    pub naming: &'a crate::server::devices::naming::PortNaming,
}

fn bad(msg: impl Into<String>) -> PatchbayError {
    PatchbayError::device("invalid_value", msg)
}

fn find(presets: &PresetStore, name: &str) -> Result<InputBus, PatchbayError> {
    presets
        .input_buses()
        .into_iter()
        .find(|b| b.name.eq_ignore_ascii_case(name.trim()))
        .ok_or_else(|| PatchbayError::not_found("input bus", &name))
}

/// Validate and persist `bus` together with its aliases.
fn save(presets: &PresetStore, mut bus: InputBus) -> Result<InputBus, PatchbayError> {
    bus.slots
        .retain(|s| !s.name.trim().is_empty() || s.is_bound());
    bus.slots.sort_by_key(|s| s.slot);
    bus.pairs.sort_by_key(|p| p.left);
    plan::buses::validate(&bus, &presets.input_buses()).map_err(bad)?;
    let aliases = plan::buses::aliases(&bus);
    presets.put_input_bus(bus.clone(), aliases);
    Ok(bus)
}

fn slot_mut(bus: &mut InputBus, slot: u32) -> Result<&mut crate::proto::BusSlot, PatchbayError> {
    if !(1..=bus.channels).contains(&slot) {
        return Err(bad(format!("slot {slot} outside 1–{}", bus.channels)));
    }
    if !bus.slots.iter().any(|s| s.slot == slot) {
        bus.slots.push(crate::proto::BusSlot {
            slot,
            ..Default::default()
        });
    }
    bus.slots
        .iter_mut()
        .find(|s| s.slot == slot)
        .ok_or_else(|| PatchbayError::Internal(format!("slot {slot} vanished")))
}

fn the_pair(bus: &InputBus, left: u32) -> Result<SlotPair, PatchbayError> {
    bus.pairs
        .iter()
        .copied()
        .find(|p| p.left == left)
        .ok_or_else(|| bad(format!("slot {left} is not the left slot of a stereo pair")))
}

/// Create any configured bus that isn't live. Returns creates sent.
pub(crate) fn ensure(ctx: &Ctx<'_>) -> u32 {
    let commands = plan::buses::plan(&ctx.store.read(), &ctx.presets.input_buses());
    let mut sent = 0_u32;
    for cmd in commands {
        if ctx.engine.send(cmd).is_ok() {
            sent = sent.saturating_add(1);
        }
    }
    sent
}

/// A bus straight from the CLI/UI: validate, persist, create (or adopt).
pub(crate) fn add(ctx: &Ctx<'_>, bus: InputBus) -> Result<InputBus, PatchbayError> {
    if ctx
        .presets
        .input_buses()
        .iter()
        .any(|b| b.name.eq_ignore_ascii_case(bus.name.trim()))
    {
        return Err(bad(format!("input bus '{}' already exists", bus.name)));
    }
    let bus = save(ctx.presets, bus)?;
    ensure(ctx);
    Ok(bus)
}

/// Put `bus`'s config back exactly as given (undo of a bus edit):
/// replace the bus of that name, or add it, then create its node if it
/// isn't live.
pub(crate) fn put(ctx: &Ctx<'_>, bus: InputBus) -> Result<InputBus, PatchbayError> {
    let bus = save(ctx.presets, bus)?;
    ensure(ctx);
    Ok(bus)
}

/// The live node of a bus — only ever one patchbay tagged.
fn live_node(store: &GraphStore, bus: &str) -> Option<u32> {
    let name = input_bus_node_name(bus);
    store
        .nodes
        .values()
        .find(|n| n.name == name && n.virtual_sink)
        .map(|n| n.id)
}

pub(crate) fn remove(ctx: &Ctx<'_>, name: &str) -> Result<(), PatchbayError> {
    let bus = find(ctx.presets, name)?;
    let cleared: Vec<(String, String)> = plan::buses::aliases(&bus)
        .into_iter()
        .map(|(t, _)| (t, String::new()))
        .collect();
    ctx.presets.remove_input_bus(&bus.name, cleared);
    if let Some(id) = live_node(&ctx.store.read(), &bus.name) {
        ctx.engine
            .send(Command::DestroyNode { id })
            .map_err(PatchbayError::EngineUnavailable)?;
    }
    Ok(())
}

pub(crate) fn name_slot(
    ctx: &Ctx<'_>,
    bus: &str,
    slot: u32,
    name: &str,
) -> Result<InputBus, PatchbayError> {
    let mut b = find(ctx.presets, bus)?;
    slot_mut(&mut b, slot)?.name = name.trim().to_owned();
    save(ctx.presets, b)
}

pub(crate) fn set_pair(
    ctx: &Ctx<'_>,
    bus: &str,
    left: u32,
    right: u32,
) -> Result<InputBus, PatchbayError> {
    let mut b = find(ctx.presets, bus)?;
    b.pairs.retain(|p| p.left != left && p.right != left);
    if right != 0 {
        b.pairs.retain(|p| p.left != right && p.right != right);
        b.pairs.push(SlotPair { left, right });
    }
    save(ctx.presets, b)
}

pub(crate) fn name_pair(
    ctx: &Ctx<'_>,
    bus: &str,
    left: u32,
    name: &str,
) -> Result<InputBus, PatchbayError> {
    let mut b = find(ctx.presets, bus)?;
    let pair = the_pair(&b, left)?;
    let (l, r) = if name.trim().is_empty() {
        (String::new(), String::new())
    } else {
        stereo_names(name)
    };
    slot_mut(&mut b, pair.left)?.name = l;
    slot_mut(&mut b, pair.right)?.name = r;
    save(ctx.presets, b)
}

/// Pin a user-given source to something that survives re-enumeration.
///
/// When the node is live, keep its LABEL (`node.nick` / description —
/// "Galaxy 32") if no other live node with that label has the same
/// output port; otherwise its `node.name`. The port becomes its raw
/// `port.name` (`capture_AUX4`), which is fixed by the device profile
/// and unaffected by aliases. A source that isn't live is kept as given.
fn stabilize(
    store: &GraphStore,
    aliases: &HashMap<String, String>,
    source: &RouteEndpoint,
) -> Result<RouteEndpoint, PatchbayError> {
    let Some(port_id) =
        plan::routes::resolve_endpoint(store, aliases, source, PortDirection::Output)
    else {
        if source.node.trim().is_empty() {
            return Err(bad(format!(
                "source '{}' is not a live output port; give it as node:port",
                source.port
            )));
        }
        return Ok(source.clone());
    };
    let port = store
        .ports
        .get(&port_id)
        .ok_or_else(|| PatchbayError::not_found("port", &port_id))?;
    let node = store
        .nodes
        .get(&port.node_id)
        .ok_or_else(|| PatchbayError::not_found("node", &port.node_id))?;
    let label_unique = !node.label.trim().is_empty()
        && store
            .ports
            .values()
            .filter(|p| p.direction == PortDirection::Output && p.name == port.name)
            .filter_map(|p| store.nodes.get(&p.node_id))
            .filter(|n| n.label.eq_ignore_ascii_case(&node.label))
            .count()
            == 1;
    Ok(RouteEndpoint {
        node: if label_unique {
            node.label.clone()
        } else {
            node.name.clone()
        },
        port: port.name.clone(),
    })
}

/// Destroy every link INTO a bus slot's input port. Only ever touches
/// links ending on our own bus node.
fn unlink_slot(ctx: &Ctx<'_>, bus: &str, slot: u32) {
    let ids: Vec<u32> = {
        let s = ctx.store.read();
        let Some(node) = live_node(&s, bus) else {
            return;
        };
        let want = input_bus_in_port(slot);
        let Some(port) = s
            .ports
            .values()
            .find(|p| p.node_id == node && p.name == want)
            .map(|p| p.id)
        else {
            return;
        };
        s.links
            .values()
            .filter(|l| l.input_port == port && l.input_node == node)
            .map(|l| l.id)
            .collect()
    };
    for id in ids {
        let _ = ctx.engine.send(Command::DestroyLink { id });
    }
}

fn bind_into(
    ctx: &Ctx<'_>,
    b: &mut InputBus,
    slot: u32,
    source: &RouteEndpoint,
) -> Result<(), PatchbayError> {
    let stable = if source.port.trim().is_empty() {
        RouteEndpoint::default()
    } else {
        let aliases: HashMap<String, String> = ctx
            .presets
            .aliases()
            .into_iter()
            .map(|a| (a.target, a.alias))
            .collect();
        let stable = stabilize(&ctx.store.read(), &aliases, source)?;
        if norm_name(&stable.node) == norm_name(&input_bus_node_name(&b.name)) {
            return Err(bad("a bus slot can't be fed from its own bus"));
        }
        stable
    };
    let prev = slot_mut(b, slot)?;
    if prev.source != stable {
        unlink_slot(ctx, &b.name, slot);
    }
    slot_mut(b, slot)?.source = stable;
    Ok(())
}

pub(crate) fn bind_slot(
    ctx: &Ctx<'_>,
    bus: &str,
    slot: u32,
    source: &RouteEndpoint,
) -> Result<InputBus, PatchbayError> {
    let mut b = find(ctx.presets, bus)?;
    bind_into(ctx, &mut b, slot, source)?;
    save(ctx.presets, b)
}

pub(crate) fn bind_pair(
    ctx: &Ctx<'_>,
    bus: &str,
    left: u32,
    sources: &[RouteEndpoint],
) -> Result<InputBus, PatchbayError> {
    let mut b = find(ctx.presets, bus)?;
    let pair = the_pair(&b, left)?;
    let (l, r) = match sources {
        [] => (RouteEndpoint::default(), RouteEndpoint::default()),
        [l, r] => (l.clone(), r.clone()),
        _ => return Err(bad("a stereo pair binds to exactly two sources (L, R)")),
    };
    bind_into(ctx, &mut b, pair.left, &l)?;
    bind_into(ctx, &mut b, pair.right, &r)?;
    save(ctx.presets, b)
}

/// Put a configured bus's slots and pairs back to `target`'s (a rig
/// scene's), keeping the bus's own shape (channels, numbering). A slot
/// whose source changes loses its live link first, exactly like a rebind;
/// sources are taken as saved (they were pinned when first bound).
pub(crate) fn restore(ctx: &Ctx<'_>, target: &InputBus) -> Result<InputBus, PatchbayError> {
    let live = find(ctx.presets, &target.name)?;
    let source_of = |bus: &InputBus, slot: u32| {
        bus.slot(slot)
            .filter(|s| s.is_bound())
            .map(|s| s.source.clone())
    };
    live.slots
        .iter()
        .filter(|s| s.is_bound() && source_of(target, s.slot) != source_of(&live, s.slot))
        .for_each(|s| unlink_slot(ctx, &live.name, s.slot));
    save(
        ctx.presets,
        InputBus {
            slots: target.slots.clone(),
            pairs: target.pairs.clone(),
            ..live
        },
    )
}

/// Name one bus's slots from `names` (`channel → chanmap label`) and add
/// inferred L/R pairs for slots not already paired. Returns slots named.
fn import_into(bus: &mut InputBus, names: &std::collections::BTreeMap<u32, String>) -> u32 {
    let mut named = 0_u32;
    for slot in 1..=bus.channels {
        let channel = bus.first().saturating_add(slot.saturating_sub(1));
        let Some(label) = names.get(&channel) else {
            continue;
        };
        let name = chanmap::slot_name_from_label(channel, label);
        if let Some(s) = bus.slots.iter_mut().find(|s| s.slot == slot) {
            s.name = name;
        } else if !name.is_empty() {
            bus.slots.push(crate::proto::BusSlot {
                slot,
                name,
                ..Default::default()
            });
        }
        named = named.saturating_add(1);
    }
    for p in infer_pairs(bus) {
        if bus.pair_of(p.left).is_none() && bus.pair_of(p.right).is_none() {
            bus.pairs.push(p);
        }
    }
    named
}

pub(crate) fn import_chanmap(ctx: &Ctx<'_>, bus: &str, path: &str) -> Result<u32, PatchbayError> {
    let names = chanmap::read_names(path).map_err(PatchbayError::Internal)?;
    let targets: Vec<InputBus> = if bus.trim().is_empty() {
        ctx.presets.input_buses()
    } else {
        vec![find(ctx.presets, bus)?]
    };
    let mut total = 0_u32;
    for mut b in targets {
        total = total.saturating_add(import_into(&mut b, &names));
        save(ctx.presets, b)?;
    }
    Ok(total)
}

/// Where an export goes when the caller names no path.
fn default_export_paths(total: u32) -> Vec<std::path::PathBuf> {
    let host = std::fs::read_to_string("/etc/hostname")
        .map_or_else(|_| "default".to_owned(), |s| s.trim().to_owned());
    let file = format!("{host}-{total}.ReaperChanMap");
    let home = dirs::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
    let mut out = vec![home.join(".fasttrackstudio/Reaper/ChanMaps").join(&file)];
    let reaper = home.join(".config/REAPER/ChanMaps");
    if reaper.is_dir() {
        out.push(reaper.join(file));
    }
    out
}

pub(crate) fn export_chanmap(
    presets: &PresetStore,
    paths: &[String],
) -> Result<Vec<String>, PatchbayError> {
    let buses = presets.input_buses();
    let text = chanmap::render_bus_chanmap(&buses).map_err(bad)?;
    let targets: Vec<std::path::PathBuf> = if paths.iter().all(|p| p.trim().is_empty()) {
        default_export_paths(chanmap::bus_span(&buses))
    } else {
        paths
            .iter()
            .filter(|p| !p.trim().is_empty())
            .map(|p| chanmap::resolve_path(p))
            .collect()
    };
    // The host's original chanmap (`<host>.ReaperChanMap`) belongs to the
    // per-device import/export and to REAPER setups that still use it.
    let protected = chanmap::default_path();
    let mut written = Vec::new();
    for path in targets {
        let same_name_in_a_chanmaps_dir = path.file_name() == protected.file_name()
            && path.parent().and_then(|p| p.file_name()) == Some("ChanMaps".as_ref());
        if path == protected || same_name_in_a_chanmaps_dir {
            return Err(bad(format!(
                "refusing to overwrite the host chanmap {}",
                path.display()
            )));
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| PatchbayError::Internal(format!("{}: {e}", dir.display())))?;
        }
        let tmp = path.with_extension("ReaperChanMap.tmp");
        std::fs::write(&tmp, &text)
            .and_then(|()| std::fs::rename(&tmp, &path))
            .map_err(|e| PatchbayError::Internal(format!("{}: {e}", path.display())))?;
        written.push(path.display().to_string());
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::BusSlot;

    fn empty(name: &str, first: u32) -> InputBus {
        InputBus {
            name: name.to_owned(),
            channels: 64,
            first_channel: first,
            slots: Vec::new(),
            pairs: Vec::new(),
        }
    }

    /// The studio's initial layout: import the 128-channel map into the
    /// two banks, render it back, get the same bytes.
    #[test]
    fn import_then_render_round_trips_byte_for_byte() {
        let mut buses = vec![empty("Studio Inputs", 1), empty("Studio Processed", 65)];
        let mut names = std::collections::BTreeMap::new();
        names.insert(1, "1 - Kick In".to_owned());
        names.insert(11, "11 - OH L".to_owned());
        names.insert(12, "12 - OH R".to_owned());
        names.insert(44, "44 - Spare".to_owned());
        names.insert(67, "67 - Vox 1 L [DSP]".to_owned());
        names.insert(68, "68 - Vox 1 R [DSP]".to_owned());
        for b in &mut buses {
            import_into(b, &names);
        }
        let text = chanmap::render_bus_chanmap(&buses).unwrap();
        let mut reparsed = vec![empty("Studio Inputs", 1), empty("Studio Processed", 65)];
        let parsed: std::collections::BTreeMap<u32, String> = text
            .lines()
            .filter_map(|l| {
                let (i, n) = l.strip_prefix("name")?.split_once('=')?;
                Some((i.parse::<u32>().ok()? + 1, n.to_owned()))
            })
            .collect();
        for b in &mut reparsed {
            import_into(b, &parsed);
        }
        assert_eq!(chanmap::render_bus_chanmap(&reparsed).unwrap(), text);
        // Spares are not stored as named slots.
        assert!(buses[0].slot(44).is_none());
        assert_eq!(buses[0].slot_name(11), "OH L");
        assert_eq!(
            buses[0].pairs,
            vec![SlotPair {
                left: 11,
                right: 12
            }]
        );
        assert_eq!(buses[1].pairs, vec![SlotPair { left: 3, right: 4 }]);
    }

    #[test]
    fn import_keeps_explicit_pairs() {
        let mut b = empty("B", 1);
        b.pairs.push(SlotPair { left: 2, right: 3 });
        let mut names = std::collections::BTreeMap::new();
        names.insert(1, "X L".to_owned());
        names.insert(2, "X R".to_owned());
        import_into(&mut b, &names);
        assert_eq!(b.pairs, vec![SlotPair { left: 2, right: 3 }]);
    }

    #[test]
    fn stabilize_prefers_a_unique_label_and_the_raw_port() {
        use crate::server::plan::fixtures::{node, port, store_with};
        let mut galaxy = node(1, "alsa_input.pci-0000_6f_00.0.pro-input-0");
        galaxy.label = "Galaxy 32".to_owned();
        let store = store_with(
            &[galaxy],
            &[port(10, 1, "capture_AUX4", PortDirection::Output)],
            &[],
        );
        let mut aliases = HashMap::new();
        aliases.insert(
            "alsa_input.pci-0000_6f_00.0.pro-input-0:capture_AUX4".to_owned(),
            "5 - Mic 5".to_owned(),
        );
        let got = stabilize(
            &store,
            &aliases,
            &RouteEndpoint {
                node: "alsa_input.pci-0000_6f_00.0.pro-input-0".to_owned(),
                port: "Mic 5".to_owned(),
            },
        )
        .unwrap();
        assert_eq!(
            got,
            RouteEndpoint {
                node: "Galaxy 32".to_owned(),
                port: "capture_AUX4".to_owned(),
            }
        );
        let _ = BusSlot::default();
    }
}
