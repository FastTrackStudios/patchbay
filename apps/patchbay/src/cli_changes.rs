// Changes from the CLI: every mutating verb plans first, prints exactly
// what it would do, and (unless `--dry-run`) applies the plan, which the
// engine journals so `patchbay undo` can put it back.

use clap::Args;
use patchbay::proto::{
    ChangeOp, ChangeOutcome, ChangePlan, ChangeRequest, JournalEntry, PatchbayServiceClient,
    PlanStep, StepStatus, UndoRequest, UndoTarget, step_line,
};

use crate::ok_or_msg;

/// `patchbay apply`.
#[derive(Args)]
pub(crate) struct ApplyArgs {
    /// The batch document, JSON or styx (`-` = stdin). See
    /// `patchbay apply --help` for the format.
    pub file: String,
    /// Show the plan and stop; nothing is touched.
    #[arg(long)]
    pub dry_run: bool,
    /// Allow disruptive device writes (clock, sample rate).
    #[arg(long)]
    pub allow_disruptive: bool,
    /// Skip links whose ports are absent instead of refusing the batch.
    #[arg(long)]
    pub skip_missing: bool,
}

/// `patchbay undo`.
#[derive(Args)]
pub(crate) struct UndoArgs {
    /// How many of the newest changes to revert (default 1).
    pub count: Option<u32>,
    /// Revert every change from this journal id up to the newest.
    #[arg(long, conflicts_with = "count")]
    pub to: Option<u64>,
    /// Show what undo would do and stop.
    #[arg(long)]
    pub dry_run: bool,
    /// Allow disruptive device writes (clock, sample rate).
    #[arg(long)]
    pub allow_disruptive: bool,
}

/// Who the engine journals this CLI's changes under: `cli:<user>`.
pub(crate) fn origin() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown".to_owned());
    format!("cli:{user}")
}

/// A request for `ops` from this CLI.
pub(crate) fn request(ops: Vec<ChangeOp>, label: impl Into<String>) -> ChangeRequest {
    ChangeRequest {
        ops,
        label: label.into(),
        origin: origin(),
        ..ChangeRequest::default()
    }
}

/// Plan `request`; with `dry_run` print the plan and stop, otherwise
/// apply it and print what happened. Errors when the engine refused the
/// plan or a step failed, so scripts see a non-zero exit.
pub(crate) async fn submit(
    c: &PatchbayServiceClient,
    request: ChangeRequest,
    dry_run: bool,
    json: bool,
) -> eyre::Result<ChangePlan> {
    if dry_run {
        let plan = ok_or_msg(c.plan_changes(request).await)?;
        if json {
            println!("{}", serde_json::to_string_pretty(&plan)?);
        } else {
            print_plan(&plan, "dry run, nothing changed");
        }
        return refuse_if_blocked(plan);
    }
    let outcome = ok_or_msg(c.apply_changes(request).await)?;
    report(&outcome, json)?;
    refuse_if_blocked(outcome.plan)
}

fn refuse_if_blocked(plan: ChangePlan) -> eyre::Result<ChangePlan> {
    let blocked = plan.count(StepStatus::Blocked);
    if blocked > 0 {
        eyre::bail!("refused: {blocked} step(s) blocked; nothing was changed");
    }
    Ok(plan)
}

/// Print an apply/undo outcome; errors if a step failed.
fn report(outcome: &ChangeOutcome, json: bool) -> eyre::Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(outcome)?);
    } else {
        let note = match (outcome.applied, outcome.entry) {
            (false, _) if outcome.plan.is_blocked() => "refused, nothing changed".to_owned(),
            (false, _) => "nothing to change".to_owned(),
            (true, 0) => "applied".to_owned(),
            (true, id) => format!("applied as journal #{id}; `patchbay undo` reverts it"),
        };
        print_plan(&outcome.plan, &note);
    }
    if outcome.failed.is_empty() {
        return Ok(());
    }
    if !json {
        for line in &outcome.failed {
            println!("  FAILED {line}");
        }
    }
    eyre::bail!(
        "a change failed part-way; what was done is journal #{} (`patchbay history`)",
        outcome.entry
    )
}

/// The marker a plan line starts with.
const fn marker(step: &PlanStep) -> &'static str {
    match (step.status, &step.op) {
        (StepStatus::Blocked, _) => "! BLOCKED",
        (StepStatus::Skipped, _) => "? skipped",
        (StepStatus::Unchanged, _) => "  =",
        (StepStatus::Change, ChangeOp::Connect { .. }) => "  +",
        (
            StepStatus::Change,
            ChangeOp::Disconnect { .. }
            | ChangeOp::RemoveRoute { .. }
            | ChangeOp::RemoveInputBus { .. },
        ) => "  -",
        (StepStatus::Change, _) => "  ~",
    }
}

/// Every change, skip and block, then the unchanged count.
pub(crate) fn print_plan(plan: &ChangePlan, note: &str) {
    let counts = [
        (StepStatus::Change, "change(s)"),
        (StepStatus::Unchanged, "unchanged"),
        (StepStatus::Skipped, "skipped"),
        (StepStatus::Blocked, "BLOCKED"),
    ];
    let summary: Vec<String> = counts
        .iter()
        .map(|(s, label)| (plan.count(*s), label))
        .filter(|(n, _)| *n > 0)
        .map(|(n, label)| format!("{n} {label}"))
        .collect();
    let summary = if summary.is_empty() {
        "empty".to_owned()
    } else {
        summary.join(", ")
    };
    println!("plan: {summary} ({note})");
    for step in plan
        .steps
        .iter()
        .filter(|s| s.status != StepStatus::Unchanged)
    {
        println!("{} {}", marker(step), step_line(step));
    }
}

/// `patchbay apply <file|->`.
pub(crate) async fn apply(
    c: &PatchbayServiceClient,
    args: ApplyArgs,
    json: bool,
) -> eyre::Result<()> {
    let text = if args.file == "-" {
        std::io::read_to_string(std::io::stdin())?
    } else {
        std::fs::read_to_string(&args.file)
            .map_err(|e| eyre::eyre!("can't read {}: {e}", args.file))?
    };
    let mut req = patchbay::server::parse_batch(&text).map_err(|e| eyre::eyre!(e))?;
    if req.label.is_empty() {
        req.label = format!("batch {}", args.file);
    }
    req.origin = origin();
    req.allow_disruptive = args.allow_disruptive;
    req.skip_missing = args.skip_missing;
    submit(c, req, args.dry_run, json).await.map(drop)
}

/// `patchbay history`.
pub(crate) async fn history(c: &PatchbayServiceClient, limit: u32, json: bool) -> eyre::Result<()> {
    let entries = ok_or_msg(c.history(limit).await)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    if entries.is_empty() {
        println!("(no changes journaled yet)");
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    for e in &entries {
        print_entry(e, now);
    }
    Ok(())
}

fn print_entry(e: &JournalEntry, now: u64) {
    let state = if e.undone_by != 0 {
        format!("  [undone by #{}]", e.undone_by)
    } else {
        String::new()
    };
    println!(
        "#{:<5} {:>8}  {:<14} {}{state}",
        e.id,
        age(now.saturating_sub(e.at)),
        e.origin,
        e.summary
    );
    for line in e.changes.iter().take(8) {
        println!("         {line}");
    }
    if e.changes.len() > 8 {
        println!("         … {} more", e.changes.len().saturating_sub(8));
    }
}

/// `90` → `1m ago`.
fn age(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s ago"),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

/// `patchbay undo [N | --to <id>]`.
pub(crate) async fn undo(
    c: &PatchbayServiceClient,
    args: UndoArgs,
    json: bool,
) -> eyre::Result<()> {
    let target = match (args.to, args.count) {
        (Some(id), _) => UndoTarget::To(id),
        (None, n) => UndoTarget::Last(n.unwrap_or(1)),
    };
    let outcome = ok_or_msg(
        c.undo(UndoRequest {
            target,
            origin: origin(),
            allow_disruptive: args.allow_disruptive,
            dry_run: args.dry_run,
        })
        .await,
    )?;
    if args.dry_run {
        if json {
            println!("{}", serde_json::to_string_pretty(&outcome.plan)?);
        } else {
            print_plan(&outcome.plan, "dry run, nothing changed");
        }
        return refuse_if_blocked(outcome.plan).map(drop);
    }
    report(&outcome, json)?;
    if outcome.plan.is_blocked() {
        eyre::bail!(
            "undo refused: an inverse no longer applies (see BLOCKED above); nothing was changed"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_in_the_largest_whole_unit() {
        assert_eq!(age(5), "5s ago");
        assert_eq!(age(90), "1m ago");
        assert_eq!(age(7200), "2h ago");
        assert_eq!(age(200_000), "2d ago");
    }
}
