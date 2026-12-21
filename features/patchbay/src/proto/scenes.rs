//! Rig scenes — one named state of the whole rig.
//!
//! The pieces of a studio's state are saved in separate places: links in
//! routing presets, auto-connect rules in named routes, recording slots
//! in input buses, console settings in device snapshots, the graph clock
//! in `pw-metadata` and a drop-in. A [`RigScene`] composes them: one name
//! that puts the clock, the devices, the buses, the routes and the links
//! back, in that order.
//!
//! A scene **references** what already has a store of its own (device
//! snapshots by name, a routing preset by name) and **holds** the rest
//! inline. Recall is always planned first ([`SceneReport`] with
//! `dry_run`), and writes only what differs.

use facet::Facet;
use serde::{Deserialize, Serialize};

use super::types::{BusSlot, ClockDefaults, InputBus, NamedRoute, PresetLink, SlotPair};

/// One part of a scene, in recall order: [`Self::ALL`] is the order
/// recall walks them.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum SceneSection {
    /// Graph quantum (live force) and the clock-defaults drop-in.
    Clock,
    /// One saved device snapshot per device.
    Devices,
    /// Input-bus slot names, bindings and stereo pairs.
    Buses,
    /// Named auto-connect routes.
    Routes,
    /// `PipeWire` links (a routing preset, by reference or inline).
    Links,
}

impl SceneSection {
    /// Every section, in the order recall applies them.
    pub const ALL: [Self; 5] = [
        Self::Clock,
        Self::Devices,
        Self::Buses,
        Self::Routes,
        Self::Links,
    ];

    /// The CLI / config word for the section.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Clock => "clock",
            Self::Devices => "devices",
            Self::Buses => "buses",
            Self::Routes => "routes",
            Self::Links => "links",
        }
    }

    /// Parse a section word (`links`, `devices`, …; `bus`/`route`/`link`/
    /// `device`/`quantum` are accepted too).
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "clock" | "quantum" => Some(Self::Clock),
            "devices" | "device" => Some(Self::Devices),
            "buses" | "bus" => Some(Self::Buses),
            "routes" | "route" => Some(Self::Routes),
            "links" | "link" => Some(Self::Links),
            _ => None,
        }
    }
}

impl std::fmt::Display for SceneSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ─── Persisted (the `scenes` section of patchbay.styx) ──────────────────
//
// No enums below this line: styx round-trips structs, strings, numbers,
// bools, lists and options, and these are hand-editable.

/// The graph clock part of a scene.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneClock {
    /// The live forced quantum (`clock.force-quantum`); `0` = automatic.
    #[serde(default)]
    #[facet(default)]
    pub force_quantum: u32,
    /// The clock-defaults drop-in (applied on the next `PipeWire`
    /// restart; recall never restarts it). Absent = leave it alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[facet(default, skip_serializing_if = Option::is_none)]
    pub defaults: Option<ClockDefaults>,
}

/// One device's part of a scene: a saved device snapshot, by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneDevice {
    /// Device id the snapshot restores to (informational; the snapshot
    /// itself names its device).
    pub device: String,
    /// Name of the `device_snapshots` entry.
    pub snapshot: String,
    /// The scene captured this snapshot itself (`<scene>@<device>`), so
    /// deleting the scene deletes it. False for a referenced snapshot.
    #[serde(default)]
    #[facet(default)]
    pub owned: bool,
}

/// One input bus's slot names, bindings and pairs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneBus {
    /// The bus's display name (must exist in config at recall).
    pub bus: String,
    #[serde(default)]
    #[facet(default)]
    pub slots: Vec<BusSlot>,
    #[serde(default)]
    #[facet(default)]
    pub pairs: Vec<SlotPair>,
}

impl SceneBus {
    /// The scene form of a configured bus.
    #[must_use]
    pub fn of(bus: &InputBus) -> Self {
        Self {
            bus: bus.name.clone(),
            slots: bus.slots.clone(),
            pairs: bus.pairs.clone(),
        }
    }
}

/// The links part of a scene.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneLinks {
    /// A routing preset to take the links from, resolved at recall.
    /// Empty = the inline `links`.
    #[serde(default)]
    #[facet(default)]
    pub preset: String,
    /// Inline links (when `preset` is empty).
    #[serde(default)]
    #[facet(default)]
    pub links: Vec<PresetLink>,
    /// Also remove live links the scene doesn't hold. Removing links is
    /// disruptive: recall only does it with `allow_disruptive`.
    #[serde(default)]
    #[facet(default)]
    pub exclusive: bool,
}

/// A named state of the whole rig, persisted in config (`scenes`).
///
/// Each part is optional: a scene saved `--no-links` has no `links`, and
/// recall leaves the graph's links alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct RigScene {
    /// Unique name (upsert key).
    pub name: String,
    #[serde(default)]
    #[facet(default)]
    pub description: String,
    /// Unix seconds at save.
    #[serde(default)]
    #[facet(default)]
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[facet(default, skip_serializing_if = Option::is_none)]
    pub clock: Option<SceneClock>,
    #[serde(default)]
    #[facet(default)]
    pub devices: Vec<SceneDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[facet(default, skip_serializing_if = Option::is_none)]
    pub buses: Option<Vec<SceneBus>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[facet(default, skip_serializing_if = Option::is_none)]
    pub routes: Option<Vec<NamedRoute>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[facet(default, skip_serializing_if = Option::is_none)]
    pub links: Option<SceneLinks>,
}

impl RigScene {
    /// The sections this scene holds, in recall order.
    #[must_use]
    pub fn sections(&self) -> Vec<SceneSection> {
        SceneSection::ALL
            .into_iter()
            .filter(|s| self.has(*s))
            .collect()
    }

    /// Whether the scene holds `section`.
    #[must_use]
    pub const fn has(&self, section: SceneSection) -> bool {
        match section {
            SceneSection::Clock => self.clock.is_some(),
            SceneSection::Devices => !self.devices.is_empty(),
            SceneSection::Buses => self.buses.is_some(),
            SceneSection::Routes => self.routes.is_some(),
            SceneSection::Links => self.links.is_some(),
        }
    }

    /// The listing form.
    #[must_use]
    pub fn info(&self) -> SceneInfo {
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        SceneInfo {
            name: self.name.clone(),
            description: self.description.clone(),
            created: self.created,
            sections: self.sections(),
            devices: self.devices.iter().map(|d| d.device.clone()).collect(),
            preset: self
                .links
                .as_ref()
                .map(|l| l.preset.clone())
                .unwrap_or_default(),
            links: count(self.links.as_ref().map_or(0, |l| l.links.len())),
            routes: count(self.routes.as_ref().map_or(0, Vec::len)),
            buses: count(self.buses.as_ref().map_or(0, Vec::len)),
        }
    }
}

// ─── Wire ───────────────────────────────────────────────────────────────

/// Listing entry for a saved scene.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneInfo {
    pub name: String,
    pub description: String,
    pub created: u64,
    pub sections: Vec<SceneSection>,
    /// Device ids with a snapshot in the scene.
    pub devices: Vec<String>,
    /// Routing preset the links come from (empty = inline).
    pub preset: String,
    /// Inline links.
    pub links: u32,
    pub routes: u32,
    pub buses: u32,
}

/// What `save_scene` captures.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneSave {
    pub name: String,
    pub description: String,
    /// Devices to capture a fresh snapshot of (any device addressing:
    /// `galaxy32`, `apollo`, an id). Saved as `<scene>@<device>`.
    pub capture: Vec<String>,
    /// Existing device snapshots to reference by name.
    pub snapshots: Vec<String>,
    /// Take the links from this routing preset (by reference) instead of
    /// capturing the live links inline.
    pub preset: String,
    /// Sections to leave out (`Devices` is out anyway when `capture` and
    /// `snapshots` are both empty).
    pub skip: Vec<SceneSection>,
    /// Save the links as exclusive (recall may remove links the scene
    /// doesn't hold, with `allow_disruptive`).
    pub exclusive: bool,
}

/// How to recall a scene.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneRecall {
    /// Only these sections (empty = every section the scene holds).
    pub only: Vec<SceneSection>,
    /// Plan only; write nothing (`scene diff`).
    pub dry_run: bool,
    /// Also change disruptive things: device params flagged disruptive
    /// (phantom power, hard mutes, line-out master, …) and link removal.
    pub allow_disruptive: bool,
}

/// One thing a recall changes (or would, or couldn't).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum SceneChangeStatus {
    /// Differs from live; would be written (dry run, or not reached).
    Planned,
    /// Written.
    Applied,
    /// Write attempted and refused (see `error`).
    Failed,
    /// Disruptive; needs `allow_disruptive`.
    SkippedDisruptive,
    /// Read-only on the live device.
    SkippedReadOnly,
    /// The live rig has no such thing (device param, port, bus).
    SkippedMissing,
}

impl SceneChangeStatus {
    /// How the CLI and UI mark a change.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Planned => "~",
            Self::Applied => "✓",
            Self::Failed => "✗",
            Self::SkippedDisruptive => "skipped (disruptive)",
            Self::SkippedReadOnly => "skipped (read-only)",
            Self::SkippedMissing => "skipped (missing)",
        }
    }
}

/// One line of a section's diff: `item` goes from `current` to `target`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneChange {
    /// What changes: `quantum`, `galaxy32 mixer/1/strip/3/level`,
    /// `Studio Inputs/3`, a route name, `REAPER:out1 → TF:in_1`.
    pub item: String,
    /// Live value, display form (`(none)` when absent).
    pub current: String,
    /// Scene value, display form.
    pub target: String,
    pub status: SceneChangeStatus,
    /// Error text for `Failed` (empty otherwise).
    pub error: String,
}

/// Where a section ended up.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Facet)]
#[serde(rename_all = "snake_case")]
pub enum SceneSectionState {
    /// Nothing to write (skipped items may still be listed).
    Unchanged,
    /// Changes planned (dry run).
    Planned,
    /// Every planned change written.
    Applied,
    /// A write failed, or the section couldn't be planned: recall
    /// stopped here.
    Failed,
    /// Not run: an earlier section failed.
    NotRun,
}

impl SceneSectionState {
    /// How the CLI and UI name the state.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Planned => "would change",
            Self::Applied => "applied",
            Self::Failed => "FAILED",
            Self::NotRun => "not run",
        }
    }
}

/// One section of a [`SceneReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneSectionReport {
    pub section: SceneSection,
    pub state: SceneSectionState,
    /// Items already equal to live (not listed).
    pub unchanged: u32,
    pub changes: Vec<SceneChange>,
    /// Why the section failed as a whole (no snapshot, device offline,
    /// engine down); empty otherwise.
    pub error: String,
    /// Something the user should know (`clock defaults apply on the next
    /// PipeWire restart`); empty otherwise.
    pub note: String,
}

impl SceneSectionReport {
    /// Changes with `status`.
    #[must_use]
    pub fn count(&self, status: SceneChangeStatus) -> usize {
        self.changes.iter().filter(|c| c.status == status).count()
    }
}

/// Outcome of `recall_scene` (or its plan, with `dry_run`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Facet)]
pub struct SceneReport {
    pub scene: String,
    pub dry_run: bool,
    /// Every selected section the scene holds, in recall order.
    pub sections: Vec<SceneSectionReport>,
}

impl SceneReport {
    /// The section recall stopped at, if one failed.
    #[must_use]
    pub fn failed(&self) -> Option<&SceneSectionReport> {
        self.sections
            .iter()
            .find(|s| s.state == SceneSectionState::Failed)
    }

    /// Sections fully written before recall finished or stopped.
    #[must_use]
    pub fn applied(&self) -> Vec<SceneSection> {
        self.sections
            .iter()
            .filter(|s| s.state == SceneSectionState::Applied)
            .map(|s| s.section)
            .collect()
    }

    /// Changes with `status`, across every section.
    #[must_use]
    pub fn count(&self, status: SceneChangeStatus) -> usize {
        self.sections.iter().map(|s| s.count(status)).sum()
    }
}
