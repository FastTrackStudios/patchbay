//! `patchbay scene …` — rig scenes: the clock, a snapshot per device,
//! the input buses, the named routes and the links under one name.
//!
//! `scene save tracking --devices galaxy32,apollo` captures the live rig;
//! `scene diff tracking` says what recalling it would change, section by
//! section; `scene recall tracking` writes only the differences, in the
//! order clock → devices → buses → routes → links, and stops at the first
//! section that fails. Disruptive device params (phantom power, hard
//! mutes, line-out master, …) and removing links need
//! `--allow-disruptive`; without it they are listed as skipped.
//!
//! Agent contract: `--json` prints one JSON document (the scene list, the
//! scene, or the `SceneReport`). A recall whose section failed exits
//! non-zero after printing the report.

use std::fmt::Write as _;

use clap::Subcommand;
use patchbay::proto::{
    PatchbayServiceClient, RigScene, SceneChangeStatus, SceneInfo, SceneRecall, SceneReport,
    SceneSave, SceneSection,
};

use crate::ok_or_msg;

#[derive(Subcommand)]
pub enum SceneCmd {
    /// Saved scenes and the sections each holds.
    List,
    /// One scene in full (`--json` for the whole record).
    Show { name: String },
    /// Capture the live rig into a scene (overwrites one of that name).
    Save {
        name: String,
        #[arg(long, default_value = "")]
        description: String,
        /// Devices to capture a fresh snapshot of (`galaxy32,apollo`, any
        /// device addressing). Saved as `<scene>@<device>`.
        #[arg(long, value_delimiter = ',')]
        devices: Vec<String>,
        /// Existing device snapshots to reference (`device snapshot list`).
        #[arg(long = "snapshot", value_delimiter = ',')]
        snapshots: Vec<String>,
        /// Take the links from this routing preset (by reference) instead
        /// of capturing the live links.
        #[arg(long, default_value = "")]
        preset: String,
        /// On recall, also remove live links the scene doesn't hold
        /// (needs `--allow-disruptive` at recall).
        #[arg(long)]
        exclusive: bool,
        #[arg(long)]
        no_links: bool,
        #[arg(long)]
        no_routes: bool,
        #[arg(long)]
        no_buses: bool,
        #[arg(long)]
        no_clock: bool,
    },
    /// What recalling the scene would change now (writes nothing).
    Diff {
        name: String,
        /// Only these sections: clock,devices,buses,routes,links.
        #[arg(long, value_delimiter = ',', value_parser = parse_section)]
        only: Vec<SceneSection>,
        /// Plan disruptive changes as if allowed.
        #[arg(long)]
        allow_disruptive: bool,
    },
    /// Put the scene back, writing only what differs.
    Recall {
        name: String,
        #[arg(long, value_delimiter = ',', value_parser = parse_section)]
        only: Vec<SceneSection>,
        /// Plan only (same as `scene diff`).
        #[arg(long)]
        dry_run: bool,
        /// Also change disruptive device params and remove links.
        #[arg(long)]
        allow_disruptive: bool,
    },
    /// Delete a scene and the device snapshots it captured itself.
    Delete { name: String },
}

fn parse_section(s: &str) -> Result<SceneSection, String> {
    SceneSection::parse(s)
        .ok_or_else(|| format!("unknown section '{s}' (clock, devices, buses, routes, links)"))
}

/// The save request a `scene save` command line describes.
fn save_request(cmd: SceneCmd) -> Option<SceneSave> {
    let SceneCmd::Save {
        name,
        description,
        devices,
        snapshots,
        preset,
        exclusive,
        no_links,
        no_routes,
        no_buses,
        no_clock,
    } = cmd
    else {
        return None;
    };
    let skip = [
        (no_clock, SceneSection::Clock),
        (no_buses, SceneSection::Buses),
        (no_routes, SceneSection::Routes),
        (no_links, SceneSection::Links),
    ]
    .into_iter()
    .filter_map(|(off, s)| off.then_some(s))
    .collect();
    Some(SceneSave {
        name,
        description,
        capture: devices,
        snapshots,
        preset,
        skip,
        exclusive,
    })
}

pub async fn run(c: &PatchbayServiceClient, cmd: SceneCmd, json: bool) -> eyre::Result<()> {
    match cmd {
        SceneCmd::List => {
            let scenes = ok_or_msg(c.list_scenes().await)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&scenes)?);
            } else if scenes.is_empty() {
                println!("(no scenes — `patchbay scene save <name>`)");
            } else {
                scenes.iter().for_each(|s| println!("{}", info_line(s)));
            }
        }
        SceneCmd::Show { name } => {
            let scene = ok_or_msg(c.scene(name).await)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&scene)?);
            } else {
                print!("{}", render_scene(&scene));
            }
        }
        cmd @ SceneCmd::Save { .. } => {
            let req = save_request(cmd).ok_or_else(|| eyre::eyre!("not a save"))?;
            let info = ok_or_msg(c.save_scene(req).await)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else {
                println!("saved {}", info_line(&info));
            }
        }
        SceneCmd::Diff {
            name,
            only,
            allow_disruptive,
        } => {
            let recall = SceneRecall {
                only,
                dry_run: true,
                allow_disruptive,
            };
            let report = ok_or_msg(c.recall_scene(name, recall).await)?;
            print_report(&report, json)?;
        }
        SceneCmd::Recall {
            name,
            only,
            dry_run,
            allow_disruptive,
        } => {
            let recall = SceneRecall {
                only,
                dry_run,
                allow_disruptive,
            };
            let report = ok_or_msg(c.recall_scene(name, recall).await)?;
            print_report(&report, json)?;
            if let Some(failed) = report.failed() {
                eyre::bail!("recall stopped at {}", failed.section);
            }
        }
        SceneCmd::Delete { name } => {
            ok_or_msg(c.delete_scene(name.clone()).await)?;
            if json {
                println!("{}", serde_json::json!({ "deleted": name }));
            } else {
                println!("scene '{name}' deleted");
            }
        }
    }
    Ok(())
}

fn info_line(s: &SceneInfo) -> String {
    let sections: Vec<&str> = s.sections.iter().map(|x| x.as_str()).collect();
    let mut line = format!("{}  [{}]", s.name, sections.join(", "));
    if !s.devices.is_empty() {
        let _ = write!(line, "  devices: {}", s.devices.join(", "));
    }
    if !s.preset.is_empty() {
        let _ = write!(line, "  links: preset '{}'", s.preset);
    } else if s.sections.contains(&SceneSection::Links) {
        let _ = write!(line, "  links: {}", s.links);
    }
    if !s.description.is_empty() {
        let _ = write!(line, "  — {}", s.description);
    }
    line
}

fn render_scene(scene: &RigScene) -> String {
    let mut out = format!("{}\n", info_line(&scene.info()));
    if let Some(clock) = &scene.clock {
        let q = match clock.force_quantum {
            0 => "auto".to_owned(),
            n => n.to_string(),
        };
        let _ = writeln!(out, "  clock: quantum {q}");
    }
    for d in &scene.devices {
        let own = if d.owned { "" } else { " (referenced)" };
        let _ = writeln!(out, "  device {}: snapshot '{}'{own}", d.device, d.snapshot);
    }
    for b in scene.buses.iter().flatten() {
        let named = b.slots.iter().filter(|s| !s.name.is_empty()).count();
        let bound = b.slots.iter().filter(|s| s.is_bound()).count();
        let _ = writeln!(
            out,
            "  bus {}: {named} named, {bound} bound, {} pair(s)",
            b.bus,
            b.pairs.len()
        );
    }
    if let Some(routes) = &scene.routes {
        let _ = writeln!(out, "  routes: {}", routes.len());
    }
    if let Some(l) = &scene.links {
        let ex = if l.exclusive { " (exclusive)" } else { "" };
        let _ = writeln!(out, "  links: {}{ex}", l.links.len());
    }
    out
}

fn print_report(report: &SceneReport, json: bool) -> eyre::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        print!("{}", render_report(report));
    }
    Ok(())
}

fn render_report(report: &SceneReport) -> String {
    let verb = if report.dry_run { "diff" } else { "recall" };
    let mut out = format!("scene '{}' — {verb}\n", report.scene);
    for s in &report.sections {
        let _ = writeln!(
            out,
            "{}: {} ({} change(s), {} unchanged)",
            s.section,
            s.state.label(),
            s.changes.len(),
            s.unchanged
        );
        for c in &s.changes {
            let _ = write!(
                out,
                "  {} {}: {} → {}",
                c.status.label(),
                c.item,
                c.current,
                c.target
            );
            if !c.error.is_empty() {
                let _ = write!(out, "  ({})", c.error);
            }
            out.push('\n');
        }
        if !s.error.is_empty() {
            let _ = writeln!(out, "  error: {}", s.error);
        }
        if !s.note.is_empty() {
            let _ = writeln!(out, "  note: {}", s.note);
        }
    }
    let skipped = report.count(SceneChangeStatus::SkippedDisruptive);
    if skipped > 0 {
        let _ = writeln!(
            out,
            "{skipped} disruptive change(s) skipped — re-run with --allow-disruptive to include them"
        );
    }
    if let Some(failed) = report.failed() {
        let applied: Vec<&str> = report.applied().iter().map(|s| s.as_str()).collect();
        let _ = writeln!(
            out,
            "stopped at {}; already applied: {}",
            failed.section,
            if applied.is_empty() {
                "nothing".to_owned()
            } else {
                applied.join(", ")
            }
        );
    }
    out
}
