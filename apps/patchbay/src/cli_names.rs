//! `patchbay names …` — derived port names: what each channel of an
//! audio interface's `PipeWire` node carries, from the device's own live
//! routing (see `docs/devices.md`, "Derived port names").
//!
//! Agent contract: `--json` prints ONE JSON document. `show` answers
//! `DevicePortNames` per device (the derived channels and stereo pairs,
//! and every port they landed on with the user's alias beside the
//! derived one). Devices accept any device addressing (`galaxy32`,
//! `apollo-2`), an ALSA card id (`x16D`) or a node label (`"Galaxy 32"`).

use clap::Subcommand;
use patchbay::proto::{DevicePortNames, PatchbayServiceClient, PortSide};

use crate::ok_or_msg;

#[derive(Subcommand)]
pub enum NamesCmd {
    /// Each channel's derived name and the stereo pairs (all devices, or
    /// one).
    Show { device: Option<String> },
    /// Re-derive now (it also follows every routing change by itself).
    /// `--import` first adds the vendor's channel names patchbay lacks
    /// (never overwrites a rename).
    Refresh {
        device: Option<String>,
        #[arg(long)]
        import: bool,
    },
    /// Patchbay's own name for a device-side channel, e.g.
    /// `set galaxy32 ADAT_IN0:1 "Evo DI 1"` (1-based; `""` clears it).
    Set {
        device: String,
        channel: String,
        name: String,
    },
    /// Patchbay's channel names for a device.
    Channels { device: String },
}

fn print_device(d: &DevicePortNames) {
    let card = d.names.as_ref().map_or("?", |n| n.card.as_str());
    println!("{} ({}) card {card}", d.device, d.id);
    if !d.error.is_empty() {
        println!("  error: {}", d.error);
    }
    if d.nodes.is_empty() {
        println!("  (its PipeWire nodes are not in the graph)");
    }
    let Some(names) = &d.names else { return };
    for side in &names.sides {
        let paired = |ch: u32| side.pairs.iter().find(|p| p.left == ch);
        println!(
            "  {} — {} channels, {} pairs",
            side.side.as_str(),
            side.channels.len(),
            side.pairs.len()
        );
        for c in &side.channels {
            if c.side == "R" {
                continue;
            }
            if let Some(p) = paired(c.channel) {
                println!("    {:<52} [{}]", p.label, p.basis.as_str());
            } else {
                println!("    {}", c.label);
            }
        }
    }
    let user = d.ports.iter().filter(|p| !p.user.is_empty()).count();
    println!(
        "  {} ports named on {} node(s){}",
        d.ports.len(),
        d.nodes.len(),
        if user > 0 {
            format!(", {user} keep the user's own alias")
        } else {
            String::new()
        }
    );
}

/// Run one `names` command.
///
/// # Errors
/// RPC failures and unknown devices.
pub async fn run(c: &PatchbayServiceClient, cmd: NamesCmd, json: bool) -> eyre::Result<()> {
    match cmd {
        NamesCmd::Show { device } => {
            let list = ok_or_msg(c.port_names(device.unwrap_or_default()).await)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("no device names its ports (yet)");
            } else {
                for d in &list {
                    print_device(d);
                }
            }
        }
        NamesCmd::Refresh { device, import } => {
            let n = ok_or_msg(
                c.refresh_port_names(device.unwrap_or_default(), import)
                    .await,
            )?;
            if json {
                println!("{}", serde_json::json!({ "derived": n }));
            } else {
                println!("re-derived {n} device(s)");
            }
        }
        NamesCmd::Set {
            device,
            channel,
            name,
        } => {
            ok_or_msg(
                c.set_channel_name(device.clone(), channel.clone(), name.clone())
                    .await,
            )?;
            let list = ok_or_msg(c.port_names(device).await)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else {
                println!("{channel} → {name:?}");
                for d in &list {
                    for side in d.names.iter().flat_map(|n| &n.sides) {
                        for ch in side
                            .channels
                            .iter()
                            .filter(|ch| ch.source == channel && side.side == PortSide::Capture)
                        {
                            println!("  {}", ch.label);
                        }
                    }
                }
            }
        }
        NamesCmd::Channels { device } => {
            let names = ok_or_msg(c.channel_names(device).await)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&names)?);
            } else {
                for n in &names {
                    println!("  {:<16} {}", n.channel, n.name);
                }
            }
        }
    }
    Ok(())
}
