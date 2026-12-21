// `patchbay clock`, `patchbay recovery` and `patchbay dante subscriptions`:
// the rig-wide views. User-facing output, so `println!` is the point.

use std::collections::BTreeMap;

use clap::Subcommand;
use patchbay::proto::{
    ClockReport, DantePruneFilter, DantePrunePlan, PatchbayServiceClient, PruneReason,
    RecoveryConfig, RecoveryStatus, RigFinding,
};

use crate::ok_or_msg;

#[derive(Subcommand)]
pub(crate) enum RecoveryCmd {
    /// Each family's state, the policy and the log (the default).
    Status,
    /// Turn recovery on (`--family` = take one family off the opt-out list).
    Enable {
        #[arg(long)]
        family: Option<String>,
    },
    /// Turn recovery off (`--family` = opt one family out: antelope, apollo,
    /// yamaha-tf).
    Disable {
        #[arg(long)]
        family: Option<String>,
    },
}

#[derive(Subcommand)]
pub(crate) enum SubscriptionsCmd {
    /// Remove receive subscriptions whose source is gone. A dry run that
    /// prints what it would remove unless `--yes`.
    ///
    /// `--stale` (the default without `--to`): the source device answered
    /// no discovery, or has no channel of that name. `--to <device>`: only
    /// subscriptions to that device; alone, every subscription to it, stale
    /// or not.
    Prune {
        #[arg(long)]
        stale: bool,
        #[arg(long)]
        to: Option<String>,
        /// Print the plan only (wins over `--yes`).
        #[arg(long)]
        dry_run: bool,
        /// Remove them. Writes to the Dante hardware.
        #[arg(long)]
        yes: bool,
    },
    /// Clear the subscriptions of `<rx_channel…>` on `<rx_device>`. Writes
    /// to the Dante hardware.
    Remove {
        rx_device: String,
        #[arg(required = true)]
        rx_channels: Vec<u32>,
    },
}

fn print_findings(findings: &[RigFinding]) {
    for f in findings {
        println!(
            "  [{}] {}: {} — {}",
            f.severity.as_str(),
            f.target,
            f.code,
            f.detail
        );
        if let Some(fix) = &f.remediation {
            println!("      fix: {fix}");
        }
    }
}

/// `patchbay clock`.
pub(crate) async fn clock(c: &PatchbayServiceClient, json: bool) -> eyre::Result<()> {
    let report = ok_or_msg(c.clock_report().await)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    print_clock(&report);
    Ok(())
}

fn opt<T: std::fmt::Display>(v: Option<T>, unit: &str) -> String {
    v.map_or_else(|| "-".to_owned(), |v| format!("{v}{unit}"))
}

fn print_clock(r: &ClockReport) {
    println!("master: {}", r.master.as_deref().unwrap_or("(none named)"));
    println!(
        "graph: {} Hz, quantum {} ({} µs){}, range {}–{}",
        r.graph.rate,
        r.graph.quantum,
        r.graph_period_us,
        if r.graph.force_quantum == 0 {
            String::new()
        } else {
            format!(", FORCED {}", r.graph.force_quantum)
        },
        r.graph.min_quantum,
        r.graph.max_quantum
    );
    println!("devices:");
    for d in &r.devices {
        let lock = match d.locked {
            Some(true) => "locked",
            Some(false) => "NOT LOCKED",
            None if d.internal => "own clock",
            None => "-",
        };
        println!(
            "  {:<16} {:<18} {:<10} {:<10} {:>9} buf {:<6} net {:<8} {}{}{}",
            d.device,
            d.kind,
            d.state,
            d.sync_source.as_deref().unwrap_or("-"),
            opt(d.sample_rate, " Hz"),
            opt(d.buffer_frames, ""),
            opt(d.network_latency_us, " µs"),
            lock,
            if d.lock_changes > 0 {
                format!(" ({} lock changes)", d.lock_changes)
            } else {
                String::new()
            },
            if d.remote { "  [other host]" } else { "" },
        );
    }
    println!("ALSA nodes:");
    for n in &r.nodes {
        println!(
            "  {:<10} {:<8} period {:>4} × {:<3} headroom {:<4} reported {:<5} clock {}{}",
            n.card,
            n.direction,
            n.period_frames,
            n.periods,
            n.headroom_frames,
            n.reported_frames,
            n.clock_name,
            if n.driver_node {
                "  [drives graph]"
            } else {
                ""
            }
        );
    }
    if r.findings.is_empty() {
        println!("no clock warnings");
    } else {
        println!("warnings:");
        print_findings(&r.findings);
    }
}

/// `patchbay recovery …`.
pub(crate) async fn recovery(
    c: &PatchbayServiceClient,
    cmd: Option<RecoveryCmd>,
    json: bool,
) -> eyre::Result<()> {
    let status = match cmd.unwrap_or(RecoveryCmd::Status) {
        RecoveryCmd::Status => ok_or_msg(c.recovery_status().await)?,
        RecoveryCmd::Enable { family } => {
            let config = ok_or_msg(c.recovery_status().await)?.config;
            ok_or_msg(
                c.set_recovery(toggled(config, family.as_deref(), true))
                    .await,
            )?
        }
        RecoveryCmd::Disable { family } => {
            let config = ok_or_msg(c.recovery_status().await)?.config;
            ok_or_msg(
                c.set_recovery(toggled(config, family.as_deref(), false))
                    .await,
            )?
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }
    print_recovery(&status);
    Ok(())
}

/// `config` with recovery (or one family's) switched `on`.
fn toggled(mut config: RecoveryConfig, family: Option<&str>, on: bool) -> RecoveryConfig {
    match family {
        None => config.disabled = !on,
        Some(family) => {
            config.opt_out.retain(|f| !f.eq_ignore_ascii_case(family));
            if !on {
                config.opt_out.push(family.to_owned());
            }
        }
    }
    config
}

fn print_recovery(s: &RecoveryStatus) {
    println!(
        "recovery: {}{}{}",
        if s.config.disabled {
            "disabled"
        } else {
            "enabled"
        },
        if s.running {
            ""
        } else {
            " (this engine does not run the supervisor)"
        },
        if s.config.opt_out.is_empty() {
            String::new()
        } else {
            format!(", opted out: {}", s.config.opt_out.join(", "))
        }
    );
    for t in &s.targets {
        println!(
            "  {:<10} {:<12} {:<34} attempts {}{}",
            t.family,
            t.state,
            t.unit,
            t.attempts,
            if t.problem.is_empty() {
                String::new()
            } else {
                format!(" — {}", t.problem)
            }
        );
    }
    if !s.log.is_empty() {
        println!("log (newest last):");
        for r in &s.log {
            println!(
                "  {} {:<10} {:?}{} — {}",
                r.at,
                r.family,
                r.action,
                if r.ok { "" } else { " FAILED" },
                r.detail
            );
            if let Some(next) = &r.follow_up {
                println!("      then: {next}");
            }
        }
    }
    print_findings(&s.findings);
}

/// `patchbay dante subscriptions …`.
pub(crate) async fn subscriptions(
    c: &PatchbayServiceClient,
    cmd: SubscriptionsCmd,
    json: bool,
) -> eyre::Result<()> {
    match cmd {
        SubscriptionsCmd::Prune {
            stale,
            to,
            dry_run,
            yes,
        } => {
            let filter = DantePruneFilter {
                stale,
                to: to.unwrap_or_default(),
            };
            let plan = ok_or_msg(c.dante_prune_plan(filter).await)?;
            let execute = yes && !dry_run;
            if !execute {
                print_plan(&plan, json, true)?;
                return Ok(());
            }
            print_plan(&plan, json, false)?;
            for (device, channels) in by_device(&plan) {
                let report = ok_or_msg(c.dante_remove_subscriptions(device, channels).await)?;
                print_removed(&report, json)?;
            }
        }
        SubscriptionsCmd::Remove {
            rx_device,
            rx_channels,
        } => {
            // The engine resolves a device from its last scan: make one.
            ok_or_msg(c.dante_network().await)?;
            let report = ok_or_msg(c.dante_remove_subscriptions(rx_device, rx_channels).await)?;
            print_removed(&report, json)?;
        }
    }
    Ok(())
}

/// The plan's channels grouped by receiving device.
fn by_device(plan: &DantePrunePlan) -> BTreeMap<String, Vec<u32>> {
    let mut out: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    for c in &plan.candidates {
        out.entry(c.rx_device.clone())
            .or_default()
            .push(c.rx_channel);
    }
    out
}

fn print_plan(plan: &DantePrunePlan, json: bool, dry_run: bool) -> eyre::Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "dry_run": dry_run, "plan": plan }))?
        );
        return Ok(());
    }
    let verb = if dry_run { "would remove" } else { "removing" };
    println!(
        "{verb} {} subscription(s) (scanned: {})",
        plan.candidates.len(),
        plan.devices.join(", ")
    );
    for c in &plan.candidates {
        let why = match c.reason {
            PruneReason::TxDeviceMissing => "source device gone",
            PruneReason::TxChannelMissing => "source channel gone",
            PruneReason::Requested => "requested",
        };
        println!(
            "  {}:rx{:<3} {:<24} <- {}@{}  status={}  ({why})",
            c.rx_device, c.rx_channel, c.rx_name, c.tx_channel, c.tx_device, c.status
        );
    }
    for note in &plan.notes {
        println!("  note: {note}");
    }
    if dry_run && !plan.candidates.is_empty() {
        println!("dry run: nothing was changed. Re-run with --yes to remove them.");
    }
    Ok(())
}

fn print_removed(r: &patchbay::proto::DanteRemoveReport, json: bool) -> eyre::Result<()> {
    if json {
        println!("{}", serde_json::to_string(r)?);
        return Ok(());
    }
    println!(
        "{}: cleared {} channel(s) in {} request(s){}",
        r.rx_device,
        r.requested.len(),
        r.requests,
        if r.still_subscribed.is_empty() {
            String::new()
        } else {
            format!(
                "; STILL SUBSCRIBED after read-back: {:?}",
                r.still_subscribed
            )
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_and_disable_toggle_the_whole_supervisor_or_one_family() {
        let off = toggled(RecoveryConfig::default(), None, false);
        assert!(off.disabled);
        assert!(!toggled(off, None, true).disabled);

        let out = toggled(RecoveryConfig::default(), Some("apollo"), false);
        assert_eq!(out.opt_out, ["apollo"]);
        let twice = toggled(out, Some("APOLLO"), false);
        assert_eq!(twice.opt_out, ["APOLLO"], "no duplicate entry");
        assert!(toggled(twice, Some("apollo"), true).opt_out.is_empty());
    }
}
