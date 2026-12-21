//! [`Galaxy32Adapter`]: the Galaxy32 as a generic [`DeviceAdapter`].
//!
//! Source of truth is the device: every write is read-modify-write under
//! one lock, then re-read (or awaited in the cyclic state) until the
//! device reports the new value; the confirmed value is what gets
//! emitted as a [`DeviceEvent`]. Other clients' writes arrive as
//! notifications and are emitted too. The official panel will NOT show
//! our writes (it caches) and may later overwrite them with stale state.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use patchbay::device::{
    ChannelRef, Crosspoint, DeviceAdapter, DeviceError, DeviceEvent, DeviceId, DeviceInfo,
    DeviceMeters, DeviceSnapshot, MirrorUpdate, Param, ParamValue, PortGroup, Transport,
    WriteGuard, apply_event, diff_events,
};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use super::afx::{AfxCatalog, AfxConfig};
use super::cyclic::{self, CyclicParam, CyclicTarget};
use super::meters;
use super::ops::{AfxSlot, DeviceState, Galaxy32, MonitorToggle, RouteSlot, monitor_toggle_call};
use super::params::{
    self, Catalog, ParamPath, StripField, TrimBank, afx_effect_path, afx_field_kind,
    afx_field_value, afx_options, afx_path, afx_wire_value, describe, mic_emu_path,
    notification_events, page_crosspoints, reverb_path, state_events, state_params, strip_path,
    strip_value, surround_eq_path, surround_path, trim_control_path, trim_path,
};
use super::refresh::{FAST, Schedule, Section};
use super::sections::{
    self, MicEmulation, SurroundBand, SurroundChannel, afx_bypass_call, cyclic_call,
    mic_emulation_call, panning_law_call, stereo_link_call, surround_call,
};
use super::tables::{
    self, AFX_SLOTS, AFX_STRIPS, MIXER_STRIPS, MIXERS, MONITOR_OUTPUT, OUTPUT_PAGES, ROUTING_SLOTS,
    SAMPLE_RATES, SOURCE_TYPES, SURROUND_CHANNELS,
};
use crate::client::{CYCLIC_STATE_CMD, Client, ClientEvent};
use crate::discovery::{Announce, Listener};
use crate::error::{AntelopeError, Result};
use crate::protocol::call::Call;
use crate::protocol::envelope::ServerFrame;

const CONFIRM_ATTEMPTS: u32 = 6;
const CONFIRM_DELAY: Duration = Duration::from_millis(80);
const STATE_CONFIRM_TIMEOUT: Duration = Duration::from_millis(1500);
const CLOCK_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);

/// What patchbay knows of the loaded AFX instances, keyed `(type, inst)`:
/// their configs (read from the device, then kept current by our writes
/// and other clients' notified writes) and where each sits
/// (`(strip, slot)`, 0-based), which a notification doesn't say.
#[derive(Debug, Default)]
struct AfxState {
    configs: HashMap<(u8, u8), AfxConfig>,
    places: HashMap<(u8, u8), (u8, u8)>,
}

type AfxShared = Arc<Mutex<AfxState>>;

/// How often the mirror task wakes to re-read what is due (see
/// [`super::refresh`]: routing every tick, the event-driven sections once
/// a minute). Routing writes by other clients (the Antelope panel) are not
/// reliably notified, so this is how they are noticed — and emitted as
/// events.
const MIRROR_REFRESH: Duration = FAST;

/// What a mirror refresh reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    /// Everything, now: an explicit fresh read (`snapshot`).
    Full,
    /// Everything, unless another caller filled the mirror while this
    /// one waited for the lock (`current` on a stale mirror).
    IfStale,
    /// Only the sections that are due (the mirror task's tick); all of
    /// them when there is no mirror.
    Due,
}

/// What one refresh read from the device.
struct Fresh {
    /// The router, when [`Section::Routing`] was read.
    routes: Option<Vec<Crosspoint>>,
    /// Each section read, with its params.
    sections: Vec<(Section, Vec<Param>)>,
    /// Monitor, clock, gains: from the cyclic state, every time (free).
    free: Vec<Param>,
}

struct Inner {
    dev: Galaxy32,
    info: DeviceInfo,
    online: Arc<AtomicBool>,
    events: broadcast::Sender<DeviceEvent>,
    op_lock: tokio::sync::Mutex<()>,
    afx: AfxCatalog,
    catalog: Catalog,
    afx_state: AfxShared,
    /// When each section is next re-read.
    schedule: Mutex<Schedule>,
    pump: JoinHandle<()>,
    /// Last known full state: fresh reads, patched by our own events.
    /// `None` = stale (next `current` reads the device).
    mirror: Mutex<Option<DeviceSnapshot>>,
    refresher: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.pump.abort();
        let refresher = self.refresher.lock().take();
        if let Some(r) = refresher {
            r.abort();
        }
    }
}

/// Antelope Galaxy32 behind Antelope's Manager Server.
#[derive(Clone)]
pub struct Galaxy32Adapter {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Galaxy32Adapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Galaxy32Adapter")
            .field("id", &self.inner.info.id)
            .field("addr", &self.inner.dev.client().addr())
            .finish_non_exhaustive()
    }
}

/// Retry `read` until `ok` holds; the device applies writes
/// asynchronously relative to our reads.
async fn confirm<T, F, Fut>(what: &str, read: F, ok: impl Fn(&T) -> bool) -> Result<T>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    for _ in 0..CONFIRM_ATTEMPTS {
        let v = read().await?;
        if ok(&v) {
            return Ok(v);
        }
        tokio::time::sleep(CONFIRM_DELAY).await;
    }
    Err(AntelopeError::NotConfirmed(what.to_owned()))
}

fn invalid(path: &str, reason: impl Into<String>) -> DeviceError {
    DeviceError::InvalidValue {
        target: path.to_owned(),
        reason: reason.into(),
    }
}

fn want_toggle(path: &str, v: &ParamValue) -> Result<bool, DeviceError> {
    match v {
        ParamValue::Toggle(b) => Ok(*b),
        _ => Err(invalid(path, "expected a toggle")),
    }
}

fn want_u8(path: &str, v: &ParamValue) -> Result<u8, DeviceError> {
    match v {
        ParamValue::Int(n) => u8::try_from(*n).map_err(|_| invalid(path, "expected 0..=255")),
        ParamValue::Enum(n) => {
            u8::try_from(*n).map_err(|_| invalid(path, "enum index out of range"))
        }
        ParamValue::Toggle(b) => Ok(u8::from(*b)),
        _ => Err(invalid(path, "expected an integer")),
    }
}

/// How many announced endpoints one discovery pass will try.
///
/// Each attempt is a session the Manager Server has to set up and tear
/// down, and a dead endpoint costs the whole handshake timeout. Two is
/// enough to cover "the first one just died"; more is just churn.
const MAX_ENDPOINT_ATTEMPTS: usize = 2;

impl Galaxy32Adapter {
    /// Connect to a control endpoint described by `announce` (identity
    /// comes from the announce: serial, firmware, server version). Probes
    /// with a read; endpoints that answer `FAIL` are rejected.
    ///
    /// # Errors
    /// Connect failure, or the endpoint doesn't answer reads.
    pub async fn connect(addr: SocketAddr, announce: &Announce) -> Result<Self> {
        let client = Client::connect(addr).await?;
        let dev = Galaxy32::new(client);
        dev.get_routing(0).await?;

        let props = &announce.properties;
        let model = props
            .device_name
            .clone()
            .unwrap_or_else(|| "Galaxy32".to_owned());
        let serial = props.serial_number.clone();
        let info = DeviceInfo {
            id: DeviceId::from_parts(
                "antelope",
                &model.to_lowercase(),
                serial.as_deref().unwrap_or(&announce.uuid),
            ),
            vendor: "Antelope Audio".to_owned(),
            model,
            serial,
            firmware: props.firmware_version.clone(),
            transport: Transport::Tcp {
                addr: addr.to_string(),
                via: Some(format!(
                    "Antelope Manager Server {}",
                    props.server_version.as_deref().unwrap_or("?")
                )),
            },
            online: true,
        };

        let afx = AfxCatalog::load()?;
        let catalog = Catalog {
            afx_options: afx_options(&afx),
            cyclic: cyclic::catalog(),
        };
        let (events, _) = broadcast::channel(1024);
        let online = Arc::new(AtomicBool::new(true));
        let afx_state: AfxShared = Arc::default();
        let pump = tokio::spawn(pump(
            dev.client().subscribe(),
            PumpCtx {
                events: events.clone(),
                online: Arc::clone(&online),
                afx_state: Arc::clone(&afx_state),
                afx: afx.clone(),
                cyclic: catalog.cyclic.clone(),
            },
        ));
        Ok(Self {
            inner: Arc::new(Inner {
                dev,
                info,
                online,
                events,
                op_lock: tokio::sync::Mutex::new(()),
                afx,
                catalog,
                afx_state,
                schedule: Mutex::new(Schedule::new(tokio::time::Instant::now())),
                pump,
                mirror: Mutex::new(None),
                refresher: Mutex::new(None),
            }),
        }
        .start_mirror())
    }

    /// Start the task that keeps the mirror current: it applies every
    /// event this adapter emits, and every [`MIRROR_REFRESH`] re-reads
    /// the sections that are due (emitting whatever changed behind our
    /// back).
    fn start_mirror(self) -> Self {
        let weak = Arc::downgrade(&self.inner);
        let rx = self.inner.events.subscribe();
        let task = tokio::spawn(mirror_task(weak, rx));
        *self.inner.refresher.lock() = Some(task);
        self
    }

    /// The router's groups and this adapter's identity, with no routes
    /// or params: what every refresh fills in.
    fn frame(&self) -> DeviceSnapshot {
        let group = |id: &str, name: &str, channels: u16| PortGroup {
            id: id.to_owned(),
            name: name.to_owned(),
            channels,
        };
        DeviceSnapshot {
            info: DeviceAdapter::info(self),
            inputs: SOURCE_TYPES
                .iter()
                .map(|s| group(s.id, s.name, s.channels))
                .collect(),
            outputs: OUTPUT_PAGES
                .iter()
                .map(|p| group(p.id, p.name, p.channels))
                .collect(),
            routes: Vec::new(),
            params: Vec::new(),
        }
    }

    /// Read `sections` from the device, without taking the op lock.
    async fn read(&self, sections: &[Section]) -> Result<Fresh, DeviceError> {
        let mut fresh = Fresh {
            routes: None,
            sections: Vec::new(),
            free: self.to_params(self.state_values()),
        };
        for &s in sections {
            let params = match s {
                Section::Routing => {
                    fresh.routes = Some(self.routes().await?);
                    continue;
                }
                Section::Mixer => self.to_params(self.mixer_params().await?),
                Section::Reverb => self.to_params(self.reverb_params().await?),
                Section::Links => self.to_params(self.link_params().await?),
                Section::Trims => self.to_params(self.trim_params().await?),
                Section::Sections => self.to_params(self.read_sections().await),
                Section::Afx => {
                    // Insert configs are re-read with their strips.
                    self.inner.afx_state.lock().configs.clear();
                    self.afx_params().await?
                }
            };
            fresh.sections.push((s, params));
        }
        Ok(fresh)
    }

    /// Re-read the device (`mode` says how much) into the mirror and emit
    /// an event for everything that differs from it.
    async fn refresh_mirror(&self, mode: Refresh) -> Result<DeviceSnapshot, DeviceError> {
        let (snap, old) = {
            let _g = self.inner.op_lock.lock().await;
            let has_mirror = self.inner.mirror.lock().is_some();
            if mode == Refresh::IfStale
                && let Some(snap) = self.inner.mirror.lock().clone()
            {
                return Ok(snap);
            }
            let now = tokio::time::Instant::now();
            let sections = if has_mirror && mode == Refresh::Due {
                self.inner.schedule.lock().due(now)
            } else {
                Section::ALL.to_vec()
            };
            let fresh = self.read(&sections).await?;
            self.inner.schedule.lock().read(&sections, now);
            // Merge into the mirror as it is now, not as it was before
            // the read: events that arrived meanwhile stay applied.
            let catalog = &self.inner.catalog;
            let section_of =
                |path: &str| ParamPath::parse(path, catalog).and_then(|p| Section::of(&p));
            let full = sections.len() == Section::ALL.len();
            let mut mirror = self.inner.mirror.lock();
            if !full && mirror.is_none() {
                // Dropped while we read (lost events): a part can't stand
                // for the whole. Read everything on the next tick.
                drop(mirror);
                self.inner.schedule.lock().mark_all_due(now);
                return Ok(merged(self.frame(), None, fresh, section_of));
            }
            let base = if full { None } else { mirror.clone() };
            let snap = merged(self.frame(), base, fresh, section_of);
            let old = mirror.replace(snap.clone());
            drop(mirror);
            (snap, old)
        };
        if let Some(old) = old {
            for ev in diff_events(&old, &snap) {
                self.emit(ev);
            }
        }
        Ok(snap)
    }

    /// Discover for `timeout`, then try the control endpoints of the
    /// device with `serial` (any Galaxy if `None`) best-first, keeping the
    /// first that answers a read.
    ///
    /// Every attempt costs a real session on the Manager Server, so this
    /// listens first and then tries a small number of ranked endpoints —
    /// it does not connect to everything it hears. Connecting to each
    /// announced endpoint in turn is what tore the Thunderbolt device
    /// down: the server keeps announcing endpoints whose sessions have
    /// ended, so "try them all" means a connect every couple of seconds,
    /// forever, and its heartbeat to the hardware does not survive that.
    ///
    /// # Errors
    /// Discovery failure or no usable endpoint.
    pub async fn discover_and_connect(serial: Option<&str>, timeout: Duration) -> Result<Self> {
        let listener = Listener::bind()?;
        let now = tokio::time::Instant::now();
        let deadline = now.checked_add(timeout).unwrap_or(now);
        let mut announces = Vec::new();
        while let Ok(recv) = tokio::time::timeout_at(deadline, listener.recv()).await {
            announces.push(recv?);
        }
        Self::connect_from_announces(announces, serial).await
    }

    /// [`Self::discover_and_connect`] after the listening: of the
    /// `announces` heard, try the control endpoints of the device with
    /// `serial` (any Galaxy if `None`) best-first, keeping the first that
    /// answers a read. Where the announces come from is the caller's (the
    /// family's announce source; a test's fake).
    ///
    /// # Errors
    /// No usable endpoint.
    pub async fn connect_from_announces(
        announces: Vec<Announce>,
        serial: Option<&str>,
    ) -> Result<Self> {
        let mut tried: HashSet<SocketAddr> = HashSet::new();
        let mut heard: Vec<(SocketAddr, Announce)> = Vec::new();
        for a in announces {
            if !a.is_control() || serial.is_some_and(|s| a.serial() != Some(s)) {
                continue;
            }
            let Some(addr) = a.socket_addr() else {
                continue;
            };
            if tried.insert(addr) {
                heard.push((addr, a));
            }
        }
        if heard.is_empty() {
            return Err(AntelopeError::NotFound(format!(
                "no control endpoint announced (serial {serial:?})"
            )));
        }

        // Endpoints for sessions that have ended never answer, and
        // connecting to one is not free — it is a session the server
        // sets up and tears down, and enough of that breaks its
        // heartbeat to the hardware. So when everything announced is an
        // ended session, say so and connect to nothing: the server is in
        // a state only it can leave, and hammering it is what put it
        // there.
        let considered = heard.len();
        let mut order: Vec<(SocketAddr, Announce)> =
            heard.into_iter().filter(|(_, a)| a.looks_live()).collect();
        if order.is_empty() {
            return Err(AntelopeError::NotFound(format!(
                "{considered} control endpoint(s) announced, all for sessions that have ended \
                 (firmware reported as 0.00) — the Manager Server has no live session for this \
                 device; restarting it, or the device panel, gives it one"
            )));
        }
        // Loopback before LAN: same server, shorter path.
        order.sort_by_key(|(addr, _)| !addr.ip().is_loopback());
        order.truncate(MAX_ENDPOINT_ATTEMPTS);

        let mut last_err = None;
        for (addr, a) in order {
            match Self::connect(addr, &a).await {
                Ok(adapter) => return Ok(adapter),
                Err(e) => {
                    tracing::info!(%addr, error = %e, "antelope: endpoint rejected");
                    last_err = Some(e);
                }
            }
        }
        Err(AntelopeError::NotFound(last_err.map_or_else(
            || format!("no usable control endpoint of {considered} announced"),
            |e| {
                format!(
                    "no endpoint answered reads ({considered} announced, tried {}; last error: {e})",
                    considered.min(MAX_ENDPOINT_ATTEMPTS)
                )
            },
        )))
    }

    /// Typed operations / raw escape hatch (`raw_call`, `raw_request`).
    #[must_use]
    pub fn device(&self) -> &Galaxy32 {
        &self.inner.dev
    }

    /// The AFX catalog parsed from the server schema.
    #[must_use]
    pub fn afx_catalog(&self) -> &AfxCatalog {
        &self.inner.afx
    }

    fn emit(&self, ev: DeviceEvent) {
        // Patch the mirror before anyone hears about it, so a `current`
        // right after a confirmed write already has the new value (the
        // mirror task applies the same event again — idempotent).
        {
            let mut mirror = self.inner.mirror.lock();
            if let Some(snap) = mirror.as_mut()
                && apply_event(snap, &ev) == MirrorUpdate::Stale
            {
                *mirror = None;
            }
        }
        // No subscribers is fine.
        let _ = self.inner.events.send(ev);
    }

    /// Resolve an AFX strip/slot (0-based) to its loaded insert.
    async fn afx_slot(&self, strip: u8, slot: u8) -> Result<AfxSlot> {
        self.inner
            .dev
            .get_afx_strip(strip)
            .await?
            .get(usize::from(slot))
            .copied()
            .ok_or_else(|| {
                AntelopeError::Invalid(format!("AFX strip {strip} slot {slot} is empty"))
            })
    }

    /// Write a whole AFX instance config: `values` are all of the loaded
    /// effect's fields in schema order. `strip`/`slot` are 1-based. Read
    /// back from the device when the effect has a per-instance read.
    ///
    /// # Errors
    /// Empty slot, unknown effect, bad arity/range, socket failure, or a
    /// read-back that disagrees.
    pub async fn set_afx_conf(&self, strip: u8, slot: u8, values: &[Value]) -> Result<()> {
        let (s, k) = (strip.saturating_sub(1), slot.saturating_sub(1));
        let _g = self.inner.op_lock.lock().await;
        let ins = self.afx_slot(s, k).await?;
        self.send_afx_conf(ins, values).await.map(|_| ())
    }

    /// Send `values` as `ins`'s whole config and confirm it; returns the
    /// config the device now reports (what was sent, for an effect that
    /// can't be read).
    async fn send_afx_conf(&self, ins: AfxSlot, values: &[Value]) -> Result<AfxConfig> {
        let effect = self.inner.afx.by_type(ins.effect).ok_or_else(|| {
            AntelopeError::Invalid(format!("AFX type {} not in schema", ins.effect))
        })?;
        let call = effect.encode(ins.inst, values)?;
        self.inner.dev.send(&call).await?;
        let dev = &self.inner.dev;
        let confirmed = if effect.get_method.is_some() {
            confirm(
                &effect.name,
                || dev.get_afx_config(effect, ins.inst),
                |c| afx_values_match(&c.values, values),
            )
            .await?
        } else {
            let enabled = self.afx_config(ins).await.is_none_or(|c| c.enabled);
            AfxConfig {
                enabled,
                values: values.to_vec(),
            }
        };
        self.inner
            .afx_state
            .lock()
            .configs
            .insert((ins.effect, ins.inst), confirmed.clone());
        Ok(confirmed)
    }

    /// `ins`'s config: the cached one, else read from the device (and
    /// cached). `None` when the effect can't be read and nothing was
    /// written to it.
    async fn afx_config(&self, ins: AfxSlot) -> Option<AfxConfig> {
        let key = (ins.effect, ins.inst);
        let cached = self.inner.afx_state.lock().configs.get(&key).cloned();
        if cached.is_some() {
            return cached;
        }
        let effect = self.inner.afx.by_type(ins.effect)?;
        effect.get_method.as_ref()?;
        match self.inner.dev.get_afx_config(effect, ins.inst).await {
            Ok(c) => {
                self.inner.afx_state.lock().configs.insert(key, c.clone());
                Some(c)
            }
            Err(e) => {
                tracing::debug!(effect = %effect.name, inst = ins.inst, error = %e, "antelope: AFX config read failed");
                None
            }
        }
    }

    async fn write(&self, path: &str, p: ParamPath, value: ParamValue) -> Result<(), DeviceError> {
        match p {
            ParamPath::Strip { mixer, ch, field } => {
                self.write_strip(path, mixer, ch, field, &value).await
            }
            ParamPath::Reverb { mixer, field } => {
                self.write_reverb(path, mixer, field, value).await
            }
            ParamPath::MonitorToggle(_)
            | ParamPath::MonitorVolume
            | ParamPath::SyncSource
            | ParamPath::SampleRate => self.write_state(path, &p, value).await,
            ParamPath::TrimControl(bank) | ParamPath::TrimLevel { bank, .. } => {
                self.write_trim(path, bank, &p, value).await
            }
            ParamPath::MeasuredRate
            | ParamPath::Locked
            | ParamPath::SurroundGlobal(_)
            | ParamPath::HdxDelay { .. } => Err(DeviceError::ReadOnly(path.to_owned())),
            ParamPath::Link { table, pair } => self.write_link(path, table, pair, value).await,
            ParamPath::AfxEffect { strip, slot } => {
                self.write_afx_effect(path, strip, slot, &value).await
            }
            ParamPath::AfxField { strip, slot, field } => {
                self.write_afx_field(path, (strip, slot), &field, value)
                    .await
            }
            ParamPath::AfxBypass { strip, slot } => {
                self.write_afx_bypass(path, (strip, slot), value).await
            }
            ParamPath::PanningLaw
            | ParamPath::MicEmu { .. }
            | ParamPath::Surround { .. }
            | ParamPath::SurroundEq { .. } => self.write_section(path, &p, value).await,
            ParamPath::Cyclic(i) => self.write_cyclic(path, i, value).await,
        }
    }

    fn changed(&self, path: &str, value: ParamValue) {
        self.emit(DeviceEvent::ParamChanged {
            path: path.to_owned(),
            value,
        });
    }

    async fn write_reverb(
        &self,
        path: &str,
        mixer: u8,
        field: &str,
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let dev = &self.inner.dev;
        let mut r = dev.get_reverb(mixer).await?;
        r.set(field, want_u8(path, &value)?);
        dev.set_reverb(&r).await?;
        confirm(path, || dev.get_reverb(mixer), |x| *x == r).await?;
        self.changed(&reverb_path(mixer, field), value);
        Ok(())
    }

    /// Monitor and clock: confirmed in the cyclic state.
    async fn write_state(
        &self,
        path: &str,
        p: &ParamPath,
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let dev = &self.inner.dev;
        let not_confirmed = || AntelopeError::NotConfirmed(path.to_owned());
        match p {
            ParamPath::MonitorToggle(t) => {
                let (t, on) = (*t, want_toggle(path, &value)?);
                dev.set_monitor_toggle(t, MONITOR_OUTPUT, on).await?;
                dev.wait_state(STATE_CONFIRM_TIMEOUT, |s| s.monitor_toggle(t) == on)
                    .await
                    .ok_or_else(not_confirmed)?;
            }
            ParamPath::MonitorVolume => {
                let ParamValue::Int(n) = value else {
                    return Err(invalid(path, "expected an integer"));
                };
                let vol = u16::try_from(n).map_err(|_| invalid(path, "expected 0..=65535"))?;
                dev.set_monitor_volume(MONITOR_OUTPUT, vol).await?;
                dev.wait_state(STATE_CONFIRM_TIMEOUT, |s| s.monitor.volume == vol)
                    .await
                    .ok_or_else(not_confirmed)?;
            }
            ParamPath::SyncSource => {
                let i = want_u8(path, &value)?;
                dev.set_sync_source_index(i).await?;
                dev.wait_state(CLOCK_CONFIRM_TIMEOUT, |s| s.sync_source == i)
                    .await
                    .ok_or_else(not_confirmed)?;
            }
            ParamPath::SampleRate => {
                let i = want_u8(path, &value)?;
                let hz = *SAMPLE_RATES
                    .get(usize::from(i))
                    .ok_or_else(|| invalid(path, "sample rate index out of range"))?;
                dev.set_sample_rate_index(i).await?;
                dev.wait_state(CLOCK_CONFIRM_TIMEOUT, |s| s.sample_rate == hz)
                    .await
                    .ok_or_else(not_confirmed)?;
            }
            _ => return Err(DeviceError::UnknownParam(path.to_owned())),
        }
        self.changed(path, value);
        Ok(())
    }

    async fn write_strip(
        &self,
        path: &str,
        mixer: u8,
        ch: u8,
        field: StripField,
        value: &ParamValue,
    ) -> Result<(), DeviceError> {
        let dev = &self.inner.dev;
        let mut s = dev.get_mixer_strip(mixer, ch).await?;
        match (field, value) {
            (StripField::Level, ParamValue::Level(db)) => {
                s.level = params::db_attenuation(*db).ok_or_else(|| invalid(path, "bad dB"))?;
            }
            (StripField::Send, ParamValue::Level(db)) => {
                s.send = params::db_attenuation(*db).ok_or_else(|| invalid(path, "bad dB"))?;
            }
            (StripField::Pan, ParamValue::Pan(p)) => {
                s.pan = params::f64_pan(*p).ok_or_else(|| invalid(path, "bad pan"))?;
            }
            (StripField::Mute, v) => s.mute = u8::from(want_toggle(path, v)?),
            (StripField::Solo, v) => s.solo = u8::from(want_toggle(path, v)?),
            _ => return Err(invalid(path, "value type doesn't fit the field")),
        }
        dev.set_mixer_strip(mixer, ch, &s).await?;
        let rb = confirm(path, || dev.get_mixer_strip(mixer, ch), |r| *r == s).await?;
        for f in StripField::ALL {
            self.emit(DeviceEvent::ParamChanged {
                path: strip_path(mixer, ch, f),
                value: strip_value(f, rb),
            });
        }
        Ok(())
    }

    async fn write_trim(
        &self,
        path: &str,
        bank: TrimBank,
        p: &ParamPath,
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let dev = &self.inner.dev;
        let mut cfg = dev.get_trim_config(bank.id()).await?;
        cfg.levels.truncate(ROUTING_SLOTS);
        match (p, &value) {
            (ParamPath::TrimControl(_), v) => {
                let c = want_u8(path, v)?;
                if c > 1 {
                    return Err(invalid(path, "0 = ALL, 1 = MANUAL"));
                }
                cfg.control = c;
            }
            (ParamPath::TrimLevel { ch, .. }, ParamValue::Level(db)) => {
                let l = bank
                    .level(*db)
                    .ok_or_else(|| invalid(path, "level out of range"))?;
                *cfg.levels
                    .get_mut(usize::from(*ch))
                    .ok_or_else(|| invalid(path, "no such channel"))? = l;
            }
            _ => return Err(invalid(path, "expected a level in dB")),
        }
        dev.set_trim_config(&cfg).await?;
        confirm(
            path,
            || dev.get_trim_config(bank.id()),
            |r| {
                r.control == cfg.control
                    && r.levels.get(..ROUTING_SLOTS) == Some(cfg.levels.as_slice())
            },
        )
        .await?;
        self.changed(path, value);
        Ok(())
    }

    async fn write_link(
        &self,
        path: &str,
        table: &'static tables::LinkTable,
        pair: u8,
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let linked = want_toggle(path, &value)?;
        let dev = &self.inner.dev;
        dev.send(&stereo_link_call(table, pair, linked)?).await?;
        confirm(
            path,
            || dev.get_links(table),
            |flags| flags.get(usize::from(pair)) == Some(&linked),
        )
        .await?;
        self.changed(path, value);
        Ok(())
    }

    async fn write_afx_effect(
        &self,
        path: &str,
        strip: u8,
        slot: u8,
        value: &ParamValue,
    ) -> Result<(), DeviceError> {
        let dev = &self.inner.dev;
        let ty = want_u8(path, value)?;
        if ty != 0 && self.inner.afx.by_type(ty).is_none() {
            return Err(invalid(path, format!("unknown AFX type {ty}")));
        }
        let mut chain = dev.get_afx_strip(strip).await?;
        let idx = usize::from(slot);
        if ty == 0 {
            if idx < chain.len() {
                chain.remove(idx);
            }
        } else {
            let inst = dev.allocate_afx_instance(ty).await?;
            let ins = AfxSlot { effect: ty, inst };
            match chain.get_mut(idx) {
                Some(s) => *s = ins,
                None => chain.push(ins),
            }
        }
        dev.set_afx_strip(strip, &chain).await?;
        confirm(path, || dev.get_afx_strip(strip), |r| *r == chain).await?;
        // The chain moved: where each instance sits, and what a new one
        // holds, are re-read on the next refresh.
        self.inner.afx_state.lock().places.clear();
        self.inner
            .schedule
            .lock()
            .mark_due(Section::Afx, tokio::time::Instant::now());
        for (k, s) in (0..).zip(0..AFX_SLOTS) {
            let t = chain.get(s).map_or(0, |x| x.effect);
            self.emit(DeviceEvent::ParamChanged {
                path: afx_effect_path(strip, k),
                value: ParamValue::Enum(u32::from(t)),
            });
        }
        Ok(())
    }

    async fn write_afx_field(
        &self,
        path: &str,
        (strip, slot): (u8, u8),
        field: &str,
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let ins = self.afx_slot(strip, slot).await?;
        let effect = self
            .inner
            .afx
            .by_type(ins.effect)
            .ok_or_else(|| invalid(path, format!("AFX type {} not in schema", ins.effect)))?;
        let fi = effect
            .field_index(field)
            .ok_or_else(|| DeviceError::UnknownParam(path.to_owned()))?;
        let mut values = self
            .afx_config(ins)
            .await
            .map(|c| c.values)
            .ok_or_else(|| {
                DeviceError::Unsupported(format!(
                    "{path}: {} has no per-instance read, so its other fields are unknown; \
                     write the whole config with Galaxy32Adapter::set_afx_conf first",
                    effect.name
                ))
            })?;
        let v = afx_wire_value(&value).ok_or_else(|| invalid(path, "expected a number"))?;
        *values
            .get_mut(fi)
            .ok_or_else(|| invalid(path, "field index"))? = v;
        let confirmed = self.send_afx_conf(ins, &values).await?;
        let field_def = effect.fields.get(fi);
        let read_back = confirmed.values.get(fi).zip(field_def);
        self.changed(
            path,
            read_back.map_or(value, |(v, f)| afx_field_value(f, v)),
        );
        Ok(())
    }

    async fn write_afx_bypass(
        &self,
        path: &str,
        (strip, slot): (u8, u8),
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let bypass = want_toggle(path, &value)?;
        let ins = self.afx_slot(strip, slot).await?;
        let effect = self
            .inner
            .afx
            .by_type(ins.effect)
            .ok_or_else(|| invalid(path, format!("AFX type {} not in schema", ins.effect)))?;
        let dev = &self.inner.dev;
        dev.send(&afx_bypass_call(ins, !bypass)).await?;
        if effect.get_method.is_some() {
            let c = confirm(
                path,
                || dev.get_afx_config(effect, ins.inst),
                |c| c.enabled != bypass,
            )
            .await?;
            self.inner
                .afx_state
                .lock()
                .configs
                .insert((ins.effect, ins.inst), c);
        }
        self.changed(path, value);
        Ok(())
    }

    /// Panning law, mic emulation, surround: read-modify-write of their
    /// section, confirmed by reading it back (the event puts the
    /// confirmed value in the mirror).
    async fn write_section(
        &self,
        path: &str,
        p: &ParamPath,
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let dev = &self.inner.dev;
        match p {
            ParamPath::PanningLaw => {
                let i = want_u8(path, &value)?;
                dev.send(&panning_law_call(i)?).await?;
                confirm(path, || dev.get_panning_law(), |x| *x == i).await?;
            }
            ParamPath::MicEmu { ch, field } => {
                let v = want_u8(path, &value)?;
                let mut emus = dev.get_mic_emulations().await?;
                let e: &mut MicEmulation = emus
                    .get_mut(usize::from(*ch))
                    .ok_or_else(|| invalid(path, "no such mic emulation"))?;
                e.set(field, v);
                let want = *e;
                dev.send(&mic_emulation_call(*ch, &want)?).await?;
                confirm(
                    path,
                    || dev.get_mic_emulations(),
                    |r| r.get(usize::from(*ch)) == Some(&want),
                )
                .await?;
            }
            ParamPath::Surround { ch, .. } | ParamPath::SurroundEq { ch, .. } => {
                let mut s = dev.get_surround(*ch).await?;
                set_surround_field(&mut s, p, want_int(path, &value)?)
                    .ok_or_else(|| invalid(path, "value out of range"))?;
                dev.send(&surround_call(*ch, &s)?).await?;
                confirm(path, || dev.get_surround(*ch), |r| *r == s).await?;
            }
            _ => return Err(DeviceError::UnknownParam(path.to_owned())),
        }
        self.changed(path, value);
        Ok(())
    }

    /// A cyclic-state param: its own setter, confirmed in the cyclic
    /// state.
    async fn write_cyclic(
        &self,
        path: &str,
        index: usize,
        value: ParamValue,
    ) -> Result<(), DeviceError> {
        let c = self
            .inner
            .catalog
            .cyclic
            .get(index)
            .ok_or_else(|| DeviceError::UnknownParam(path.to_owned()))?;
        let target = c
            .target
            .ok_or_else(|| DeviceError::ReadOnly(path.to_owned()))?;
        let n = match &value {
            ParamValue::Toggle(b) => i64::from(*b),
            v => want_int(path, v)?,
        };
        self.inner.dev.send(&cyclic_write_call(target, n)?).await?;
        let pointer = c.pointer.clone();
        self.wait_cyclic(&pointer, n)
            .await
            .ok_or_else(|| AntelopeError::NotConfirmed(path.to_owned()))?;
        self.changed(path, value);
        Ok(())
    }

    /// Poll the cyclic state until `pointer` reads `want`.
    async fn wait_cyclic(&self, pointer: &str, want: i64) -> Option<()> {
        let client = self.inner.dev.client();
        let poll = async {
            loop {
                let now = client
                    .latest_state()
                    .and_then(|s| s.pointer(pointer).and_then(Value::as_i64));
                if now == Some(want) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(STATE_CONFIRM_TIMEOUT, poll).await.ok()
    }

    async fn routes(&self) -> Result<Vec<Crosspoint>> {
        let mut out = Vec::new();
        for p in &OUTPUT_PAGES {
            let page = self.inner.dev.get_routing(p.page).await?;
            out.extend(page_crosspoints(p.page, &page.slots));
        }
        Ok(out)
    }

    fn param(&self, path: String, value: ParamValue) -> Option<Param> {
        let p = ParamPath::parse(&path, &self.inner.catalog)?;
        let d = describe(&p, &self.inner.catalog);
        Some(Param {
            path,
            label: d.label,
            kind: d.kind,
            value,
            writable: d.writable,
            disruptive: d.disruptive,
        })
    }

    fn to_params(&self, raw: Vec<(String, ParamValue)>) -> Vec<Param> {
        raw.into_iter()
            .filter_map(|(p, v)| self.param(p, v))
            .collect()
    }

    async fn mixer_params(&self) -> Result<Vec<(String, ParamValue)>> {
        let mut raw = Vec::new();
        for m in 0..MIXERS {
            let strips = self.inner.dev.get_mixer(m).await?;
            for (ch, s) in (0..=MIXER_STRIPS).zip(&strips) {
                raw.extend(StripField::ALL.map(|f| (strip_path(m, ch, f), strip_value(f, *s))));
            }
        }
        Ok(raw)
    }

    async fn reverb_params(&self) -> Result<Vec<(String, ParamValue)>> {
        let mut raw = Vec::new();
        for m in 0..MIXERS {
            let r = self.inner.dev.get_reverb(m).await?;
            raw.extend(super::ops::ReverbConfig::FIELDS.map(|f| {
                let v = r.get(f).unwrap_or_default();
                let value = if f == "on" {
                    ParamValue::Toggle(v != 0)
                } else {
                    ParamValue::Int(i64::from(v))
                };
                (reverb_path(m, f), value)
            }));
        }
        Ok(raw)
    }

    /// Monitor, clock and the cyclic catalog, from the latest cyclic
    /// state (no request).
    fn state_values(&self) -> Vec<(String, ParamValue)> {
        let dev = &self.inner.dev;
        let mut raw = dev.state().map(|s| state_params(&s)).unwrap_or_default();
        if let Some(contents) = dev.client().latest_state() {
            raw.extend(cyclic::values(&self.inner.catalog.cyclic, &contents));
        }
        raw
    }

    /// Stereo links: what the derived port names pair by.
    async fn link_params(&self) -> Result<Vec<(String, ParamValue)>> {
        let mut raw = Vec::new();
        for table in &tables::LINK_TABLES {
            let flags = match self.inner.dev.get_links(table).await {
                Ok(f) => f,
                // A read-only table is extra information: losing it must
                // not cost the routing and mixers.
                Err(e) if !table.writable => {
                    tracing::warn!(table = table.key, error = %e, "antelope: link table read failed");
                    continue;
                }
                Err(e) => return Err(e),
            };
            raw.extend(
                (0..=u8::MAX)
                    .zip(flags)
                    .map(|(pair, on)| (params::link_path(table, pair), ParamValue::Toggle(on))),
            );
        }
        Ok(raw)
    }

    async fn trim_params(&self) -> Result<Vec<(String, ParamValue)>> {
        let mut raw = Vec::new();
        for bank in TrimBank::ALL {
            let cfg = self.inner.dev.get_trim_config(bank.id()).await?;
            raw.push((
                trim_control_path(bank),
                ParamValue::Enum(u32::from(cfg.control)),
            ));
            raw.extend(
                (0..)
                    .zip(cfg.levels.iter().take(ROUTING_SLOTS))
                    .map(|(ch, l)| (trim_path(bank, ch), bank.value(*l))),
            );
        }
        Ok(raw)
    }

    /// The sections, in order, stopping at the first that fails: each
    /// unanswered request brings the server nearer its breaker, so a
    /// failure leaves the rest for the next refresh instead of asking on.
    /// What was read before it is kept.
    async fn read_sections(&self) -> Vec<(String, ParamValue)> {
        let mut raw = Vec::new();
        if let Err(e) = self.read_sections_into(&mut raw).await {
            tracing::warn!(error = %e, read = raw.len(), "antelope: section reads stopped early");
        }
        raw
    }

    async fn read_sections_into(&self, raw: &mut Vec<(String, ParamValue)>) -> Result<()> {
        let dev = &self.inner.dev;
        raw.push((
            "mixer/panning_law".to_owned(),
            ParamValue::Enum(u32::from(dev.get_panning_law().await?)),
        ));
        for (ch, e) in (0..).zip(dev.get_mic_emulations().await?) {
            raw.extend(MicEmulation::FIELDS.iter().filter_map(|f| {
                Some((mic_emu_path(ch, f), ParamValue::Int(i64::from(e.get(f)?))))
            }));
        }
        for ch in 0..u8::try_from(SURROUND_CHANNELS).unwrap_or(u8::MAX) {
            raw.extend(surround_values(ch, &dev.get_surround(ch).await?));
        }
        raw.extend(
            sections::surround_global_fields(&dev.get_surround_global().await?)
                .into_iter()
                .map(|(f, v)| (format!("surround/global/{f}"), ParamValue::Int(v))),
        );
        for (bank, delays) in (1_u16..).zip(dev.get_hdx_delays().await?) {
            raw.extend((1_u16..).zip(delays).map(|(ch, d)| {
                (
                    format!("hdx/delays/{bank}/{ch}"),
                    ParamValue::Int(i64::from(d)),
                )
            }));
        }
        Ok(())
    }

    /// Every AFX slot's effect, and for each loaded insert its bypass and
    /// its fields (read from the device once, then kept current).
    async fn afx_params(&self) -> Result<Vec<Param>> {
        let mut out = Vec::new();
        let mut places = HashMap::new();
        for strip in 0..AFX_STRIPS {
            let chain = self.inner.dev.get_afx_strip(strip).await?;
            for (k, s) in (0..).zip(0..AFX_SLOTS) {
                let ins = chain.get(s).copied();
                out.extend(self.param(
                    afx_effect_path(strip, k),
                    ParamValue::Enum(u32::from(ins.map_or(0, |x| x.effect))),
                ));
                let Some(ins) = ins else { continue };
                places.insert((ins.effect, ins.inst), (strip, k));
                out.extend(self.insert_params(strip, k, ins).await);
            }
        }
        self.inner.afx_state.lock().places = places;
        Ok(out)
    }

    async fn insert_params(&self, strip: u8, slot: u8, ins: AfxSlot) -> Vec<Param> {
        let (Some(effect), Some(config)) = (
            self.inner.afx.by_type(ins.effect),
            self.afx_config(ins).await,
        ) else {
            return Vec::new();
        };
        let bypass = self.param(
            afx_path(strip, slot, "bypass"),
            ParamValue::Toggle(!config.enabled),
        );
        let fields = effect
            .fields
            .iter()
            .zip(&config.values)
            .map(|(f, v)| Param {
                path: afx_path(strip, slot, &f.name),
                label: format!(
                    "AFX {} slot {} {} {} (raw)",
                    u16::from(strip).saturating_add(1),
                    u16::from(slot).saturating_add(1),
                    effect.name,
                    f.name
                ),
                kind: afx_field_kind(f),
                value: afx_field_value(f, v),
                writable: effect.generic,
                disruptive: false,
            });
        bypass.into_iter().chain(fields).collect()
    }
}

/// One surround channel's params.
fn surround_values(ch: u8, s: &SurroundChannel) -> Vec<(String, ParamValue)> {
    let scalars = SurroundChannel::FIELDS
        .iter()
        .filter_map(|f| Some((surround_path(ch, f.name), ParamValue::Int(s.get(f.name)?))));
    let bands = (0..)
        .zip(&s.strips)
        .flat_map(|(band, b): (u8, &SurroundBand)| {
            SurroundBand::FIELDS.iter().filter_map(move |f| {
                Some((
                    surround_eq_path(ch, band, f.name),
                    ParamValue::Int(b.get(f.name)?),
                ))
            })
        });
    scalars.chain(bands).collect()
}

/// Set the surround field `p` names, within the panel's range.
fn set_surround_field(s: &mut SurroundChannel, p: &ParamPath, v: i64) -> Option<()> {
    match p {
        ParamPath::Surround { field, .. } => {
            let r = SurroundChannel::FIELDS.iter().find(|f| f.name == *field)?;
            (r.min..=r.max).contains(&v).then_some(())?;
            s.set(field, v)
        }
        ParamPath::SurroundEq { band, field, .. } => {
            let r = SurroundBand::FIELDS.iter().find(|f| f.name == *field)?;
            (r.min..=r.max).contains(&v).then_some(())?;
            s.strips.get_mut(usize::from(*band))?.set(field, v)
        }
        _ => None,
    }
}

/// The call that writes a cyclic param.
fn cyclic_write_call(target: CyclicTarget, n: i64) -> Result<Call> {
    match target {
        CyclicTarget::Write(w) => cyclic_call(w, n),
        CyclicTarget::Volume(output) => {
            let v = u16::try_from(n).map_err(|_| AntelopeError::Invalid(format!("volume {n}")))?;
            Ok(super::ops::monitor_volume_call(output, v))
        }
        CyclicTarget::Mute(output) => Ok(monitor_toggle_call(MonitorToggle::Mute, output, n != 0)),
    }
}

/// Whether an AFX read-back holds the values sent (numbers compared by
/// value: the panel sends some flags as booleans, the device answers
/// integers).
fn afx_values_match(read: &[Value], sent: &[Value]) -> bool {
    let num = |v: &Value| v.as_f64().or_else(|| v.as_bool().map(f64::from));
    read.len() == sent.len()
        && read.iter().zip(sent).all(|(r, s)| match (num(r), num(s)) {
            (Some(a), Some(b)) => (a - b).abs() < 1e-3,
            _ => r == s,
        })
}

fn want_int(path: &str, v: &ParamValue) -> Result<i64, DeviceError> {
    match v {
        ParamValue::Int(n) => Ok(*n),
        ParamValue::Enum(n) => Ok(i64::from(*n)),
        ParamValue::Toggle(b) => Ok(i64::from(*b)),
        _ => Err(invalid(path, "expected an integer")),
    }
}

impl DeviceAdapter for Galaxy32Adapter {
    fn info(&self) -> DeviceInfo {
        let mut i = self.inner.info.clone();
        i.online = self.inner.online.load(Ordering::SeqCst);
        i
    }

    async fn snapshot(&self) -> Result<DeviceSnapshot, DeviceError> {
        self.refresh_mirror(Refresh::Full).await
    }

    /// The mirror (at most [`MIRROR_REFRESH`] behind for changes the
    /// server doesn't notify — routing by other clients, and at most a
    /// minute for a notification that never came; everything we write or
    /// are notified of is applied immediately).
    async fn current(&self) -> Result<DeviceSnapshot, DeviceError> {
        let cached = self.inner.mirror.lock().clone();
        match cached {
            Some(mut snap) => {
                snap.info = DeviceAdapter::info(self);
                Ok(snap)
            }
            None => self.refresh_mirror(Refresh::IfStale).await,
        }
    }

    /// From the cyclic state the server already pushes (~10 Hz): no
    /// request, nothing to switch on or off.
    #[allow(clippy::unused_async_trait_impl)]
    async fn meters(&self) -> Result<DeviceMeters, DeviceError> {
        let online = self.inner.online.load(Ordering::SeqCst);
        let latest = self.inner.dev.client().latest_state();
        Ok(meters::device_meters(online, latest.as_deref()))
    }

    async fn apply_param(
        &self,
        path: &str,
        value: ParamValue,
        guard: WriteGuard,
    ) -> Result<(), DeviceError> {
        let p = ParamPath::parse(path, &self.inner.catalog)
            .ok_or_else(|| DeviceError::UnknownParam(path.to_owned()))?;
        let d = describe(&p, &self.inner.catalog);
        if !d.writable {
            return Err(DeviceError::ReadOnly(path.to_owned()));
        }
        if d.disruptive && guard != WriteGuard::AllowDisruptive {
            return Err(DeviceError::DisruptiveWrite(path.to_owned()));
        }
        if !value.matches(&d.kind) && !matches!(p, ParamPath::AfxField { .. }) {
            return Err(invalid(path, format!("{value:?} doesn't fit {:?}", d.kind)));
        }
        let _g = self.inner.op_lock.lock().await;
        self.write(path, p, value).await
    }

    async fn set_route(
        &self,
        output: ChannelRef,
        source: Option<ChannelRef>,
    ) -> Result<(), DeviceError> {
        let page = tables::output_page_by_id(&output.group)
            .ok_or_else(|| DeviceError::UnknownPort(output.group.clone()))?;
        if output.channel >= page.channels {
            return Err(DeviceError::UnknownPort(output.to_string()));
        }
        let slot = match &source {
            None => RouteSlot::NONE,
            Some(src) => {
                let st = tables::source_type_by_id(&src.group)
                    .ok_or_else(|| DeviceError::UnknownPort(src.group.clone()))?;
                if src.channel >= st.channels {
                    return Err(DeviceError::UnknownPort(src.to_string()));
                }
                RouteSlot {
                    ty: st.ty,
                    ch: u8::try_from(src.channel)
                        .map_err(|_| DeviceError::UnknownPort(src.to_string()))?,
                }
            }
        };
        let idx = usize::from(output.channel);
        let dev = &self.inner.dev;
        let _g = self.inner.op_lock.lock().await;
        let mut cur = dev.get_routing(page.page).await?;
        *cur.slots
            .get_mut(idx)
            .ok_or_else(|| DeviceError::UnknownPort(output.to_string()))? = slot;
        dev.set_routing(page.page, &cur.slots).await?;
        let what = format!("route {output}");
        let rb = confirm(
            &what,
            || dev.get_routing(page.page),
            |r| r.slots == cur.slots,
        )
        .await?;
        let confirmed = rb.slots.get(idx).copied().and_then(params::slot_source);
        self.emit(DeviceEvent::RouteChanged(Crosspoint {
            output,
            source: confirmed,
        }));
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<DeviceEvent> {
        self.inner.events.subscribe()
    }
}

/// What the pump needs besides the client's frames.
struct PumpCtx {
    events: broadcast::Sender<DeviceEvent>,
    online: Arc<AtomicBool>,
    afx_state: AfxShared,
    afx: AfxCatalog,
    cyclic: Vec<CyclicParam>,
}

impl PumpCtx {
    fn send(&self, ev: DeviceEvent) {
        // No subscribers is fine.
        let _ = self.events.send(ev);
    }
}

/// Client frames → device events.
async fn pump(mut rx: broadcast::Receiver<ClientEvent>, ctx: PumpCtx) {
    let mut last: Option<DeviceState> = None;
    let mut last_cyclic: Vec<(String, ParamValue)> = Vec::new();
    loop {
        match rx.recv().await {
            Ok(ClientEvent::Frame(f)) => match &*f {
                ServerFrame::Cyclic {
                    header, contents, ..
                } if header.cmd == CYCLIC_STATE_CMD => {
                    if let Some(s) = DeviceState::from_cyclic(contents) {
                        if last.is_some() {
                            state_events(last.as_ref(), &s)
                                .into_iter()
                                .for_each(|ev| ctx.send(ev));
                        }
                        last = Some(s);
                    }
                    let now = cyclic::values(&ctx.cyclic, contents);
                    if !last_cyclic.is_empty() {
                        changed_values(&last_cyclic, &now).for_each(|ev| ctx.send(ev));
                    }
                    last_cyclic = now;
                }
                ServerFrame::Notification { .. } => {
                    let Some(call) = f.notified_call() else {
                        continue;
                    };
                    let afx_events = afx_notification(&call, &ctx.afx, &mut ctx.afx_state.lock());
                    afx_events
                        .into_iter()
                        .chain(notification_events(&call))
                        .for_each(|ev| ctx.send(ev));
                }
                _ => {}
            },
            Ok(ClientEvent::Closed) => {
                ctx.online.store(false, Ordering::SeqCst);
                ctx.send(DeviceEvent::Offline);
                break;
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::warn!(
                    missed = n,
                    "antelope: event pump lagged; asking for a re-read"
                );
                ctx.send(DeviceEvent::SnapshotReplaced);
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Events for the values of `now` that differ from `before`.
fn changed_values<'a>(
    before: &'a [(String, ParamValue)],
    now: &'a [(String, ParamValue)],
) -> impl Iterator<Item = DeviceEvent> + 'a {
    now.iter()
        .filter(|(p, v)| !before.iter().any(|(bp, bv)| bp == p && bv == v))
        .map(|(path, value)| DeviceEvent::ParamChanged {
            path: path.clone(),
            value: value.clone(),
        })
}

/// Another client's AFX write (`set_<effect>_conf`, `set_afx_bypass`,
/// `set_predefined_preset`): update `state` and say what changed where
/// the instance's place is known.
fn afx_notification(call: &Call, afx: &AfxCatalog, state: &mut AfxState) -> Vec<DeviceEvent> {
    let arg = |i: usize| {
        call.args
            .get(i)
            .and_then(Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
    };
    match call.method.as_str() {
        "set_afx_bypass" => {
            let (Some(inst), Some(ty), Some(enabled)) = (arg(0), arg(1), arg(2)) else {
                return Vec::new();
            };
            if let Some(c) = state.configs.get_mut(&(ty, inst)) {
                c.enabled = enabled != 0;
            }
            state
                .places
                .get(&(ty, inst))
                .map(|&(strip, slot)| DeviceEvent::ParamChanged {
                    path: afx_path(strip, slot, "bypass"),
                    value: ParamValue::Toggle(enabled == 0),
                })
                .into_iter()
                .collect()
        }
        "set_predefined_preset" => {
            // The preset's values aren't in the call: read them again.
            if let (Some(ty), Some(inst)) = (arg(0), arg(1)) {
                state.configs.remove(&(ty, inst));
            }
            Vec::new()
        }
        method => {
            let Some(effect) = afx
                .effects()
                .iter()
                .find(|e| e.generic && e.set_method == method)
            else {
                return Vec::new();
            };
            let (Some(ty), Some(inst), Some(values)) = (arg(0), arg(1), call.args.get(2..)) else {
                return Vec::new();
            };
            let key = (ty, inst);
            let enabled = state.configs.get(&key).is_none_or(|c| c.enabled);
            state.configs.insert(
                key,
                AfxConfig {
                    enabled,
                    values: values.to_vec(),
                },
            );
            let Some(&(strip, slot)) = state.places.get(&key) else {
                return Vec::new();
            };
            effect
                .fields
                .iter()
                .zip(values)
                .map(|(f, v)| DeviceEvent::ParamChanged {
                    path: afx_path(strip, slot, &f.name),
                    value: afx_field_value(f, v),
                })
                .collect()
        }
    }
}

/// The section to re-read for an event the mirror had no place for.
fn unplaced_section(ev: &DeviceEvent, catalog: &Catalog) -> Option<Section> {
    match ev {
        DeviceEvent::ParamChanged { path, .. } => {
            ParamPath::parse(path, catalog).and_then(|p| Section::of(&p))
        }
        DeviceEvent::RouteChanged(_) => Some(Section::Routing),
        DeviceEvent::SnapshotReplaced | DeviceEvent::Online | DeviceEvent::Offline => None,
    }
}

/// The mirror after a refresh: the router and every section `fresh`
/// read come from it, the rest from `base` (the mirror as events have
/// kept it); the cyclic-state params always come from `fresh`. Params
/// are in [`Section::ALL`] order with the free ones after the reverbs,
/// whatever was read. `Sections` is overlaid rather than replaced: its
/// read stops at the first failure, and what it didn't get keeps its
/// last value.
fn merged(
    frame: DeviceSnapshot,
    base: Option<DeviceSnapshot>,
    fresh: Fresh,
    section_of: impl Fn(&str) -> Option<Section>,
) -> DeviceSnapshot {
    let Fresh {
        routes,
        sections,
        mut free,
    } = fresh;
    let (base_routes, base_params) = base.map(|b| (b.routes, b.params)).unwrap_or_default();
    let mut by_section: HashMap<Section, Vec<Param>> = HashMap::new();
    for p in base_params {
        if let Some(s) = section_of(&p.path) {
            by_section.entry(s).or_default().push(p);
        }
    }
    for (s, params) in sections {
        let slot = by_section.entry(s).or_default();
        if s == Section::Sections {
            overlay(slot, params);
        } else {
            *slot = params;
        }
    }
    let mut params = Vec::new();
    for s in Section::ALL {
        params.extend(by_section.remove(&s).unwrap_or_default());
        if s == Section::Reverb {
            params.append(&mut free);
        }
    }
    DeviceSnapshot {
        routes: routes.unwrap_or(base_routes),
        params,
        ..frame
    }
}

/// `fresh` over `into`: same paths take the new value, new paths are
/// added at the end.
fn overlay(into: &mut Vec<Param>, fresh: Vec<Param>) {
    for p in fresh {
        match into.iter_mut().find(|q| q.path == p.path) {
            Some(q) => *q = p,
            None => into.push(p),
        }
    }
}

/// Keep the mirror current (see [`Galaxy32Adapter::start_mirror`]).
async fn mirror_task(weak: Weak<Inner>, mut rx: broadcast::Receiver<DeviceEvent>) {
    let mut tick = tokio::time::interval(MIRROR_REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            ev = rx.recv() => {
                let Some(inner) = weak.upgrade() else { break };
                let mut mirror = inner.mirror.lock();
                match ev {
                    Ok(ev) => {
                        let Some(snap) = mirror.as_mut() else { continue };
                        match apply_event(snap, &ev) {
                            MirrorUpdate::Stale => *mirror = None,
                            // A notified change the mirror can't place (a
                            // new insert's fields): re-read its section.
                            MirrorUpdate::Unknown => {
                                if let Some(s) = unplaced_section(&ev, &inner.catalog) {
                                    inner.schedule.lock().mark_due(s, tokio::time::Instant::now());
                                }
                            }
                            MirrorUpdate::Applied | MirrorUpdate::Ignored => {}
                        }
                    }
                    // Missed events: the mirror can't be trusted.
                    Err(broadcast::error::RecvError::Lagged(_)) => *mirror = None,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = tick.tick() => {
                let Some(inner) = weak.upgrade() else { break };
                let adapter = Galaxy32Adapter { inner };
                if !adapter.inner.online.load(Ordering::SeqCst) {
                    continue;
                }
                if let Err(e) = adapter.refresh_mirror(Refresh::Due).await {
                    tracing::debug!(error = %e, "antelope: mirror refresh failed");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use patchbay::device::ParamKind;

    fn p(path: &str, v: i64) -> Param {
        Param {
            path: path.to_owned(),
            label: String::new(),
            kind: ParamKind::Int { min: 0, max: 100 },
            value: ParamValue::Int(v),
            writable: true,
            disruptive: false,
        }
    }

    /// Sections by the first path segment; `free/…` belongs to none.
    fn section_of(path: &str) -> Option<Section> {
        match path.split('/').next()? {
            "mixer" => Some(Section::Mixer),
            "afx" => Some(Section::Afx),
            "sections" => Some(Section::Sections),
            _ => None,
        }
    }

    fn frame() -> DeviceSnapshot {
        DeviceSnapshot {
            info: DeviceInfo {
                id: DeviceId::from_parts("antelope", "galaxy32", "1"),
                vendor: String::new(),
                model: String::new(),
                serial: None,
                firmware: None,
                transport: Transport::Tcp {
                    addr: String::new(),
                    via: None,
                },
                online: true,
            },
            inputs: Vec::new(),
            outputs: Vec::new(),
            routes: Vec::new(),
            params: Vec::new(),
        }
    }

    fn values(s: &DeviceSnapshot) -> Vec<(&str, &ParamValue)> {
        s.params
            .iter()
            .map(|p| (p.path.as_str(), &p.value))
            .collect()
    }

    #[test]
    fn a_partial_read_replaces_its_sections_and_keeps_the_rest() {
        let base = DeviceSnapshot {
            params: vec![
                p("mixer/1", 1),
                p("free/1", 1),
                p("sections/a", 1),
                p("sections/b", 1),
                p("afx/1", 1),
                p("afx/2", 1),
            ],
            ..frame()
        };
        let fresh = Fresh {
            routes: None,
            sections: vec![
                (Section::Afx, vec![p("afx/1", 2)]),
                (
                    Section::Sections,
                    vec![p("sections/b", 2), p("sections/c", 2)],
                ),
            ],
            free: vec![p("free/1", 3)],
        };
        let got = merged(frame(), Some(base), fresh, section_of);
        let int = ParamValue::Int;
        assert_eq!(
            values(&got),
            [
                ("mixer/1", &int(1)),
                ("free/1", &int(3)),
                ("sections/a", &int(1)),
                ("sections/b", &int(2)),
                ("sections/c", &int(2)),
                ("afx/1", &int(2)),
            ],
            "mixer kept, the free value fresh, sections overlaid, the AFX list replaced"
        );
    }
}
