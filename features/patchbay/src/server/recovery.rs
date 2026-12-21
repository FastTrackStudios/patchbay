//! The recovery supervisor: when a device family goes offline because the
//! user unit behind it died (the Antelope Manager Server, the UA mixer
//! daemon), restart that unit with exponential backoff and a cap per
//! window, and record every attempt. What needs root (a missing
//! `/dev/galaxy0` means the kernel driver) is only reported, with the
//! exact command; a network device (the TF) is only reported.
//!
//! The decisions are honest: [`Book::observe`] takes what was sensed and
//! the time and returns the restarts to run. The engine's loop
//! ([`crate::server::PatchbayBackend::start_recovery`]) senses, runs the
//! restarts and hands back the results.

use std::collections::{BTreeMap, VecDeque};

use crate::proto::{
    DeviceLinkState, DeviceSummary, RecoveryAction, RecoveryConfig, RecoveryRecord, RecoveryStatus,
    RecoveryTarget, RigFinding, ServiceStatus, Severity,
};

/// How often the engine's loop looks.
pub const TICK_SECS: u64 = 10;
/// How long after the engine starts before the first look: the hub is
/// still connecting everything at boot.
pub const STARTUP_DELAY_SECS: u64 = 30;
/// A problem must last this long before the first restart: the hub
/// reconnects a blip on its own.
const GRACE_SECS: u64 = 20;
/// Records kept.
const LOG_LEN: usize = 50;
/// The longest backoff, whatever the attempt count.
const MAX_BACKOFF_SECS: u64 = 600;

const DEFAULT_MAX_ATTEMPTS: u32 = 5;
const DEFAULT_WINDOW_SECS: u32 = 1800;
const DEFAULT_BACKOFF_SECS: u32 = 15;

/// One supervised family: what it is called, which devices are its, the
/// unit that serves them and what can only be reported.
#[derive(Debug)]
pub struct Target {
    /// The name in the config's `opt_out` and the records.
    pub family: &'static str,
    /// Device config kinds that belong to it.
    pub kinds: &'static [&'static str],
    /// The managed user unit to restart (must be in `units::MANAGED_UNITS`).
    pub unit: Option<&'static str>,
    /// The device node its kernel driver creates.
    pub device_node: Option<&'static str>,
    /// What to run, as root, when the device node is missing.
    pub root_fix: Option<&'static str>,
    /// What a person must do after a restart.
    pub after_restart: Option<&'static str>,
    /// What a person can do when there is nothing to restart.
    pub report_hint: Option<&'static str>,
    /// The local port the unit serves its devices on, when one unit is
    /// one of several of a family (open-apollo runs a daemon per Apollo
    /// at 4710, 4810, …). Only a device whose transport names this port
    /// is the unit's: an offline Twin must never restart the x16D's
    /// daemon. A device with no transport yet (never found) is no one's.
    pub port: Option<u16>,
}

/// The families this machine's units can bring back.
pub const TARGETS: &[Target] = &[
    Target {
        family: "antelope",
        kinds: &["antelope-galaxy32"],
        unit: Some("antelope-manager-server.service"),
        device_node: Some("/dev/galaxy0"),
        root_fix: Some("sudo modprobe -r snd_galaxy && sudo modprobe snd_galaxy"),
        after_restart: Some(
            "the Antelope panel does not reconnect to a restarted Manager Server: close and reopen it",
        ),
        report_hint: None,
        port: None,
    },
    Target {
        family: "apollo",
        kinds: &["uaudio-apollo"],
        unit: Some("ua-mixer-daemon.service"),
        device_node: Some("/dev/ua_apollo0"),
        root_fix: Some("sudo modprobe -r ua_apollo && sudo modprobe ua_apollo"),
        after_restart: None,
        report_hint: None,
        port: Some(4710),
    },
    Target {
        family: "apollo-1",
        kinds: &["uaudio-apollo"],
        unit: Some("ua-mixer-daemon@1.service"),
        device_node: Some("/dev/ua_apollo1"),
        root_fix: Some(
            "check the Apollo's power and Thunderbolt link (boltctl list), then sudo modprobe -r ua_apollo && sudo modprobe ua_apollo",
        ),
        after_restart: None,
        report_hint: None,
        port: Some(4810),
    },
    Target {
        family: "yamaha-tf",
        kinds: &["yamaha-tf"],
        unit: None,
        device_node: None,
        root_fix: None,
        after_restart: None,
        report_hint: Some("check the TF's power and its network link (RCP, tcp 49280)"),
        port: None,
    },
];

/// The policy with the config's zeros filled in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub max_attempts: u32,
    pub window_secs: u64,
    pub backoff_secs: u64,
}

impl Policy {
    #[must_use]
    pub fn from_config(config: &RecoveryConfig) -> Self {
        let or = |v: u32, default: u32| if v == 0 { default } else { v };
        Self {
            max_attempts: or(config.max_attempts, DEFAULT_MAX_ATTEMPTS),
            window_secs: u64::from(or(config.window_secs, DEFAULT_WINDOW_SECS)),
            backoff_secs: u64::from(or(config.backoff_secs, DEFAULT_BACKOFF_SECS)),
        }
    }

    /// The wait before restart number `n + 1`, given `n` restarts in the
    /// window: the base, doubled per restart, capped.
    #[must_use]
    fn backoff(self, n: u32) -> u64 {
        let factor = 1u64.checked_shl(n).unwrap_or(u64::MAX);
        self.backoff_secs
            .saturating_mul(factor)
            .min(MAX_BACKOFF_SECS)
    }
}

/// What was sensed on the host for one tick.
#[derive(Debug, Clone, Default)]
pub struct HostSense {
    /// Every managed unit's status.
    pub units: Vec<ServiceStatus>,
    /// Device node → whether it exists.
    pub nodes: BTreeMap<&'static str, bool>,
}

/// Sense the host: managed units (one `systemctl show`) and the targets'
/// device nodes. Blocking.
#[must_use]
pub fn sense_host() -> HostSense {
    HostSense {
        units: crate::server::units::status_all(),
        nodes: TARGETS
            .iter()
            .filter_map(|t| t.device_node)
            .map(|node| (node, std::path::Path::new(node).exists()))
            .collect(),
    }
}

/// What is wrong with one target right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// Nothing configured or installed for it here.
    Absent,
    /// The kernel driver's device node is missing (root).
    NodeMissing(&'static str),
    /// The unit is installed but not running.
    UnitDown(String),
    /// These devices are offline.
    Offline(Vec<String>),
}

impl Problem {
    fn words(&self) -> String {
        match self {
            Self::Absent => String::new(),
            Self::NodeMissing(node) => {
                format!("{node} is missing (the kernel driver is not bound)")
            }
            Self::UnitDown(state) => format!("the unit is {state}"),
            Self::Offline(names) => format!("{} offline", names.join(", ")),
        }
    }
}

/// This machine's devices of `target`: devices reached through another
/// host's daemon are that host's to recover.
fn devices_of<'a>(target: &Target, devices: &'a [DeviceSummary]) -> Vec<&'a DeviceSummary> {
    devices
        .iter()
        .filter(|d| target.kinds.contains(&d.kind.as_str()))
        .filter(|d| target.unit.is_none() || !via_other_host(&d.transport))
        .filter(|d| target.port.is_none_or(|port| on_port(&d.transport, port)))
        .collect()
}

/// The transport names `port` (`tcp 127.0.0.1:4810 via …`).
fn on_port(transport: &str, port: u16) -> bool {
    transport
        .split_whitespace()
        .filter_map(|word| word.rsplit_once(':'))
        .any(|(_, p)| p.parse::<u16>().ok() == Some(port))
}

/// A transport naming a non-loopback address behind a local daemon's
/// protocol (`tcp 192.168.1.248:4710 via UA Mixer Engine`).
fn via_other_host(transport: &str) -> bool {
    transport
        .split_whitespace()
        .filter_map(|word| word.rsplit_once(':').map(|(host, _)| host))
        .filter_map(|host| host.parse::<std::net::IpAddr>().ok())
        .any(|ip| !ip.is_loopback())
}

/// The target's problem, or `None` when it is healthy.
#[must_use]
pub fn diagnose(target: &Target, devices: &[DeviceSummary], host: &HostSense) -> Option<Problem> {
    let mine = devices_of(target, devices);
    let unit = target
        .unit
        .and_then(|u| host.units.iter().find(|s| s.unit == u))
        .filter(|s| s.present);
    if mine.is_empty() && unit.is_none() {
        return Some(Problem::Absent);
    }
    if let Some(node) = target
        .device_node
        .filter(|n| host.nodes.get(n) == Some(&false))
    {
        return Some(Problem::NodeMissing(node));
    }
    if let Some(unit) =
        unit.filter(|u| !matches!(u.state.as_str(), "active" | "activating" | "reloading"))
    {
        return Some(Problem::UnitDown(format!(
            "{}/{}",
            unit.state, unit.sub_state
        )));
    }
    let offline: Vec<String> = mine
        .iter()
        .filter(|d| {
            matches!(
                d.state,
                DeviceLinkState::Offline | DeviceLinkState::NotFound
            )
        })
        .map(|d| d.name.clone())
        .collect();
    (!offline.is_empty()).then_some(Problem::Offline(offline))
}

/// One target's history.
#[derive(Debug, Clone, Default)]
struct TargetState {
    /// When the current problem was first seen.
    since: Option<u64>,
    /// Restarts in the window, oldest first.
    attempts: VecDeque<u64>,
    /// The current outage was already reported (root, report-only, gave up).
    reported: bool,
    /// Something was done about the current outage.
    acted: bool,
    /// What the last look found.
    problem: Option<Problem>,
}

impl TargetState {
    fn attempt_count(&self) -> u32 {
        u32::try_from(self.attempts.len()).unwrap_or(u32::MAX)
    }

    /// The earliest time the next restart may run.
    fn next_attempt(&self, policy: Policy) -> u64 {
        let since = self.since.unwrap_or(0).saturating_add(GRACE_SECS);
        self.attempts.back().map_or(since, |last| {
            let n = self.attempt_count().saturating_sub(1);
            last.saturating_add(policy.backoff(n)).max(since)
        })
    }

    fn forget_before(&mut self, cutoff: u64) {
        while self.attempts.front().is_some_and(|at| *at < cutoff) {
            self.attempts.pop_front();
        }
    }
}

/// A restart the loop should run now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restart {
    pub family: &'static str,
    pub unit: &'static str,
    /// What was wrong.
    pub problem: String,
    pub follow_up: Option<&'static str>,
}

/// Everything the supervisor knows.
#[derive(Debug, Default)]
pub struct Book {
    targets: BTreeMap<&'static str, TargetState>,
    log: VecDeque<RecoveryRecord>,
    running: bool,
}

impl Book {
    /// The engine's loop runs.
    pub const fn set_running(&mut self) {
        self.running = true;
    }

    fn push(&mut self, record: RecoveryRecord) {
        self.log.push_back(record);
        while self.log.len() > LOG_LEN {
            self.log.pop_front();
        }
    }

    /// Take one look: update every target from what was sensed at `now`
    /// (unix seconds) and return the restarts to run. Reports are recorded
    /// here; restarts are recorded by [`Self::finish`].
    pub fn observe(
        &mut self,
        config: &RecoveryConfig,
        devices: &[DeviceSummary],
        host: &HostSense,
        now: u64,
    ) -> Vec<Restart> {
        let policy = Policy::from_config(config);
        TARGETS
            .iter()
            .filter_map(|target| {
                let problem = diagnose(target, devices, host);
                let opted_out = config.disabled || opted_out(config, target.family);
                self.step(target, problem, opted_out, policy, now)
            })
            .collect()
    }

    fn step(
        &mut self,
        target: &'static Target,
        problem: Option<Problem>,
        opted_out: bool,
        policy: Policy,
        now: u64,
    ) -> Option<Restart> {
        let state = self.targets.entry(target.family).or_default();
        state.forget_before(now.saturating_sub(policy.window_secs));
        state.problem.clone_from(&problem);
        let problem = match problem {
            None | Some(Problem::Absent) => {
                let came_back = state.acted && problem.is_none();
                state.since = None;
                state.reported = false;
                state.acted = false;
                if came_back {
                    self.push(record(
                        target,
                        RecoveryAction::Recovered,
                        now,
                        "back online".to_owned(),
                        None,
                    ));
                }
                return None;
            }
            Some(problem) => problem,
        };
        let since = *state.since.get_or_insert(now);
        if opted_out || now.saturating_sub(since) < GRACE_SECS {
            return None;
        }
        let report = match (&problem, target.unit) {
            (Problem::NodeMissing(_), _) => Some((RecoveryAction::NeedsRoot, target.root_fix)),
            (_, None) => Some((RecoveryAction::ReportOnly, target.report_hint)),
            _ if state.attempt_count() >= policy.max_attempts => {
                Some((RecoveryAction::GaveUp, target.root_fix))
            }
            _ => None,
        };
        if let Some((action, follow_up)) = report {
            if !state.reported {
                state.reported = true;
                state.acted = true;
                let detail = match action {
                    RecoveryAction::GaveUp => format!(
                        "{}; {} restarts in {} min did not bring it back",
                        problem.words(),
                        state.attempts.len(),
                        policy.window_secs / 60
                    ),
                    _ => problem.words(),
                };
                self.push(record(target, action, now, detail, follow_up));
            }
            return None;
        }
        let unit = target.unit?;
        if now < state.next_attempt(policy) {
            return None;
        }
        state.attempts.push_back(now);
        state.acted = true;
        Some(Restart {
            family: target.family,
            unit,
            problem: problem.words(),
            follow_up: target.after_restart,
        })
    }

    /// Record how a restart went.
    pub fn finish(&mut self, restart: &Restart, result: Result<(), String>, now: u64) {
        let ok = result.is_ok();
        let detail = match result {
            Ok(()) => format!("{}; restarted {}", restart.problem, restart.unit),
            Err(e) => format!(
                "{}; restarting {} failed: {e}",
                restart.problem, restart.unit
            ),
        };
        self.push(RecoveryRecord {
            at: now,
            family: restart.family.to_owned(),
            action: RecoveryAction::RestartUnit,
            unit: restart.unit.to_owned(),
            detail,
            ok,
            follow_up: restart.follow_up.map(str::to_owned),
        });
    }

    /// The status the RPC returns.
    #[must_use]
    pub fn status(&self, config: &RecoveryConfig, now: u64) -> RecoveryStatus {
        let policy = Policy::from_config(config);
        let targets: Vec<RecoveryTarget> = TARGETS
            .iter()
            .map(|t| self.target_status(t, config, policy, now))
            .collect();
        RecoveryStatus {
            running: self.running,
            config: config.clone(),
            findings: status_findings(&targets, &self.log, now),
            targets,
            log: self.log.iter().cloned().collect(),
        }
    }

    fn target_status(
        &self,
        target: &Target,
        config: &RecoveryConfig,
        policy: Policy,
        now: u64,
    ) -> RecoveryTarget {
        let state = self.targets.get(target.family).cloned().unwrap_or_default();
        let attempts = state.attempt_count();
        let (word, next) = match &state.problem {
            None => ("healthy", 0),
            Some(Problem::Absent) => ("absent", 0),
            Some(_) if config.disabled || opted_out(config, target.family) => ("opted_out", 0),
            Some(Problem::NodeMissing(_)) => ("needs_root", 0),
            Some(_) if target.unit.is_none() => ("report_only", 0),
            Some(_) if attempts >= policy.max_attempts => ("gave_up", 0),
            Some(_) if attempts > 0 => ("backing_off", state.next_attempt(policy).max(now)),
            Some(_) => ("offline", state.next_attempt(policy).max(now)),
        };
        RecoveryTarget {
            family: target.family.to_owned(),
            unit: target.unit.unwrap_or_default().to_owned(),
            state: word.to_owned(),
            problem: state
                .problem
                .as_ref()
                .map(Problem::words)
                .unwrap_or_default(),
            attempts,
            next_attempt_at: next,
        }
    }
}

fn opted_out(config: &RecoveryConfig, family: &str) -> bool {
    config
        .opt_out
        .iter()
        .any(|f| f.eq_ignore_ascii_case(family))
}

fn record(
    target: &Target,
    action: RecoveryAction,
    now: u64,
    detail: String,
    follow_up: Option<&'static str>,
) -> RecoveryRecord {
    RecoveryRecord {
        at: now,
        family: target.family.to_owned(),
        action,
        unit: target.unit.unwrap_or_default().to_owned(),
        detail,
        ok: true,
        follow_up: follow_up.map(str::to_owned),
    }
}

/// How far back a restart still shows in `health`.
const RECENT_SECS: u64 = 1800;

/// What `health` says about recovery.
fn status_findings(
    targets: &[RecoveryTarget],
    log: &VecDeque<RecoveryRecord>,
    now: u64,
) -> Vec<RigFinding> {
    let mut out: Vec<RigFinding> = targets.iter().filter_map(target_finding).collect();
    let recent = log.iter().filter(|r| {
        r.action == RecoveryAction::RestartUnit && now.saturating_sub(r.at) <= RECENT_SECS
    });
    out.extend(recent.map(|r| RigFinding {
        severity: if r.ok {
            Severity::Info
        } else {
            Severity::Warning
        },
        code: "recovery_restarted_unit".to_owned(),
        target: r.unit.clone(),
        detail: r.detail.clone(),
        remediation: r.follow_up.clone(),
    }));
    out
}

fn target_finding(t: &RecoveryTarget) -> Option<RigFinding> {
    let target = TARGETS.iter().find(|x| x.family == t.family)?;
    let (severity, code, remediation) = match t.state.as_str() {
        "needs_root" => (Severity::Error, "recovery_needs_root", target.root_fix),
        "gave_up" => (Severity::Error, "recovery_gave_up", target.root_fix),
        "backing_off" | "offline" => (Severity::Warning, "recovery_in_progress", None),
        "report_only" => (Severity::Warning, "device_offline", target.report_hint),
        _ => return None,
    };
    Some(RigFinding {
        severity,
        code: code.to_owned(),
        target: t.family.clone(),
        detail: t.problem.clone(),
        remediation: remediation.map(str::to_owned),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str, kind: &str, state: DeviceLinkState, transport: &str) -> DeviceSummary {
        DeviceSummary {
            id: String::new(),
            name: name.to_owned(),
            kind: kind.to_owned(),
            vendor: String::new(),
            model: String::new(),
            serial: String::new(),
            firmware: String::new(),
            transport: transport.to_owned(),
            state,
            error: String::new(),
        }
    }

    fn unit(name: &str, state: &str) -> ServiceStatus {
        ServiceStatus {
            unit: name.to_owned(),
            label: name.to_owned(),
            state: state.to_owned(),
            sub_state: if state == "active" { "running" } else { "dead" }.to_owned(),
            present: true,
        }
    }

    const MANAGER: &str = "antelope-manager-server.service";
    const UA: &str = "ua-mixer-daemon.service";
    const UA1: &str = "ua-mixer-daemon@1.service";

    fn host(manager: &str, galaxy0: bool) -> HostSense {
        HostSense {
            units: vec![
                unit(MANAGER, manager),
                unit(UA, "active"),
                unit(UA1, "active"),
            ],
            nodes: [
                ("/dev/galaxy0", galaxy0),
                ("/dev/ua_apollo0", true),
                ("/dev/ua_apollo1", true),
            ]
            .into_iter()
            .collect(),
        }
    }

    fn rig(galaxy: DeviceLinkState) -> Vec<DeviceSummary> {
        vec![
            device(
                "galaxy32",
                "antelope-galaxy32",
                galaxy,
                "tcp 127.0.0.1:2021",
            ),
            device(
                "apollo",
                "uaudio-apollo",
                DeviceLinkState::Online,
                "tcp 127.0.0.1:4710",
            ),
            device(
                "apollo-2",
                "uaudio-apollo",
                DeviceLinkState::Offline,
                "tcp 192.168.1.248:4710",
            ),
            device(
                "tf1",
                "yamaha-tf",
                DeviceLinkState::Online,
                "tcp 192.168.1.215:49280",
            ),
        ]
    }

    fn target(family: &str) -> &'static Target {
        TARGETS.iter().find(|t| t.family == family).unwrap()
    }

    #[test]
    fn an_unplugged_second_apollo_never_restarts_the_first_apollos_daemon() {
        // The Twin unplugged (2026-12-21): its entry was never found (no
        // transport), its daemon is dead and /dev/ua_apollo1 is gone.
        let mut devices = rig(DeviceLinkState::Online);
        devices.push(device(
            "twin",
            "uaudio-apollo",
            DeviceLinkState::NotFound,
            "",
        ));
        let mut h = host("active", true);
        h.units.retain(|u| u.unit != UA1);
        h.units.push(unit(UA1, "inactive"));
        h.nodes.insert("/dev/ua_apollo1", false);
        assert_eq!(diagnose(target("apollo"), &devices, &h), None);
        assert_eq!(
            diagnose(target("apollo-1"), &devices, &h),
            Some(Problem::NodeMissing("/dev/ua_apollo1"))
        );
    }

    #[test]
    fn a_healthy_rig_is_healthy_and_a_remote_apollo_is_not_ours() {
        let devices = rig(DeviceLinkState::Online);
        let h = host("active", true);
        for t in TARGETS {
            assert_eq!(diagnose(t, &devices, &h), None, "{}", t.family);
        }
    }

    #[test]
    fn problems_are_named_most_fundamental_first() {
        let devices = rig(DeviceLinkState::Offline);
        let g = target("antelope");
        assert_eq!(
            diagnose(g, &devices, &host("failed", false)),
            Some(Problem::NodeMissing("/dev/galaxy0"))
        );
        assert_eq!(
            diagnose(g, &devices, &host("failed", true)),
            Some(Problem::UnitDown("failed/dead".to_owned()))
        );
        assert_eq!(
            diagnose(g, &devices, &host("active", true)),
            Some(Problem::Offline(vec!["galaxy32".to_owned()]))
        );
        assert_eq!(
            diagnose(g, &[], &HostSense::default()),
            Some(Problem::Absent)
        );
    }

    /// Run the book with the Manager Server down from t=0 to `until`,
    /// one look every tick; returns when restarts happened.
    fn restarts_while_down(book: &mut Book, config: &RecoveryConfig, until: u64) -> Vec<u64> {
        let devices = rig(DeviceLinkState::Offline);
        let h = host("failed", true);
        let mut at = Vec::new();
        for now in (0..=until).step_by(usize::try_from(TICK_SECS).unwrap()) {
            for r in book.observe(config, &devices, &h, now) {
                assert_eq!((r.family, r.unit), ("antelope", MANAGER));
                book.finish(&r, Ok(()), now);
                at.push(now);
            }
        }
        at
    }

    #[test]
    fn restarts_wait_out_the_grace_then_back_off_exponentially_then_give_up() {
        let mut book = Book::default();
        let config = RecoveryConfig::default();
        let at = restarts_while_down(&mut book, &config, 1200);
        // grace 20 s, then backoff 15, 30, 60, 120 after each restart.
        assert_eq!(at, [20, 40, 70, 130, 250]);
        let gave_up: Vec<_> = book
            .log
            .iter()
            .filter(|r| r.action == RecoveryAction::GaveUp)
            .collect();
        assert_eq!(gave_up.len(), 1, "gave up once, not every tick");
        let s = book.status(&config, 1200);
        let antelope = s.targets.iter().find(|t| t.family == "antelope").unwrap();
        assert_eq!((antelope.state.as_str(), antelope.attempts), ("gave_up", 5));
        assert!(s.findings.iter().any(|f| f.code == "recovery_gave_up"));
    }

    #[test]
    fn every_manager_server_restart_says_the_panel_must_be_reopened() {
        let mut book = Book::default();
        restarts_while_down(&mut book, &RecoveryConfig::default(), 30);
        let restart = book
            .log
            .iter()
            .find(|r| r.action == RecoveryAction::RestartUnit)
            .unwrap();
        assert!(restart.ok);
        assert!(
            restart
                .follow_up
                .as_deref()
                .unwrap()
                .contains("Antelope panel")
        );
    }

    #[test]
    fn the_window_forgets_old_attempts() {
        let config = RecoveryConfig {
            window_secs: 100,
            max_attempts: 2,
            ..RecoveryConfig::default()
        };
        let mut book = Book::default();
        let at = restarts_while_down(&mut book, &config, 400);
        // Two restarts, then none until the first leaves the 100 s window
        // (a look at 130 no longer counts the one at 20), and so on.
        assert_eq!(at, [20, 40, 130, 150, 240, 260, 350, 370]);
    }

    #[test]
    fn recovery_is_recorded_once_the_family_is_back() {
        let mut book = Book::default();
        let config = RecoveryConfig::default();
        restarts_while_down(&mut book, &config, 30);
        let healthy = book.observe(
            &config,
            &rig(DeviceLinkState::Online),
            &host("active", true),
            40,
        );
        assert!(healthy.is_empty());
        assert_eq!(book.log.back().unwrap().action, RecoveryAction::Recovered);
        assert_eq!(book.status(&config, 40).targets[0].state, "healthy");
    }

    #[test]
    fn a_missing_device_node_is_reported_with_the_root_command_never_restarted() {
        let mut book = Book::default();
        let config = RecoveryConfig::default();
        let devices = rig(DeviceLinkState::Offline);
        for now in [0, 10, 20, 30, 300] {
            assert!(
                book.observe(&config, &devices, &host("failed", false), now)
                    .is_empty()
            );
        }
        let reports: Vec<_> = book.log.iter().collect();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].action, RecoveryAction::NeedsRoot);
        assert_eq!(
            reports[0].follow_up.as_deref(),
            Some("sudo modprobe -r snd_galaxy && sudo modprobe snd_galaxy")
        );
        let s = book.status(&config, 300);
        assert!(
            s.findings
                .iter()
                .any(|f| f.code == "recovery_needs_root" && f.severity == Severity::Error)
        );
    }

    #[test]
    fn an_opted_out_or_disabled_family_is_left_alone() {
        let devices = rig(DeviceLinkState::Offline);
        let h = host("failed", true);
        for config in [
            RecoveryConfig {
                opt_out: vec!["Antelope".to_owned()],
                ..RecoveryConfig::default()
            },
            RecoveryConfig {
                disabled: true,
                ..RecoveryConfig::default()
            },
        ] {
            let mut book = Book::default();
            for now in (0..300).step_by(10) {
                assert!(book.observe(&config, &devices, &h, now).is_empty());
            }
            assert_eq!(book.status(&config, 300).targets[0].state, "opted_out");
        }
    }

    #[test]
    fn an_offline_tf_is_reported_once_with_nothing_to_restart() {
        let mut devices = rig(DeviceLinkState::Online);
        devices[3].state = DeviceLinkState::NotFound;
        let mut book = Book::default();
        let config = RecoveryConfig::default();
        for now in (0..200).step_by(10) {
            assert!(
                book.observe(&config, &devices, &host("active", true), now)
                    .is_empty()
            );
        }
        let only: Vec<_> = book
            .log
            .iter()
            .map(|r| (r.family.as_str(), r.action))
            .collect();
        assert_eq!(only, [("yamaha-tf", RecoveryAction::ReportOnly)]);
    }

    #[test]
    fn a_failed_restart_is_recorded_as_failed() {
        let mut book = Book::default();
        let r = Restart {
            family: "apollo",
            unit: UA,
            problem: "apollo offline".to_owned(),
            follow_up: None,
        };
        book.finish(&r, Err("exit 1".to_owned()), 5);
        let last = book.log.back().unwrap();
        assert!(!last.ok);
        assert!(last.detail.contains("failed: exit 1"));
        let s = book.status(&RecoveryConfig::default(), 10);
        assert!(
            s.findings
                .iter()
                .any(|f| f.severity == Severity::Warning && f.code == "recovery_restarted_unit")
        );
    }

    #[test]
    fn backoff_doubles_and_is_capped() {
        let p = Policy::from_config(&RecoveryConfig::default());
        assert_eq!((p.backoff(0), p.backoff(1), p.backoff(3)), (15, 30, 120));
        assert_eq!(p.backoff(40), MAX_BACKOFF_SECS);
        assert_eq!(p.backoff(200), MAX_BACKOFF_SECS);
    }

    #[test]
    fn every_restartable_unit_is_a_managed_unit() {
        for unit in TARGETS.iter().filter_map(|t| t.unit) {
            assert!(
                crate::server::units::MANAGED_UNITS
                    .iter()
                    .any(|(u, _)| *u == unit),
                "{unit}"
            );
        }
    }
}
