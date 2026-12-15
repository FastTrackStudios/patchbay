//! `patchbay bus …` — input buses: fixed recording slots.
//!
//! An input bus is a lingering 1–64 channel `PipeWire` node (`Audio/Source/
//! Virtual`) that the DAW records from. Its slots never move; patchbay
//! moves the wiring: `bus bind "Studio Inputs" 25 "Galaxy 32:capture_AUX4"`
//! keeps that source linked into slot 25 whenever both are live.
//!
//! Stereo pairs are one unit: `bus pair-name "Studio Inputs" 11 OH` names
//! 11/12 "OH L"/"OH R", `bus pair-bind … 11 dev:capture_AUX10
//! dev:capture_AUX11` binds L→L, R→R.
//!
//! Agent contract: `--json` prints one JSON document; writes answer with
//! the bus as the engine saved it.

use std::fmt::Write as _;

use clap::Subcommand;
use patchbay::proto::{InputBus, PatchbayServiceClient, RouteEndpoint, stereo_base};

use crate::{ok_or_msg, parse_endpoint};

#[derive(Subcommand)]
pub enum BusCmd {
    /// Configured buses, their named/bound slots and stereo pairs.
    List {
        /// Show every slot, spares included.
        #[arg(long)]
        all: bool,
    },
    /// Create a bus (and its node; a live node of that name is adopted).
    Create {
        name: String,
        /// 1–64.
        #[arg(long, default_value_t = 64)]
        channels: u32,
        /// DAW input number of slot 1 (65 for a second 64-channel bank).
        #[arg(long, default_value_t = 1)]
        first: u32,
    },
    /// Remove a bus: config, slot names, and its live node.
    Remove { name: String },
    /// Name a slot ("" makes it a spare).
    Name {
        bus: String,
        slot: u32,
        name: String,
    },
    /// Bind a slot to an output port: `node:port` (node by label, name or
    /// alias; port by name or alias).
    Bind {
        bus: String,
        slot: u32,
        source: String,
    },
    /// Remove a slot's binding and its live link into the bus.
    Unbind { bus: String, slot: u32 },
    /// Make two slots a stereo pair (left, right).
    Pair { bus: String, left: u32, right: u32 },
    /// Dissolve the stereo pair a slot belongs to.
    Unpair { bus: String, slot: u32 },
    /// Name a stereo pair once: "OH" → "OH L" / "OH R".
    PairName {
        bus: String,
        left: u32,
        name: String,
    },
    /// Bind a stereo pair in one step: left source → left slot, right
    /// source → right slot.
    PairBind {
        bus: String,
        left: u32,
        source_left: String,
        source_right: String,
    },
    /// Remove both bindings of a stereo pair.
    PairUnbind { bus: String, left: u32 },
    /// Name slots from a REAPER `ChanMap` (channel = bus first + slot - 1;
    /// `Spare` reads as empty; L/R neighbours become pairs).
    ImportChanmap {
        path: String,
        /// Only this bus (default: every bus).
        #[arg(long, default_value = "")]
        bus: String,
    },
    /// Write every bus as one REAPER `ChanMap`. Default paths:
    /// `~/.fasttrackstudio/Reaper/ChanMaps/<host>-<N>.ReaperChanMap` and
    /// the same name in `~/.config/REAPER/ChanMaps/`.
    ExportChanmap {
        #[arg(long = "path")]
        paths: Vec<String>,
    },
}

pub async fn run(c: &PatchbayServiceClient, cmd: BusCmd, json: bool) -> eyre::Result<()> {
    let saved = match cmd {
        BusCmd::List { all } => {
            let buses = ok_or_msg(c.input_buses().await)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&buses)?);
            } else if buses.is_empty() {
                println!("(no input buses)");
            } else {
                for b in &buses {
                    print!("{}", render(b, all));
                }
            }
            return Ok(());
        }
        BusCmd::Create {
            name,
            channels,
            first,
        } => ok_or_msg(
            c.add_input_bus(InputBus {
                name,
                channels,
                first_channel: first,
                slots: Vec::new(),
                pairs: Vec::new(),
            })
            .await,
        )?,
        BusCmd::Remove { name } => {
            ok_or_msg(c.remove_input_bus(name.clone()).await)?;
            if json {
                println!("{}", serde_json::json!({ "removed": name }));
            } else {
                println!("input bus '{name}' removed");
            }
            return Ok(());
        }
        BusCmd::Name { bus, slot, name } => ok_or_msg(c.name_bus_slot(bus, slot, name).await)?,
        BusCmd::Bind { bus, slot, source } => {
            ok_or_msg(c.bind_bus_slot(bus, slot, parse_endpoint(&source)).await)?
        }
        BusCmd::Unbind { bus, slot } => {
            ok_or_msg(c.bind_bus_slot(bus, slot, RouteEndpoint::default()).await)?
        }
        BusCmd::Pair { bus, left, right } => ok_or_msg(c.set_bus_pair(bus, left, right).await)?,
        BusCmd::Unpair { bus, slot } => ok_or_msg(c.set_bus_pair(bus, slot, 0).await)?,
        BusCmd::PairName { bus, left, name } => ok_or_msg(c.name_bus_pair(bus, left, name).await)?,
        BusCmd::PairBind {
            bus,
            left,
            source_left,
            source_right,
        } => ok_or_msg(
            c.bind_bus_pair(
                bus,
                left,
                vec![parse_endpoint(&source_left), parse_endpoint(&source_right)],
            )
            .await,
        )?,
        BusCmd::PairUnbind { bus, left } => {
            ok_or_msg(c.bind_bus_pair(bus, left, Vec::new()).await)?
        }
        BusCmd::ImportChanmap { path, bus } => {
            let n = ok_or_msg(c.import_bus_chanmap(bus, path).await)?;
            if json {
                println!("{}", serde_json::json!({ "slots_named": n }));
            } else {
                println!("named {n} slot(s)");
            }
            return Ok(());
        }
        BusCmd::ExportChanmap { paths } => {
            let written = ok_or_msg(c.export_bus_chanmap(paths).await)?;
            if json {
                println!("{}", serde_json::json!({ "written": written }));
            } else {
                for p in written {
                    println!("wrote {p}");
                }
            }
            return Ok(());
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&saved)?);
    } else {
        print!("{}", render(&saved, false));
    }
    Ok(())
}

fn source_text(bus: &InputBus, slot: u32) -> String {
    bus.slot(slot)
        .filter(|s| s.is_bound())
        .map_or_else(String::new, |s| {
            if s.source.node.is_empty() {
                format!("  ← {}", s.source.port)
            } else {
                format!("  ← {}:{}", s.source.node, s.source.port)
            }
        })
}

/// One bus as text: pairs on one line, spares summarised unless `all`.
fn render(bus: &InputBus, all: bool) -> String {
    let first = bus.first();
    let mut out = format!(
        "{}  ({} ch, DAW {}–{})\n",
        bus.name,
        bus.channels,
        first,
        first + bus.channels - 1
    );
    let mut spares = 0_u32;
    let mut slot = 1;
    while slot <= bus.channels {
        let daw = first + slot - 1;
        if let Some(p) = bus.pair_of(slot).filter(|p| p.left == slot) {
            let (l, r) = (bus.slot_name(p.left), bus.slot_name(p.right));
            let label = stereo_base(l, r).map_or_else(
                || format!("{} | {}", or_spare(l), or_spare(r)),
                |b| format!("{b} (L/R)"),
            );
            let _ = writeln!(
                out,
                "  {:>3}+{:<3} [{daw}+{}]  {label}{}{}",
                p.left,
                p.right,
                first + p.right - 1,
                source_text(bus, p.left),
                source_text(bus, p.right)
            );
        } else if bus.pair_of(slot).is_some() {
            // The right half: shown with its left.
        } else {
            let name = bus.slot_name(slot);
            let bound = source_text(bus, slot);
            if name.is_empty() && bound.is_empty() && !all {
                spares += 1;
            } else {
                let _ = writeln!(out, "  {slot:>3}     [{daw}]  {}{bound}", or_spare(name));
            }
        }
        slot += 1;
    }
    if spares > 0 {
        let _ = writeln!(out, "  ({spares} spare slot(s); --all to list)");
    }
    out
}

fn or_spare(name: &str) -> &str {
    if name.is_empty() { "(spare)" } else { name }
}
