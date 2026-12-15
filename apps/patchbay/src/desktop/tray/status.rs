//! What the tray shows: the engine's state as plain data, and the words,
//! icon and attention flag made from it. No D-Bus, no engine: the poller
//! fills a [`Status`], the tray item draws it.

use patchbay::proto::{ClockInfo, DeviceLinkState, DeviceSummary};
use patchbay::report::HealthReport;

/// The quanta the tray offers; `0` is automatic.
pub const QUANTA: [u32; 5] = [64, 128, 256, 512, 0];

/// The engine, as the tray last saw it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Engine {
    /// Not asked yet.
    #[default]
    Unknown,
    /// Nothing answers; why.
    Offline(String),
    /// Joined.
    Online,
}

/// The last health check's findings, counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Health {
    pub ok: bool,
    pub errors: usize,
    pub warnings: usize,
}

impl Health {
    /// Counts a report's findings (info-level ones are not counted).
    #[must_use]
    pub fn of(report: &HealthReport) -> Self {
        let count = |severity: &str| {
            report
                .issues
                .iter()
                .filter(|i| i.severity == severity)
                .count()
        };
        Self {
            ok: report.ok,
            errors: count("error"),
            warnings: count("warning"),
        }
    }
}

/// Which health check the tray shows. A failing check is shown only once
/// a second check, soon after, fails too: one Dante scan that misses a
/// device's ARC answer (it happens on a first scan) is not worth the
/// person's attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HealthGate {
    shown: Option<Health>,
    /// A failing check is waiting for its confirmation.
    unconfirmed: bool,
}

impl HealthGate {
    /// The check to show.
    #[must_use]
    pub const fn shown(&self) -> Option<Health> {
        self.shown
    }

    /// Takes a check's result; true when the next check should come soon
    /// (to confirm a failure).
    pub fn heard(&mut self, health: Health) -> bool {
        let confirmed = health.ok || self.unconfirmed || self.shown.is_some_and(|s| !s.ok);
        if confirmed {
            self.shown = Some(health);
            self.unconfirmed = false;
            false
        } else {
            self.unconfirmed = true;
            true
        }
    }

    /// The engine went away: start over.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// A managed unit the tray can restart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub unit: String,
    pub label: String,
}

/// Everything the tray draws.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Status {
    pub engine: Engine,
    pub clock: Option<ClockInfo>,
    /// Devices online, and configured (disabled ones left out).
    pub devices: Option<(usize, usize)>,
    pub health: Option<Health>,
    /// The present managed units, in the engine's order.
    pub units: Vec<Unit>,
}

/// Devices online out of those that should be (disabled ones left out).
#[must_use]
pub fn devices_online(devices: &[DeviceSummary]) -> (usize, usize) {
    let wanted = devices
        .iter()
        .filter(|d| d.state != DeviceLinkState::Disabled);
    let total = wanted.clone().count();
    let online = wanted
        .filter(|d| d.state == DeviceLinkState::Online)
        .count();
    (online, total)
}

impl Status {
    /// Whether the person should look: the engine is offline, or the last
    /// health check found an error.
    #[must_use]
    pub fn needs_attention(&self) -> bool {
        match self.engine {
            Engine::Offline(_) => true,
            Engine::Unknown => false,
            Engine::Online => self.health.is_some_and(|h| !h.ok),
        }
    }

    /// The tray icon's freedesktop name.
    #[must_use]
    pub fn icon(&self) -> &'static str {
        if self.needs_attention() {
            "dialog-warning"
        } else {
            "audio-card"
        }
    }

    /// The health line.
    #[must_use]
    pub fn health_line(&self) -> String {
        match (&self.engine, self.health) {
            (Engine::Unknown, _) => "Engine: connecting…".to_owned(),
            (Engine::Offline(_), _) => "Engine offline (retrying)".to_owned(),
            (Engine::Online, None) => "Health: checking…".to_owned(),
            (Engine::Online, Some(h)) if h.ok && h.warnings == 0 => "Health: OK".to_owned(),
            (Engine::Online, Some(h)) if h.ok => {
                format!("Health: OK ({})", plural(h.warnings, "warning"))
            }
            (Engine::Online, Some(h)) => {
                format!("Health: attention ({})", plural(h.errors, "error"))
            }
        }
    }

    /// The graph clock's line, once known.
    #[must_use]
    pub fn clock_line(&self) -> Option<String> {
        let clock = self.clock.as_ref()?;
        let forced = if clock.force_quantum == 0 {
            ""
        } else {
            " (forced)"
        };
        Some(format!(
            "Graph: {} @ {} Hz{forced}",
            clock.quantum, clock.rate
        ))
    }

    /// The devices' line, once known.
    #[must_use]
    pub fn devices_line(&self) -> Option<String> {
        let (online, total) = self.devices?;
        Some(if total == 0 {
            "Devices: none configured".to_owned()
        } else {
            format!("Devices: {online}/{total} online")
        })
    }

    /// Every status line, in the menu's order.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.health_line()];
        if self.engine == Engine::Online {
            lines.extend(self.clock_line());
            lines.extend(self.devices_line());
        }
        lines
    }

    /// The tooltip's text: every line; why the engine is offline.
    #[must_use]
    pub fn tooltip(&self) -> String {
        let mut lines = self.lines();
        if let Engine::Offline(why) = &self.engine {
            lines.push(why.clone());
        }
        lines.join("\n")
    }

    /// Which of [`QUANTA`] is the graph's choice now (automatic when not
    /// forced); none when the clock is unknown or forced to another value.
    #[must_use]
    pub fn quantum_choice(&self) -> Option<usize> {
        let forced = self.clock.as_ref()?.force_quantum;
        QUANTA.iter().position(|q| *q == forced)
    }
}

/// A quantum's menu label.
#[must_use]
pub fn quantum_label(frames: u32) -> String {
    if frames == 0 {
        "Auto".to_owned()
    } else {
        frames.to_string()
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clock(quantum: u32, force: u32) -> ClockInfo {
        ClockInfo {
            rate: 48_000,
            quantum,
            force_quantum: force,
            force_rate: 0,
            min_quantum: 32,
            max_quantum: 2048,
        }
    }

    fn device(state: DeviceLinkState) -> DeviceSummary {
        DeviceSummary {
            id: String::new(),
            name: "x".to_owned(),
            kind: "k".to_owned(),
            vendor: String::new(),
            model: String::new(),
            serial: String::new(),
            firmware: String::new(),
            transport: String::new(),
            state,
            error: String::new(),
        }
    }

    fn online(health: Option<Health>) -> Status {
        Status {
            engine: Engine::Online,
            clock: Some(clock(128, 0)),
            devices: Some((2, 3)),
            health,
            units: Vec::new(),
        }
    }

    #[test]
    fn offline_needs_attention_and_says_so() {
        let s = Status {
            engine: Engine::Offline("refused".to_owned()),
            ..Status::default()
        };
        assert!(s.needs_attention());
        assert_eq!(s.icon(), "dialog-warning");
        assert_eq!(s.lines(), vec!["Engine offline (retrying)".to_owned()]);
        assert!(s.tooltip().ends_with("refused"));
    }

    #[test]
    fn healthy_engine_lines() {
        let s = online(Some(Health {
            ok: true,
            errors: 0,
            warnings: 0,
        }));
        assert!(!s.needs_attention());
        assert_eq!(s.icon(), "audio-card");
        assert_eq!(
            s.lines(),
            vec![
                "Health: OK".to_owned(),
                "Graph: 128 @ 48000 Hz".to_owned(),
                "Devices: 2/3 online".to_owned(),
            ]
        );
    }

    #[test]
    fn errors_need_attention_warnings_do_not() {
        let warned = online(Some(Health {
            ok: true,
            errors: 0,
            warnings: 1,
        }));
        assert!(!warned.needs_attention());
        assert_eq!(warned.health_line(), "Health: OK (1 warning)");
        let failing = online(Some(Health {
            ok: false,
            errors: 2,
            warnings: 0,
        }));
        assert!(failing.needs_attention());
        assert_eq!(failing.health_line(), "Health: attention (2 errors)");
    }

    #[test]
    fn quantum_choice_follows_the_forced_value() {
        let mut s = online(None);
        assert_eq!(s.quantum_choice(), Some(4), "not forced is Auto");
        s.clock = Some(clock(256, 256));
        assert_eq!(s.quantum_choice(), Some(2));
        assert_eq!(
            s.clock_line().as_deref(),
            Some("Graph: 256 @ 48000 Hz (forced)")
        );
        s.clock = Some(clock(1024, 1024));
        assert_eq!(s.quantum_choice(), None, "a value the menu does not offer");
        assert_eq!(quantum_label(0), "Auto");
        assert_eq!(quantum_label(64), "64");
    }

    #[test]
    fn one_failing_check_waits_for_a_second() {
        let ok = Health {
            ok: true,
            errors: 0,
            warnings: 0,
        };
        let bad = Health {
            ok: false,
            errors: 1,
            warnings: 0,
        };
        let mut gate = HealthGate::default();
        assert!(gate.heard(bad), "a first failure asks for a recheck");
        assert_eq!(gate.shown(), None);
        assert!(!gate.heard(ok), "it passed: nothing to show");
        assert_eq!(gate.shown(), Some(ok));
        assert!(gate.heard(bad));
        assert_eq!(gate.shown(), Some(ok), "still showing the good one");
        assert!(!gate.heard(bad), "confirmed");
        assert_eq!(gate.shown(), Some(bad));
        assert!(!gate.heard(bad), "already showing a failure: no recheck");
        gate.reset();
        assert_eq!(gate.shown(), None);
    }

    #[test]
    fn disabled_devices_are_not_counted() {
        let devices = [
            device(DeviceLinkState::Online),
            device(DeviceLinkState::Offline),
            device(DeviceLinkState::Disabled),
        ];
        assert_eq!(devices_online(&devices), (1, 2));
        let s = Status {
            devices: Some((0, 0)),
            ..online(None)
        };
        assert_eq!(
            s.devices_line().as_deref(),
            Some("Devices: none configured")
        );
    }
}
