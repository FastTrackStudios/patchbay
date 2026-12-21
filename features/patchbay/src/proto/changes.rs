//! Changes as data: the operations a client asks the engine to perform,
//! the plan the engine computes for them, and the journal of what it
//! did.
//!
//! One shape serves three features:
//!
//! - **Dry run**: `plan_changes` returns a [`ChangePlan`], the exact
//!   links added/removed and values changed old → new, and touches
//!   nothing.
//! - **Batch writes**: `apply_changes` takes a [`ChangeRequest`] (many
//!   ops), re-plans it against the live rig, refuses if any step is
//!   [`StepStatus::Blocked`], executes the rest and records ONE
//!   [`JournalEntry`].
//! - **Undo**: every journal entry carries the inverse ops of what it
//!   changed. Undo plans those inverses like any other request, so an
//!   inverse that no longer applies (a node vanished, a device went
//!   offline) is refused with the reason instead of half-applied.
//!
//! Identity is names everywhere (`node.name`/`port.name`, device ids),
//! never `PipeWire` global ids, so a journal entry still means the same
//! thing after the graph is rebuilt.

use facet::Facet;
use serde::{Deserialize, Serialize};

use crate::proto::{DeviceChannel, DeviceParamValue, InputBus, NamedRoute, PresetLink};

/// One mutation of the rig.
#[repr(u8)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ChangeOp {
    /// Link an output port to an input port (by names).
    Connect { link: PresetLink },
    /// Remove the link between two ports (by names).
    Disconnect { link: PresetLink },
    /// Add or replace a named auto-connect route.
    SetRoute { route: NamedRoute },
    /// Remove a named route (the links it made stay).
    RemoveRoute { name: String },
    /// Set a display alias; an empty alias clears it.
    SetAlias { target: String, alias: String },
    /// Write one device param (`device` is any device addressing).
    SetDeviceParam {
        device: String,
        path: String,
        value: DeviceParamValue,
    },
    /// Patch `source` (or nothing) into a device router output.
    SetDeviceRoute {
        device: String,
        output: DeviceChannel,
        source: Option<DeviceChannel>,
    },
    /// Put an input bus's config back exactly (create it if missing).
    PutInputBus { bus: InputBus },
    /// Remove an input bus (config and live node).
    RemoveInputBus { name: String },
    /// Force the graph quantum; `0` clears the force.
    ForceQuantum { frames: u32 },
}

/// What a planned step would do.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    /// Differs from live; applying writes it.
    Change,
    /// Already what was asked; applying does nothing.
    Unchanged,
    /// Cannot apply, and it does not stop the rest (a preset link whose
    /// endpoints are absent, a disruptive snapshot param).
    Skipped,
    /// Cannot apply, and the whole request is refused because of it (a
    /// node that vanished, a disruptive write without
    /// `allow_disruptive`).
    Blocked,
}

/// One step of a [`ChangePlan`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct PlanStep {
    pub op: ChangeOp,
    pub status: StepStatus,
    /// What it touches, in words (`link REAPER:out1 → TF:in3`,
    /// `galaxy32 mixer/1/level`).
    pub summary: String,
    /// The live value now (display form; `unlinked`, `-12.0 dB`).
    pub before: String,
    /// The value after the step (display form).
    pub after: String,
    /// Why it is `Skipped` / `Blocked` (empty otherwise).
    pub reason: String,
    /// The ops that put this step back, in the order to apply them.
    /// Empty unless `status` is `Change`.
    pub inverse: Vec<ChangeOp>,
}

/// Everything a request would do, step by step, in request order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct ChangePlan {
    pub steps: Vec<PlanStep>,
}

impl ChangePlan {
    /// Steps with `status`.
    pub fn with(&self, status: StepStatus) -> impl DoubleEndedIterator<Item = &PlanStep> {
        self.steps.iter().filter(move |s| s.status == status)
    }

    /// Steps with `status`, counted.
    #[must_use]
    pub fn count(&self, status: StepStatus) -> usize {
        self.with(status).count()
    }

    /// Whether applying would be refused.
    #[must_use]
    pub fn is_blocked(&self) -> bool {
        self.count(StepStatus::Blocked) > 0
    }

    /// The ops that undo every `Change` step, newest first: the last
    /// change is put back first.
    #[must_use]
    pub fn inverse(&self) -> Vec<ChangeOp> {
        self.with(StepStatus::Change)
            .rev()
            .flat_map(|s| s.inverse.iter().cloned())
            .collect()
    }
}

/// A batch of ops to plan or apply.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct ChangeRequest {
    pub ops: Vec<ChangeOp>,
    /// The journal entry's summary (`batch rig.json`); empty = derived
    /// from the ops.
    #[serde(default)]
    #[facet(default)]
    pub label: String,
    /// Who asked (`cli:cody`, `app`); empty = `rpc`.
    #[serde(default)]
    #[facet(default)]
    pub origin: String,
    /// Disruptive device writes (clock, sample rate) are `Blocked`
    /// without it.
    #[serde(default)]
    #[facet(default)]
    pub allow_disruptive: bool,
    /// A link whose endpoints are not in the graph is `Skipped` instead
    /// of refusing the request (a preset over half a rig).
    #[serde(default)]
    #[facet(default)]
    pub skip_missing: bool,
}

/// What `apply_changes` / `undo` did.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, Facet)]
pub struct ChangeOutcome {
    /// The plan it executed (or refused, or only showed).
    pub plan: ChangePlan,
    /// Whether anything was executed. False for a dry run, a refused
    /// (blocked) plan and a plan with nothing to change.
    pub applied: bool,
    /// The journal entry recorded (0 = none).
    pub entry: u64,
    /// One line per `Change` step that failed while executing; the
    /// journal holds the inverses of the steps that succeeded only.
    pub failed: Vec<String>,
}

/// One recorded change: what was done, by whom, and how to put it back.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct JournalEntry {
    /// Increasing, never reused.
    pub id: u64,
    /// Unix seconds.
    pub at: u64,
    pub origin: String,
    pub summary: String,
    /// One line per change made (`summary: before → after`).
    pub changes: Vec<String>,
    /// The ops that revert this entry, in the order to apply them.
    pub inverse: Vec<ChangeOp>,
    /// The entries this one undid (empty for an ordinary change).
    #[serde(default)]
    #[facet(default)]
    pub undoes: Vec<u64>,
    /// The entry that undid this one (0 = still in effect).
    #[serde(default)]
    #[facet(default)]
    pub undone_by: u64,
}

/// Which entries `undo` reverts.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Facet)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum UndoTarget {
    /// The newest N entries still in effect (undo entries excluded).
    Last(u32),
    /// Every entry still in effect from this id up to the newest.
    To(u64),
}

/// An undo request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct UndoRequest {
    pub target: UndoTarget,
    pub origin: String,
    pub allow_disruptive: bool,
    /// Plan only: show what undo would do.
    pub dry_run: bool,
}

/// The step line a CLI or panel shows: `summary: before → after`, plus
/// the reason for a skipped or blocked step.
#[must_use]
pub fn step_line(step: &PlanStep) -> String {
    let change = if step.before == step.after {
        step.after.clone()
    } else {
        format!("{} → {}", step.before, step.after)
    };
    if step.reason.is_empty() {
        format!("{}: {change}", step.summary)
    } else {
        format!("{}: {change} ({})", step.summary, step.reason)
    }
}

/// A link in words: `node:port → node:port`.
#[must_use]
pub fn link_label(link: &PresetLink) -> String {
    format!(
        "{}:{} → {}:{}",
        link.output_node, link.output_port, link.input_node, link.input_port
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(n: u8) -> PresetLink {
        PresetLink {
            output_node: format!("out{n}"),
            output_port: "o".into(),
            input_node: format!("in{n}"),
            input_port: "i".into(),
        }
    }

    fn step(status: StepStatus, inverse: Vec<ChangeOp>) -> PlanStep {
        PlanStep {
            op: ChangeOp::ForceQuantum { frames: 0 },
            status,
            summary: String::new(),
            before: String::new(),
            after: String::new(),
            reason: String::new(),
            inverse,
        }
    }

    #[test]
    fn inverse_puts_the_last_change_back_first_and_skips_the_rest() {
        let plan = ChangePlan {
            steps: vec![
                step(
                    StepStatus::Change,
                    vec![ChangeOp::Disconnect { link: link(1) }],
                ),
                step(
                    StepStatus::Unchanged,
                    vec![ChangeOp::Disconnect { link: link(9) }],
                ),
                step(
                    StepStatus::Change,
                    vec![ChangeOp::Disconnect { link: link(2) }],
                ),
            ],
        };
        assert_eq!(
            plan.inverse(),
            vec![
                ChangeOp::Disconnect { link: link(2) },
                ChangeOp::Disconnect { link: link(1) },
            ]
        );
        assert!(!plan.is_blocked());
    }

    #[test]
    fn ops_read_as_json_documents() {
        let json = r#"[
            {"op":"connect","link":{"output_node":"a","output_port":"o","input_node":"b","input_port":"i"}},
            {"op":"set_device_param","device":"galaxy32","path":"mixer/1/level","value":{"type":"level","value":-6.0}},
            {"op":"force_quantum","frames":128}
        ]"#;
        let ops: Vec<ChangeOp> = serde_json::from_str(json).expect("valid ops");
        assert_eq!(ops.len(), 3);
        assert_eq!(ops[2], ChangeOp::ForceQuantum { frames: 128 });
    }

    #[test]
    fn a_step_line_shows_old_to_new_and_why() {
        let mut s = step(StepStatus::Blocked, Vec::new());
        s.summary = "galaxy32 clock/source".into();
        s.before = "Internal".into();
        s.after = "Word Clock".into();
        s.reason = "disruptive: pass --allow-disruptive".into();
        assert_eq!(
            step_line(&s),
            "galaxy32 clock/source: Internal → Word Clock (disruptive: pass --allow-disruptive)"
        );
    }
}
