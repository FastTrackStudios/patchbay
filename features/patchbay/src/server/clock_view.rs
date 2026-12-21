//! The rig's clock and latency picture (`patchbay clock`): what each
//! device family reports about its sync source, lock and rate, the ALSA
//! buffering of every hardware node, the graph clock, and the warnings
//! that follow from them.
//!
//! Everything here is honest: the backend gathers device params, the
//! `pw-dump` text and the graph clock, and hands them in.

use std::collections::{BTreeMap, VecDeque};

use crate::proto::{
    ClockInfo, ClockReport, DeviceClock, DeviceLinkState, DeviceParamKind, DeviceParamValue,
    DeviceSummary, NodeLatency, ParamView, RigFinding, Severity,
};

/// How far back lock changes count towards "unstable".
pub const LOCK_WINDOW_SECS: u64 = 600;
/// The same window, as the warning words it.
const LOCK_WINDOW_MINUTES: u64 = 10;
/// Lock changes in the window that make a lock unstable.
const UNSTABLE_CHANGES: u32 = 2;
/// Samples kept per device.
const LOCK_SAMPLES: usize = 64;

/// The family kind of the Dante network adapter, whose params are
/// `<dante device>/sample_rate` and `<dante device>/latency_us`.
const DANTE_KIND: &str = "dante";

// ─── Device clocks ──────────────────────────────────────────────────────

/// One device's clocks, read from its params. A Dante network adapter
/// yields one entry per Dante device; every other family one entry, or
/// none when it reports no clock at all.
#[must_use]
pub fn device_clocks(summary: &DeviceSummary, params: &[ParamView]) -> Vec<DeviceClock> {
    if summary.kind == DANTE_KIND {
        return dante_clocks(summary, params);
    }
    family_clock(summary, params).into_iter().collect()
}

/// A device that reports its clock under `clock/` (Galaxy32, Apollo).
fn family_clock(summary: &DeviceSummary, params: &[ParamView]) -> Option<DeviceClock> {
    let find = |path: &str| params.iter().find(|p| p.path == path);
    let source = find("clock/sync_source").or_else(|| find("clock/source"));
    let rate = find("clock/measured_rate")
        .and_then(int_value)
        .or_else(|| find("clock/sample_rate").and_then(rate_value));
    let locked = find("clock/locked").and_then(toggle_value);
    let buffer = find("clock/buffer_size").and_then(frames_value);
    if source.is_none() && rate.is_none() && locked.is_none() {
        return None;
    }
    let sync_source = source.and_then(enum_label);
    let internal = sync_source.as_deref().is_some_and(is_internal);
    Some(DeviceClock {
        device: summary.name.clone(),
        kind: summary.kind.clone(),
        state: link_state_word(summary.state).to_owned(),
        // On its own oscillator a device has nothing to lock to: what it
        // reports as "locked" then means nothing (the Galaxy32 reads
        // `false` on INTERNAL).
        locked: if internal { None } else { locked },
        internal,
        sync_source,
        lock_changes: 0,
        sample_rate: rate,
        buffer_frames: buffer,
        network_latency_us: find("dante/latency")
            .and_then(int_value)
            .filter(|us| *us > 0),
        ptp_role: None,
        remote: is_remote(&summary.transport),
    })
}

/// One entry per Dante device, from the network adapter's
/// `<device>/sample_rate` and `<device>/latency_us`.
fn dante_clocks(summary: &DeviceSummary, params: &[ParamView]) -> Vec<DeviceClock> {
    let mut by_device: BTreeMap<&str, DeviceClock> = BTreeMap::new();
    for p in params {
        let Some((device, field)) = p.path.split_once('/') else {
            continue;
        };
        if !matches!(field, "sample_rate" | "latency_us") {
            continue;
        }
        let entry = by_device.entry(device).or_insert_with(|| DeviceClock {
            device: device.to_owned(),
            kind: summary.kind.clone(),
            state: link_state_word(summary.state).to_owned(),
            sync_source: None,
            internal: false,
            locked: None,
            lock_changes: 0,
            sample_rate: None,
            buffer_frames: None,
            network_latency_us: None,
            ptp_role: None,
            remote: false,
        });
        match field {
            "sample_rate" => entry.sample_rate = int_value(p),
            _ => entry.network_latency_us = int_value(p),
        }
    }
    by_device.into_values().collect()
}

/// The words `device list` uses.
const fn link_state_word(state: DeviceLinkState) -> &'static str {
    match state {
        DeviceLinkState::Connecting => "connecting",
        DeviceLinkState::Online => "online",
        DeviceLinkState::Offline => "offline",
        DeviceLinkState::Disabled => "disabled",
        DeviceLinkState::Searching => "searching",
        DeviceLinkState::NotFound => "not_found",
    }
}

/// Whether a sync source label is the device's own oscillator.
fn is_internal(label: &str) -> bool {
    label.trim().to_ascii_lowercase().starts_with("internal")
}

/// Whether a transport names another host (`tcp 192.168.1.248:4710 via
/// UA Mixer Engine` — another machine's daemon): such a device is not in
/// this machine's clock domain.
fn is_remote(transport: &str) -> bool {
    transport
        .split_whitespace()
        .filter_map(|word| word.rsplit_once(':').map(|(host, _)| host))
        .filter_map(|host| host.parse::<std::net::IpAddr>().ok())
        .any(|ip| !ip.is_loopback())
}

fn int_value(p: &ParamView) -> Option<u32> {
    match p.value {
        DeviceParamValue::Int(v) => u32::try_from(v).ok(),
        _ => None,
    }
}

const fn toggle_value(p: &ParamView) -> Option<bool> {
    match p.value {
        DeviceParamValue::Toggle(v) => Some(v),
        _ => None,
    }
}

fn enum_label(p: &ParamView) -> Option<String> {
    let (DeviceParamKind::Enum { options }, DeviceParamValue::Enum(i)) = (&p.kind, &p.value) else {
        return None;
    };
    options.get(usize::try_from(*i).ok()?).cloned()
}

/// A rate param: an int in Hz, or an enum labelled `48000` / `48 kHz` /
/// `44.1 kHz`.
fn rate_value(p: &ParamView) -> Option<u32> {
    int_value(p).or_else(|| parse_rate(&enum_label(p)?))
}

/// A buffer-size param: an int, or an enum labelled with the frames.
fn frames_value(p: &ParamView) -> Option<u32> {
    int_value(p).or_else(|| enum_label(p)?.trim().parse().ok())
}

/// `48000` → 48000, `48 kHz` → 48000, `44.1 kHz` → 44100.
fn parse_rate(label: &str) -> Option<u32> {
    let lower = label.trim().to_ascii_lowercase();
    let Some(khz) = lower.strip_suffix("khz") else {
        return lower
            .strip_suffix("hz")
            .unwrap_or(&lower)
            .trim()
            .parse()
            .ok();
    };
    // Decimal kHz without floats: whole kHz, then up to three digits of Hz.
    let (whole, frac) = khz
        .trim()
        .split_once('.')
        .unwrap_or_else(|| (khz.trim(), ""));
    if frac.len() > 3 {
        return None;
    }
    let hz: u32 = format!("{frac:0<3}").parse().ok()?;
    whole
        .parse::<u32>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(hz)
}

// ─── ALSA node latency (pw-dump) ────────────────────────────────────────

/// Every ALSA-backed audio node in a `pw-dump` document.
#[must_use]
pub fn alsa_nodes(pw_dump: &str) -> Vec<NodeLatency> {
    let Ok(serde_json::Value::Array(objects)) = serde_json::from_str(pw_dump) else {
        return Vec::new();
    };
    let mut nodes: Vec<NodeLatency> = objects.iter().filter_map(alsa_node).collect();
    nodes.sort_by(|a, b| a.node.cmp(&b.node));
    nodes
}

fn alsa_node(object: &serde_json::Value) -> Option<NodeLatency> {
    if object.get("type")?.as_str()? != "PipeWire:Interface:Node" {
        return None;
    }
    let info = object.get("info")?;
    let props = info.get("props")?;
    let text = |key: &str| props.get(key).and_then(|v| v.as_str()).unwrap_or_default();
    let number = |key: &str| {
        props
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0)
    };
    let driver = text("alsa.driver_name");
    let card = text("alsa.id");
    if driver.is_empty() && card.is_empty() {
        return None;
    }
    let direction = match text("media.class") {
        "Audio/Source" => "capture",
        "Audio/Sink" => "playback",
        _ => return None,
    };
    let id = object.get("id").and_then(serde_json::Value::as_u64);
    let driver_id = props
        .get("node.driver-id")
        .and_then(serde_json::Value::as_u64);
    Some(NodeLatency {
        node: text("node.name").to_owned(),
        card: card.to_owned(),
        driver: driver.to_owned(),
        direction: direction.to_owned(),
        clock_name: text("clock.name").to_owned(),
        period_frames: number("api.alsa.period-size"),
        periods: number("api.alsa.period-num"),
        headroom_frames: number("api.alsa.headroom"),
        reported_frames: reported_latency(info),
        driver_node: id.is_some() && id == driver_id,
    })
}

/// The largest latency (in frames) a node's `Latency` params report.
fn reported_latency(info: &serde_json::Value) -> u32 {
    info.pointer("/params/Latency")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| l.get("minRate").and_then(serde_json::Value::as_u64))
        .filter_map(|v| u32::try_from(v).ok())
        .max()
        .unwrap_or(0)
}

// ─── Lock stability ─────────────────────────────────────────────────────

/// Recent lock samples per device, to tell a lock that holds from one
/// that keeps dropping.
#[derive(Debug, Default)]
pub struct LockHistory {
    samples: BTreeMap<String, VecDeque<(u64, bool)>>,
}

impl LockHistory {
    /// Record `locked` for `device` at `now` (unix seconds).
    pub fn record(&mut self, device: &str, locked: bool, now: u64) {
        let samples = self.samples.entry(device.to_owned()).or_default();
        if samples.back().is_some_and(|(_, last)| *last == locked) {
            // Only transitions matter; keep the newest timestamp of a run
            // out of it so the window measures changes, not polls.
            return;
        }
        samples.push_back((now, locked));
        while samples.len() > LOCK_SAMPLES {
            samples.pop_front();
        }
    }

    /// Lock transitions of `device` within the window ending at `now`.
    #[must_use]
    pub fn changes(&self, device: &str, now: u64) -> u32 {
        let Some(samples) = self.samples.get(device) else {
            return 0;
        };
        let since = now.saturating_sub(LOCK_WINDOW_SECS);
        // The first sample is the starting state, not a change.
        let changes = samples
            .iter()
            .skip(1)
            .filter(|(at, _)| *at >= since)
            .count();
        u32::try_from(changes).unwrap_or(u32::MAX)
    }

    /// Record every reported lock in `devices` and fill in their change
    /// counts.
    pub fn observe(&mut self, devices: &mut [DeviceClock], now: u64) {
        for device in devices {
            if let Some(locked) = device.locked {
                self.record(&device.device, locked, now);
            }
            device.lock_changes = self.changes(&device.device, now);
        }
    }
}

// ─── The report ─────────────────────────────────────────────────────────

/// The clock report from everything gathered.
#[must_use]
pub fn report(graph: ClockInfo, devices: Vec<DeviceClock>, nodes: Vec<NodeLatency>) -> ClockReport {
    let findings = findings(&graph, &devices);
    ClockReport {
        master: master(&devices, &nodes),
        graph_period_us: period_us(graph.quantum, graph.rate),
        graph,
        devices,
        nodes,
        findings,
    }
}

/// `quantum / rate` in µs; `0` when the rate is unknown.
fn period_us(quantum: u32, rate: u32) -> u32 {
    u64::from(quantum)
        .saturating_mul(1_000_000)
        .checked_div(u64::from(rate))
        .map_or(0, |us| u32::try_from(us).unwrap_or(u32::MAX))
}

/// The device everything should follow: a local device on its internal
/// clock, preferring the one whose card drives the graph.
fn master(devices: &[DeviceClock], nodes: &[NodeLatency]) -> Option<String> {
    let internal: Vec<&DeviceClock> = devices
        .iter()
        .filter(|d| d.internal && !d.remote && d.state == "online")
        .collect();
    // Several graphs can run at once (a webcam drives its own): any
    // driving node whose clock names the device makes it the master.
    let driving: Vec<String> = nodes
        .iter()
        .filter(|n| n.driver_node)
        .map(|n| n.clock_name.to_ascii_lowercase())
        .collect();
    let drives = |d: &&&DeviceClock| {
        let name = d.device.to_ascii_lowercase();
        driving.iter().any(|c| c.contains(&name))
    };
    internal
        .iter()
        .find(drives)
        .or_else(|| internal.first())
        .map(|d| d.device.clone())
}

fn finding(
    severity: Severity,
    code: &str,
    target: &str,
    detail: String,
    remediation: Option<String>,
) -> RigFinding {
    RigFinding {
        severity,
        code: code.to_owned(),
        target: target.to_owned(),
        detail,
        remediation,
    }
}

/// Rate mismatches, lost or unstable locks, a forced quantum, more than
/// one free-running clock.
#[must_use]
pub fn findings(graph: &ClockInfo, devices: &[DeviceClock]) -> Vec<RigFinding> {
    let mut out = graph_findings(graph);
    let in_domain = devices.iter().filter(|d| !d.remote && d.state == "online");
    for device in in_domain {
        out.extend(device_findings(graph, device));
    }
    out.extend(free_running(devices));
    out
}

fn graph_findings(graph: &ClockInfo) -> Vec<RigFinding> {
    let mut out = Vec::new();
    if graph.force_quantum != 0 {
        out.push(finding(
            Severity::Warning,
            "quantum_forced",
            "pipewire",
            format!(
                "the graph quantum is forced to {} (clock.force-quantum)",
                graph.force_quantum
            ),
            Some("patchbay quantum auto".to_owned()),
        ));
    }
    if graph.force_rate != 0 {
        out.push(finding(
            Severity::Warning,
            "rate_forced",
            "pipewire",
            format!(
                "the graph rate is forced to {} Hz (clock.force-rate)",
                graph.force_rate
            ),
            Some("pw-metadata -n settings 0 clock.force-rate 0".to_owned()),
        ));
    }
    out
}

fn device_findings(graph: &ClockInfo, device: &DeviceClock) -> Vec<RigFinding> {
    let mut out = Vec::new();
    if let Some(rate) = device
        .sample_rate
        .filter(|r| graph.rate != 0 && *r != graph.rate)
    {
        out.push(finding(
            Severity::Error,
            "rate_mismatch",
            &device.device,
            format!(
                "{} runs at {rate} Hz but the graph runs at {} Hz",
                device.device, graph.rate
            ),
            Some(format!(
                "set {} to {} Hz (`patchbay device set {} clock/sample_rate …` --allow-disruptive) or change the graph rate",
                device.device, graph.rate, device.device
            )),
        ));
    }
    if device.locked == Some(false) {
        out.push(finding(
            Severity::Error,
            "device_not_locked",
            &device.device,
            format!(
                "{} is not locked to its sync source ({})",
                device.device,
                device.sync_source.as_deref().unwrap_or("unknown")
            ),
            Some("check the sync cable / the source device's clock, or switch it to its internal clock".to_owned()),
        ));
    }
    if device.lock_changes >= UNSTABLE_CHANGES {
        out.push(finding(
            Severity::Warning,
            "unstable_lock",
            &device.device,
            format!(
                "{}'s lock changed {} times in the last {} minutes",
                device.device,
                device.lock_changes,
                LOCK_WINDOW_MINUTES
            ),
            Some("an unstable source (or an unstable Dante grandmaster) — give the rig one stable master clock".to_owned()),
        ));
    }
    out
}

/// More than one local hardware device on its own oscillator: only one of
/// them can be the master; the rest drift against it.
fn free_running(devices: &[DeviceClock]) -> Option<RigFinding> {
    let names: Vec<&str> = devices
        .iter()
        .filter(|d| d.internal && !d.remote && d.state == "online")
        .map(|d| d.device.as_str())
        .collect();
    (names.len() > 1).then(|| {
        finding(
            Severity::Warning,
            "multiple_internal_clocks",
            &names.join(", "),
            format!(
                "{} devices are on their internal clocks ({}); unless they are independent, all but the master should follow it (word clock / Dante)",
                names.len(),
                names.join(", ")
            ),
            Some("pick one master and set the others' clock source to follow it".to_owned()),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::DeviceLinkState;

    fn summary(name: &str, kind: &str, transport: &str) -> DeviceSummary {
        DeviceSummary {
            id: format!("x:{name}"),
            name: name.to_owned(),
            kind: kind.to_owned(),
            vendor: String::new(),
            model: String::new(),
            serial: String::new(),
            firmware: String::new(),
            transport: transport.to_owned(),
            state: DeviceLinkState::Online,
            error: String::new(),
        }
    }

    fn param(path: &str, kind: DeviceParamKind, value: DeviceParamValue) -> ParamView {
        ParamView {
            path: path.to_owned(),
            label: path.to_owned(),
            kind,
            value,
            writable: false,
            disruptive: false,
        }
    }

    fn options(labels: &[&str]) -> DeviceParamKind {
        DeviceParamKind::Enum {
            options: labels.iter().map(|s| (*s).to_owned()).collect(),
        }
    }

    fn int(path: &str, v: i64) -> ParamView {
        param(
            path,
            DeviceParamKind::Int {
                min: 0,
                max: i64::MAX,
            },
            DeviceParamValue::Int(v),
        )
    }

    fn toggle(path: &str, v: bool) -> ParamView {
        param(path, DeviceParamKind::Toggle, DeviceParamValue::Toggle(v))
    }

    /// What the Galaxy32 reports on THEBATTLESHIP (read 2026-12-21).
    fn galaxy() -> Vec<ParamView> {
        vec![
            param(
                "clock/sync_source",
                options(&["INTERNAL", "W.C.", "ADAT", "DANTE"]),
                DeviceParamValue::Enum(0),
            ),
            int("clock/measured_rate", 48000),
            toggle("clock/locked", false),
            param(
                "clock/sample_rate",
                options(&["32000", "44100", "48000"]),
                DeviceParamValue::Enum(2),
            ),
        ]
    }

    /// What the Apollo x16D reports.
    fn apollo(source: u32, locked: bool, rate: u32) -> Vec<ParamView> {
        vec![
            param(
                "clock/source",
                options(&["Internal", "AES/EBU", "Word Clock", "Dante"]),
                DeviceParamValue::Enum(source),
            ),
            param(
                "clock/sample_rate",
                options(&["44.1 kHz", "48 kHz", "88.2 kHz"]),
                DeviceParamValue::Enum(rate),
            ),
            param(
                "clock/buffer_size",
                options(&["32", "64", "128"]),
                DeviceParamValue::Enum(2),
            ),
            toggle("clock/locked", locked),
            int("dante/latency", 0),
        ]
    }

    fn graph(rate: u32, quantum: u32, force: u32) -> ClockInfo {
        ClockInfo {
            rate,
            quantum,
            force_quantum: force,
            ..ClockInfo::default()
        }
    }

    #[test]
    fn a_device_on_its_internal_clock_reports_no_lock() {
        let clocks = device_clocks(
            &summary("galaxy32", "antelope-galaxy32", "tcp 127.0.0.1:2021"),
            &galaxy(),
        );
        let [g] = clocks.as_slice() else {
            panic!("{clocks:?}")
        };
        assert_eq!(g.sync_source.as_deref(), Some("INTERNAL"));
        assert!(g.internal);
        assert_eq!(g.locked, None, "INTERNAL has nothing to lock to");
        assert_eq!(g.sample_rate, Some(48000), "measured rate wins");
        assert!(!g.remote);
    }

    #[test]
    fn enum_rates_and_buffers_parse_from_their_labels() {
        let clocks = device_clocks(
            &summary("apollo", "uaudio-apollo", "tcp 127.0.0.1:4710"),
            &apollo(3, true, 0),
        );
        let [a] = clocks.as_slice() else {
            panic!("{clocks:?}")
        };
        assert_eq!(a.sync_source.as_deref(), Some("Dante"));
        assert_eq!(a.sample_rate, Some(44100));
        assert_eq!(a.buffer_frames, Some(128));
        assert_eq!(a.locked, Some(true));
        assert_eq!(a.network_latency_us, None, "0 µs is unset");
        assert_eq!(parse_rate("192000"), Some(192_000));
        assert_eq!(parse_rate("88.2 kHz"), Some(88_200));
        assert_eq!(parse_rate("fast"), None);
    }

    #[test]
    fn a_device_reached_through_another_host_is_remote() {
        assert!(is_remote("tcp 192.168.1.248:4710 via UA Mixer Engine"));
        assert!(!is_remote(
            "tcp 127.0.0.1:2021 via Antelope Manager Server 1.8.20"
        ));
        assert!(!is_remote("PipeWire engine graph"));
    }

    #[test]
    fn the_dante_adapter_yields_one_clock_per_dante_device() {
        let params = vec![
            int("Galaxy32/sample_rate", 48000),
            int("Galaxy32/latency_us", 1000),
            int("Y000-a-TF-1/sample_rate", 44100),
            int("Y000-a-TF-1/latency_us", 2000),
            int("Galaxy32/tx/1/name", 0),
        ];
        let clocks = device_clocks(&summary("dante", "dante", "dante mDNS"), &params);
        let names: Vec<_> = clocks
            .iter()
            .map(|c| (c.device.as_str(), c.sample_rate, c.network_latency_us))
            .collect();
        assert_eq!(
            names,
            [
                ("Galaxy32", Some(48000), Some(1000)),
                ("Y000-a-TF-1", Some(44100), Some(2000))
            ]
        );
    }

    #[test]
    fn a_family_without_clock_params_has_no_clock() {
        let clocks = device_clocks(
            &summary("tf1", "yamaha-tf", "tcp 192.168.1.215:49280"),
            &[int("in/1/fader", 0)],
        );
        assert!(clocks.is_empty());
    }

    fn codes(findings: &[RigFinding]) -> Vec<&str> {
        findings.iter().map(|f| f.code.as_str()).collect()
    }

    #[test]
    fn a_healthy_rig_has_no_findings() {
        let mut devices = device_clocks(
            &summary("galaxy32", "antelope-galaxy32", "tcp 127.0.0.1:2021"),
            &galaxy(),
        );
        devices.extend(device_clocks(
            &summary("apollo", "uaudio-apollo", "tcp 127.0.0.1:4710"),
            &apollo(3, true, 1),
        ));
        assert_eq!(
            codes(&findings(&graph(48000, 128, 0), &devices)),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn a_rate_mismatch_an_unlocked_device_and_a_forced_quantum_are_found() {
        let devices = device_clocks(
            &summary("apollo", "uaudio-apollo", "tcp 127.0.0.1:4710"),
            &apollo(2, false, 0),
        );
        let found = findings(&graph(48000, 128, 256), &devices);
        assert_eq!(
            codes(&found),
            ["quantum_forced", "rate_mismatch", "device_not_locked"]
        );
        assert_eq!(found[1].severity, Severity::Error);
    }

    #[test]
    fn two_local_free_running_clocks_are_a_warning_but_a_remote_one_is_not() {
        let mut devices = device_clocks(
            &summary("galaxy32", "antelope-galaxy32", "tcp 127.0.0.1:2021"),
            &galaxy(),
        );
        devices.extend(device_clocks(
            &summary("apollo-2", "uaudio-apollo", "tcp 192.168.1.248:4710"),
            &apollo(0, true, 1),
        ));
        assert!(codes(&findings(&graph(48000, 128, 0), &devices)).is_empty());
        devices.extend(device_clocks(
            &summary("apollo", "uaudio-apollo", "tcp 127.0.0.1:4710"),
            &apollo(0, true, 1),
        ));
        assert_eq!(
            codes(&findings(&graph(48000, 128, 0), &devices)),
            ["multiple_internal_clocks"]
        );
    }

    #[test]
    fn a_remote_device_at_another_rate_is_not_a_mismatch() {
        let devices = device_clocks(
            &summary("apollo-2", "uaudio-apollo", "tcp 192.168.1.248:4710"),
            &apollo(3, true, 0),
        );
        assert!(findings(&graph(48000, 128, 0), &devices).is_empty());
    }

    #[test]
    fn a_lock_that_keeps_dropping_is_unstable_and_old_drops_age_out() {
        let mut history = LockHistory::default();
        for (at, locked) in [(0, true), (10, false), (20, true), (30, true)] {
            history.record("apollo", locked, at);
        }
        assert_eq!(history.changes("apollo", 30), 2);
        assert_eq!(history.changes("apollo", 30 + LOCK_WINDOW_SECS), 0);

        let mut devices = device_clocks(
            &summary("apollo", "uaudio-apollo", "tcp 127.0.0.1:4710"),
            &apollo(3, true, 1),
        );
        history.observe(&mut devices, 31);
        assert_eq!(devices[0].lock_changes, 2);
        assert_eq!(
            codes(&findings(&graph(48000, 128, 0), &devices)),
            ["unstable_lock"]
        );
    }

    const PW_DUMP: &str = r#"[
      {"id": 10, "type": "PipeWire:Interface:Node", "info": {
        "props": {"alsa.driver_name": "snd_usb_audio", "alsa.id": "Pro", "media.class": "Audio/Source",
                  "node.driver-id": 10, "node.name": "alsa_input.usb-Insta360_Link_2_Pro.mono-fallback"}}},
      {"id": 226, "type": "PipeWire:Interface:Node", "info": {
        "props": {"alsa.driver_name": "snd_galaxy", "alsa.id": "Galaxy32", "api.alsa.headroom": 32,
                  "api.alsa.period-num": 31, "api.alsa.period-size": 128, "clock.name": "api.alsa.galaxy32",
                  "media.class": "Audio/Source", "node.driver-id": 226,
                  "node.name": "alsa_input.pci-0000_6f_00.0.multichannel-input"},
        "params": {"Latency": [{"direction": "Input", "minRate": 0}, {"direction": "Output", "minRate": 32}]}}},
      {"id": 300, "type": "PipeWire:Interface:Node", "info": {
        "props": {"alsa.driver_name": "ua_apollo", "alsa.id": "x16D", "clock.name": "api.alsa.galaxy32",
                  "media.class": "Audio/Sink", "node.driver-id": 226,
                  "node.name": "alsa_output.pci-0000_6b_00.0.multichannel-output"}}},
      {"id": 40, "type": "PipeWire:Interface:Node", "info": {"props": {"media.class": "Audio/Sink", "node.name": "virtual"}}},
      {"id": 41, "type": "PipeWire:Interface:Port", "info": {"props": {"alsa.id": "x"}}}
    ]"#;

    #[test]
    fn alsa_nodes_carry_their_periods_and_the_driver() {
        let nodes = alsa_nodes(PW_DUMP);
        assert_eq!(nodes.len(), 3);
        let galaxy = &nodes[0];
        assert_eq!(
            (galaxy.card.as_str(), galaxy.direction.as_str()),
            ("Galaxy32", "capture")
        );
        assert_eq!(
            (galaxy.period_frames, galaxy.periods, galaxy.headroom_frames),
            (128, 31, 32)
        );
        assert_eq!(galaxy.reported_frames, 32);
        assert!(galaxy.driver_node);
        assert!(!nodes[2].driver_node);
        assert!(alsa_nodes("not json").is_empty());
    }

    #[test]
    fn the_master_is_the_internal_device_driving_the_graph() {
        let mut devices = device_clocks(
            &summary("apollo", "uaudio-apollo", "tcp 127.0.0.1:4710"),
            &apollo(0, true, 1),
        );
        devices.extend(device_clocks(
            &summary("galaxy32", "antelope-galaxy32", "tcp 127.0.0.1:2021"),
            &galaxy(),
        ));
        let r = report(graph(48000, 128, 0), devices, alsa_nodes(PW_DUMP));
        assert_eq!(r.master.as_deref(), Some("galaxy32"));
        assert_eq!(r.graph_period_us, 2666);
        assert_eq!(period_us(128, 0), 0);
    }
}
