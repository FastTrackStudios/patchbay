//! Rig-wide views over every device family: the clock and latency
//! picture, the Dante subscription cleanup plan, and the recovery
//! supervisor's state. Read by `patchbay clock`, `patchbay dante
//! subscriptions …`, `patchbay recovery` and `patchbay health`.

use facet::Facet;
use serde::{Deserialize, Serialize};

use crate::proto::ClockInfo;

/// How bad a finding is.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    /// The word `patchbay health` uses (`info` / `warning` / `error`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// One finding about the rig's clock or a device's recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct RigFinding {
    pub severity: Severity,
    /// Stable `snake_case` tag (`rate_mismatch`, `device_not_locked`, …).
    pub code: String,
    /// What it is about (a device name, `pipewire`, a unit).
    pub target: String,
    pub detail: String,
    /// What to do about it, when there is something to do.
    pub remediation: Option<String>,
}

// ─── Clock and latency ──────────────────────────────────────────────────

/// One device's clock as its family reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DeviceClock {
    /// Config entry name (`galaxy32`) or, for a Dante device, its Dante
    /// name (`Galaxy32`).
    pub device: String,
    /// The family's config kind (`antelope-galaxy32`, `dante`).
    pub kind: String,
    /// Link state of the device (`online`, `offline`, …).
    pub state: String,
    /// The sync source as the device names it (`INTERNAL`, `Word Clock`,
    /// `DANTE`); `None` when the family doesn't report one.
    pub sync_source: Option<String>,
    /// Whether the source is the device's own oscillator.
    pub internal: bool,
    /// Lock to the sync source; `None` when not reported. A device on its
    /// internal clock has nothing to lock to.
    pub locked: Option<bool>,
    /// Lock transitions seen in the recent sampling window.
    pub lock_changes: u32,
    /// Sample rate in Hz (measured where the device measures it).
    pub sample_rate: Option<u32>,
    /// Device-side buffer (frames), when the family reports it.
    pub buffer_frames: Option<u32>,
    /// Network receive latency in µs (Dante).
    pub network_latency_us: Option<u32>,
    /// PTP role on the Dante network (`leader`, `follower`) where a source
    /// for it exists; `None` otherwise.
    pub ptp_role: Option<String>,
    /// Reached through another host's daemon (`tcp 192.168.1.248:…`): not
    /// in this machine's clock domain, so left out of its warnings.
    pub remote: bool,
}

/// One ALSA-backed `PipeWire` node's buffering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct NodeLatency {
    /// `node.name`.
    pub node: String,
    /// The ALSA card id (`Galaxy32`, `x16D`).
    pub card: String,
    /// `alsa.driver_name` (`snd_galaxy`, `ua_apollo`).
    pub driver: String,
    /// `capture` or `playback`.
    pub direction: String,
    /// `clock.name`: nodes sharing one are assumed to share a clock.
    pub clock_name: String,
    /// `api.alsa.period-size` (frames), `0` when unset.
    pub period_frames: u32,
    /// `api.alsa.period-num`, `0` when unset.
    pub periods: u32,
    /// `api.alsa.headroom` (frames).
    pub headroom_frames: u32,
    /// Latency the node reports through its `Latency` param (frames).
    pub reported_frames: u32,
    /// Whether this node drives the graph.
    pub driver_node: bool,
}

/// `patchbay clock`: the whole rig's clock and latency.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Facet)]
pub struct ClockReport {
    /// The device every other one should follow (the one on its internal
    /// clock that drives the graph), when one can be named.
    pub master: Option<String>,
    /// `PipeWire`'s graph clock.
    pub graph: ClockInfo,
    /// The graph's period at its rate, in µs (`quantum / rate`).
    pub graph_period_us: u32,
    pub devices: Vec<DeviceClock>,
    pub nodes: Vec<NodeLatency>,
    pub findings: Vec<RigFinding>,
}

// ─── Dante subscription cleanup ─────────────────────────────────────────

/// Which receive subscriptions a prune selects.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DantePruneFilter {
    /// Only subscriptions whose source device or channel is gone. Implied
    /// when `to` is empty.
    pub stale: bool,
    /// Only subscriptions to this transmitting device (case-insensitive;
    /// empty = any).
    pub to: String,
}

/// Why a subscription is selected.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum PruneReason {
    /// The source device answered no discovery.
    TxDeviceMissing,
    /// The source device is there but has no channel of that name.
    TxChannelMissing,
    /// Selected by `--to` alone; the source looks present.
    Requested,
}

/// One receive subscription a prune would remove.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct PruneCandidate {
    pub rx_device: String,
    pub rx_channel: u32,
    /// The receive channel's name.
    pub rx_name: String,
    pub tx_device: String,
    pub tx_channel: String,
    /// ARC subscription status code.
    pub status: u32,
    pub reason: PruneReason,
}

/// What `dante subscriptions prune` would remove.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DantePrunePlan {
    pub candidates: Vec<PruneCandidate>,
    /// Devices discovered in the scan the plan is based on.
    pub devices: Vec<String>,
    /// Things the plan deliberately left alone, and why.
    pub notes: Vec<String>,
}

/// What a removal did, read back from the device afterwards.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct DanteRemoveReport {
    pub rx_device: String,
    /// The channels the removal was sent for.
    pub requested: Vec<u32>,
    /// The channels still subscribed when the device was read back
    /// (empty = every removal took).
    pub still_subscribed: Vec<u32>,
    /// ARC requests sent (channels are batched).
    pub requests: u32,
}

// ─── Recovery supervisor ────────────────────────────────────────────────

/// Recovery policy, saved in the patchbay config (`recovery`). Every
/// field's zero value means the built-in default, so an absent section
/// is recovery on with the default policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct RecoveryConfig {
    /// Turn the supervisor off entirely.
    #[serde(default)]
    #[facet(default)]
    pub disabled: bool,
    /// Families it leaves alone (`antelope`, `apollo`, `yamaha-tf`).
    #[serde(default)]
    #[facet(default)]
    pub opt_out: Vec<String>,
    /// Restarts allowed per window (0 = 5).
    #[serde(default)]
    #[facet(default)]
    pub max_attempts: u32,
    /// The window, in seconds (0 = 1800).
    #[serde(default)]
    #[facet(default)]
    pub window_secs: u32,
    /// First backoff, in seconds; doubles per attempt (0 = 15).
    #[serde(default)]
    #[facet(default)]
    pub backoff_secs: u32,
}

/// What the supervisor did once.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    /// Restarted the family's managed user unit.
    RestartUnit,
    /// The fix needs root; the record carries the command.
    NeedsRoot,
    /// Nothing on this machine can bring it back (a network device).
    ReportOnly,
    /// Out of attempts for this window.
    GaveUp,
    /// The family came back.
    Recovered,
}

/// One entry of the recovery log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct RecoveryRecord {
    /// Unix seconds.
    pub at: u64,
    pub family: String,
    pub action: RecoveryAction,
    /// The unit acted on, empty when none.
    pub unit: String,
    /// What was seen, what was done and how it went.
    pub detail: String,
    /// Whether the action itself succeeded (a restart that systemctl
    /// accepted; always true for reports).
    pub ok: bool,
    /// Anything a person has to do now (the root command, reopening a
    /// GUI that does not reconnect).
    pub follow_up: Option<String>,
}

/// One supervised family's current state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct RecoveryTarget {
    pub family: String,
    /// The managed unit it restarts, empty when none.
    pub unit: String,
    /// `healthy`, `offline`, `backing_off`, `gave_up`, `needs_root`,
    /// `report_only`, `opted_out`, `absent`.
    pub state: String,
    /// What is wrong, empty when healthy.
    pub problem: String,
    /// Restarts in the current window.
    pub attempts: u32,
    /// Unix seconds of the next allowed restart, `0` when none pending.
    pub next_attempt_at: u64,
}

/// `patchbay recovery status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct RecoveryStatus {
    /// The supervisor loop runs in this engine (only the served engine
    /// runs one).
    pub running: bool,
    pub config: RecoveryConfig,
    pub targets: Vec<RecoveryTarget>,
    /// Newest last.
    pub log: Vec<RecoveryRecord>,
    pub findings: Vec<RigFinding>,
}
