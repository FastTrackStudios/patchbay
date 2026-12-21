//! [`TfAdapter`]: a Yamaha TF console as a generic [`DeviceAdapter`].
//!
//! - **Params only.** Over RCP the TF exposes faders, on keys, sends,
//!   pans, labels, DCA and mute-group masters and scenes — but no input
//!   patch, no output patch and no Dante patch ("Dante Patch from Console:
//!   No"). The adapter therefore reports **no port groups and no
//!   crosspoints**, and [`DeviceAdapter::set_route`] returns
//!   [`DeviceError::Unsupported`]. Dante subscriptions feeding the TF's
//!   NY64-D card belong to a Dante adapter.
//! - **Source of truth is the console.** Every write is `set` (the
//!   console answers `OK set …` with the applied, possibly clamped value)
//!   followed by a `get` read-back; the event carries the read-back.
//!   `NOTIFY set` lines (surface, TF Editor, `StageMix`, other RCP clients)
//!   become [`DeviceEvent::ParamChanged`].
//! - **Scenes.** A recall changes everything but does not reliably emit
//!   per-parameter NOTIFYs, so after any recall — ours or a NOTIFY'd
//!   `sscurrent_ex`/`ssrecall_ex` — the adapter waits a debounce, re-reads
//!   everything, emits `ParamChanged` for what changed and then
//!   [`DeviceEvent::SnapshotReplaced`]. Recall is disruptive and needs
//!   [`WriteGuard::AllowDisruptive`]; so is scene **store**
//!   (`ssupdate_ex`, which overwrites a scene without asking).
//! - **Meters.** `mtrinfo` lists the meter streams; each channel is a
//!   read-only `meter/…` param. They update only while `meter/on` is set
//!   (this adapter then holds `mtrstart` streams open, renewing them, and
//!   turns itself off after [`TfOptions::meter_hold`]), so a forgotten
//!   watch never streams forever. Changes arrive as `ParamChanged`, at
//!   most one per meter per frame and only when the reading moves.
//!   [`DeviceAdapter::meters`] reads the same values in the shared meter
//!   shape and sets `meter/on` itself, so polling it keeps them coming.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::join_all;
use parking_lot::Mutex;
use patchbay::device::{
    ChannelRef, DeviceAdapter, DeviceError, DeviceEvent, DeviceId, DeviceInfo, DeviceMeters,
    DeviceSnapshot, MeterReading, Param, ParamValue, Transport, WriteGuard,
};
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;

use crate::client::{Client, ClientEvent, ClientOptions, Notification};
use crate::error::{Result, TfError};
use crate::rcp::command::{Command, MAX_SCENE, SceneBank};
use crate::rcp::reply::{MeterFrame, MtrInfo, ParamReply, PrmInfo, SceneCurrent, SceneInfo};
use crate::tf::table::{
    ModelLimits, ParamDef, ParamTable, SceneField, Target, ValueKind, embedded_mtrinfo,
    embedded_prminfo,
};
use crate::tf::values::{decode, encode, meter_db, param_kind};
use crate::tf::vocab::Vocab;

/// Why `set_route` is unsupported.
pub const NO_ROUTING: &str = "Yamaha TF exposes no input, output or Dante patch over RCP; \
     Dante subscriptions belong to a Dante adapter";

const PRMINFO_BATCH: u32 = 16;
const PRMINFO_MAX: u32 = 1024;
const MTRINFO_MAX: u32 = 256;

/// Adapter tuning.
#[derive(Debug, Clone)]
pub struct TfOptions {
    /// Connection options (keepalive, rate limit, reconnect…).
    pub client: ClientOptions,
    /// Explicit device identity (`yamaha:tf1:<this>`). TF1 V4.55 reports
    /// an empty `serialno` and `devicename`, so without this the id falls
    /// back to the console's IP address.
    pub device_id: Option<String>,
    /// Enumerate `prminfo` at connect (else use the embedded TF1 table).
    pub discover_params: bool,
    /// Wait after a scene recall before re-reading (fades, NOTIFY bursts).
    pub rescan_debounce: Duration,
    /// Concurrent `get`s during a full read (the client window also caps).
    pub read_concurrency: usize,
    /// Meter frame interval while `meter/on` (`mtrstart … <ms>`).
    pub meter_interval: Duration,
    /// How often open meter streams are renewed (they lapse otherwise).
    pub meter_renew: Duration,
    /// `meter/on` turns itself off this long after it was last set on.
    pub meter_hold: Duration,
}

impl Default for TfOptions {
    fn default() -> Self {
        Self {
            client: ClientOptions::default(),
            device_id: None,
            discover_params: true,
            rescan_debounce: Duration::from_millis(500),
            // The console answers a burst of 320 pipelined `get`s in
            // ~0.1 s; the full read is round-trip bound, not console bound.
            read_concurrency: 256,
            meter_interval: Duration::from_millis(250),
            meter_renew: Duration::from_secs(5),
            meter_hold: Duration::from_secs(120),
        }
    }
}

/// Current scene as read from the console.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SceneState {
    /// Bank/number/modified.
    pub current: SceneCurrent,
    /// Title from `ssinfo_ex`, if it answered.
    pub title: Option<String>,
}

struct State {
    values: HashMap<String, ParamValue>,
    vocab: Vocab,
}

struct Core {
    client: Client,
    table: ParamTable,
    info: DeviceInfo,
    product: String,
    state: Mutex<State>,
    events: broadcast::Sender<DeviceEvent>,
    online: AtomicBool,
    rescan: Notify,
    /// Wakes the meter task when `meter/on` is written.
    meter_switch: Notify,
    opts: TfOptions,
}

fn invalid(path: &str, reason: impl Into<String>) -> DeviceError {
    DeviceError::InvalidValue {
        target: path.to_owned(),
        reason: reason.into(),
    }
}

/// Parse `A05` / `b22` / `B7` → bank + number.
///
/// # Errors
/// [`TfError::Invalid`] on anything else.
pub fn parse_scene(s: &str) -> Result<(SceneBank, u8)> {
    let bad = || TfError::Invalid(format!("scene {s:?}: expected A00..A99 or B00..B99"));
    let mut chars = s.trim().chars();
    let bank = chars
        .next()
        .and_then(SceneBank::from_letter)
        .ok_or_else(bad)?;
    let n: u8 = chars.as_str().parse().map_err(|_| bad())?;
    if n > MAX_SCENE {
        return Err(bad());
    }
    Ok((bank, n))
}

impl Core {
    fn emit(&self, ev: DeviceEvent) {
        // No subscribers is fine.
        let _ = self.events.send(ev);
    }

    /// Store device-reported values; emit `ParamChanged` for changes.
    fn apply(&self, values: Vec<(String, ParamValue)>, emit: bool) {
        let mut changed = Vec::new();
        let mut st = self.state.lock();
        for (path, v) in values {
            if st.values.get(&path) != Some(&v) {
                st.values.insert(path.clone(), v.clone());
                changed.push((path, v));
            }
        }
        drop(st);
        if emit {
            for (path, value) in changed {
                self.emit(DeviceEvent::ParamChanged { path, value });
            }
        }
    }

    async fn read_scene(&self) -> Result<Option<SceneState>> {
        let mut current = None;
        for bank in SceneBank::ALL {
            // Only the active bank answers OK; the other answers ERROR.
            match self.client.request(&Command::sscurrent(bank)).await {
                Ok(r) => {
                    current = Some(SceneCurrent::from_args(&r.args)?);
                    break;
                }
                Err(TfError::Rejected { .. }) => {}
                Err(e) => return Err(e),
            }
        }
        let Some(current) = current else {
            return Ok(None);
        };
        let title = match self
            .client
            .request(&Command::ssinfo(current.bank, current.number))
            .await
        {
            Ok(r) => SceneInfo::from_args(&r.args).ok().map(|i| i.title),
            Err(TfError::Rejected { .. }) => None,
            Err(e) => return Err(e),
        };
        Ok(Some(SceneState { current, title }))
    }

    fn scene_values(scene: &SceneState) -> Vec<(String, ParamValue)> {
        let label = scene.current.label();
        let mut v = vec![
            ("scene/current".to_owned(), ParamValue::Text(label.clone())),
            ("scene/recall".to_owned(), ParamValue::Text(label.clone())),
            ("scene/store".to_owned(), ParamValue::Text(label)),
            (
                "scene/modified".to_owned(),
                ParamValue::Toggle(scene.current.modified),
            ),
        ];
        if let Some(t) = &scene.title {
            v.push(("scene/title".to_owned(), ParamValue::Text(t.clone())));
        }
        v
    }

    async fn get_def(&self, i: usize) -> Result<ParamReply> {
        match self.table.defs().get(i).map(|d| &d.target) {
            Some(Target::Rcp { address, x, y }) => self.client.get(address, *x, *y).await,
            _ => Err(TfError::Invalid(format!("param #{i} is not an RCP param"))),
        }
    }

    /// Read every mapped param (pipelined, bounded). Rejected reads are
    /// skipped; connection failures abort.
    async fn read_all(&self) -> Result<Vec<(String, ParamValue)>> {
        let defs = self.table.defs();
        // Indices, not references: stream closures over borrowed items trip
        // the higher-ranked `Send` inference of `async fn` in traits.
        let rcp: Vec<usize> = defs
            .iter()
            .enumerate()
            .filter(|(_, d)| matches!(d.target, Target::Rcp { .. }))
            .map(|(i, _)| i)
            .collect();
        let results: Vec<(usize, Result<ParamReply>)> = futures_util::stream::iter(rcp)
            .map(|i| async move { (i, self.get_def(i).await) })
            .buffer_unordered(self.opts.read_concurrency.max(1))
            .collect()
            .await;
        let mut out = Vec::with_capacity(results.len());
        let mut rejected = 0usize;
        {
            let mut st = self.state.lock();
            for (i, r) in results {
                let Some(def) = defs.get(i) else { continue };
                match r {
                    Ok(reply) => {
                        if let Some(v) = decode(def.kind, &reply.value, &mut st.vocab) {
                            out.push((def.path.clone(), v));
                        } else {
                            tracing::debug!(path = %def.path, value = %reply.value,
                                "yamaha: undecodable value");
                        }
                    }
                    Err(TfError::Rejected { command, reason }) => {
                        rejected = rejected.saturating_add(1);
                        tracing::debug!(%command, %reason, "yamaha: read rejected");
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        if rejected > 0 {
            tracing::warn!(rejected, "yamaha: some reads were rejected");
        }
        if let Some(scene) = self.read_scene().await? {
            out.extend(Self::scene_values(&scene));
        }
        Ok(out)
    }

    async fn refresh(&self, emit: bool) -> Result<()> {
        let values = self.read_all().await?;
        self.apply(values, emit);
        Ok(())
    }

    fn on_notify(&self, n: &Notification) {
        if n.verb == "mtr" {
            match MeterFrame::from_args(&n.args) {
                Ok(frame) => self.on_meter_frame(&frame),
                Err(e) => tracing::debug!(error = %e, "yamaha: unreadable meter frame"),
            }
            return;
        }
        if n.is_scene_change() {
            tracing::debug!(line = %n.line, "yamaha: scene change; scheduling re-read");
            self.rescan.notify_one();
            return;
        }
        let Some(p) = n.param() else {
            return;
        };
        let Some(def) = self.table.by_rcp(&p.address, p.x, p.y) else {
            tracing::trace!(line = %n.line, "yamaha: NOTIFY for an unmapped param");
            return;
        };
        let v = decode(def.kind, &p.value, &mut self.state.lock().vocab);
        let Some(v) = v else {
            tracing::debug!(line = %n.line, "yamaha: undecodable NOTIFY value");
            return;
        };
        self.state.lock().values.insert(def.path.clone(), v.clone());
        self.emit(DeviceEvent::ParamChanged {
            path: def.path.clone(),
            value: v,
        });
    }

    /// Readings → meter params; only moved readings are emitted.
    fn on_meter_frame(&self, frame: &MeterFrame) {
        let values = meter_values(&self.table, frame);
        self.apply(values, true);
    }

    fn meters_on(&self) -> bool {
        self.state.lock().values.get(METER_SWITCH) == Some(&ParamValue::Toggle(true))
    }

    fn set_meter_switch(&self, on: bool) {
        self.apply(
            vec![(METER_SWITCH.to_owned(), ParamValue::Toggle(on))],
            true,
        );
        self.meter_switch.notify_one();
    }

    /// Every meter at -inf and `meter/on` off: what is shown before any
    /// frame arrives, and after the streams stop.
    fn meters_idle(&self) -> Vec<(String, ParamValue)> {
        self.table
            .defs()
            .iter()
            .filter_map(|d| match d.target {
                Target::Meter { .. } => {
                    Some((d.path.clone(), ParamValue::Level(f64::NEG_INFINITY)))
                }
                Target::MeterSwitch => Some((d.path.clone(), ParamValue::Toggle(false))),
                _ => None,
            })
            .collect()
    }

    /// Open (or renew) every meter stream.
    async fn start_meters(&self) -> Result<()> {
        let ms = u32::try_from(self.opts.meter_interval.as_millis()).unwrap_or(u32::MAX);
        for address in self.table.meter_streams() {
            self.client.request(&Command::mtrstart(address, ms)).await?;
        }
        Ok(())
    }

    /// Close every meter stream and show the meters idle.
    async fn stop_meters(&self) -> Result<()> {
        for address in self.table.meter_streams() {
            self.client.request(&Command::mtrstop(address)).await?;
        }
        let idle = self.meters_idle();
        self.apply(idle, true);
        Ok(())
    }

    async fn store(&self, bank: SceneBank, n: u8) -> Result<()> {
        self.client.request(&Command::ssupdate(bank, n)).await?;
        if let Some(scene) = self.read_scene().await? {
            self.apply(Self::scene_values(&scene), true);
        }
        Ok(())
    }

    fn params(&self) -> Vec<Param> {
        let st = self.state.lock();
        self.table
            .defs()
            .iter()
            .filter_map(|d| {
                st.values.get(&d.path).map(|v| Param {
                    path: d.path.clone(),
                    label: d.label.clone(),
                    kind: param_kind(d.kind, &st.vocab),
                    value: v.clone(),
                    writable: d.writable,
                    disruptive: d.disruptive,
                })
            })
            .collect()
    }

    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            online: self.online.load(Ordering::SeqCst),
            ..self.info.clone()
        }
    }

    fn snapshot(&self) -> DeviceSnapshot {
        DeviceSnapshot {
            info: self.info(),
            inputs: Vec::new(),
            outputs: Vec::new(),
            routes: Vec::new(),
            params: self.params(),
        }
    }

    async fn recall(&self, bank: SceneBank, n: u8) -> Result<()> {
        self.client.request(&Command::ssrecall(bank, n)).await?;
        tokio::time::sleep(self.opts.rescan_debounce).await;
        self.refresh(true).await?;
        self.emit(DeviceEvent::SnapshotReplaced);
        Ok(())
    }

    async fn write_rcp(
        &self,
        def: &ParamDef,
        address: &str,
        x: u16,
        y: u16,
        value: &ParamValue,
    ) -> Result<(), DeviceError> {
        let path = def.path.as_str();
        let wire =
            encode(def.kind, value, &self.state.lock().vocab).map_err(|r| invalid(path, r))?;
        let echo = self.client.set(address, x, y, wire).await?;
        if echo.address != address || echo.x != x || echo.y != y {
            return Err(
                TfError::Protocol(format!("`OK set` echoed another param: {echo:?}")).into(),
            );
        }
        let rb = self.client.get(address, x, y).await?;
        let confirmed = decode(def.kind, &rb.value, &mut self.state.lock().vocab)
            .ok_or_else(|| TfError::NotConfirmed(format!("{path}: unreadable {}", rb.value)))?;
        if rb.value != echo.value {
            tracing::warn!(path, set = %echo.value, read = %rb.value,
                "yamaha: read-back differs from the `OK set` echo");
        }
        self.state
            .lock()
            .values
            .insert(path.to_owned(), confirmed.clone());
        self.emit(DeviceEvent::ParamChanged {
            path: path.to_owned(),
            value: confirmed,
        });
        Ok(())
    }
}

/// Client events → device events; scene changes → debounced re-read.
async fn pump(core: Arc<Core>, mut rx: broadcast::Receiver<ClientEvent>) {
    loop {
        match rx.recv().await {
            Ok(ClientEvent::Notify(n)) => core.on_notify(&n),
            Ok(ClientEvent::Connected { reconnect }) => {
                core.online.store(true, Ordering::SeqCst);
                if reconnect {
                    core.emit(DeviceEvent::Online);
                    core.rescan.notify_one();
                }
            }
            Ok(ClientEvent::Disconnected) => {
                core.online.store(false, Ordering::SeqCst);
                core.emit(DeviceEvent::Offline);
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "yamaha: event pump lagged; re-reading");
                core.rescan.notify_one();
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

async fn rescanner(core: Arc<Core>) {
    loop {
        core.rescan.notified().await;
        tokio::time::sleep(core.opts.rescan_debounce).await;
        match core.refresh(true).await {
            Ok(()) => core.emit(DeviceEvent::SnapshotReplaced),
            Err(e) => tracing::warn!(error = %e, "yamaha: re-read failed"),
        }
    }
}

/// Path of the meter switch.
const METER_SWITCH: &str = "meter/on";

/// The meter params a frame updates (channels the table doesn't map are
/// ignored).
fn meter_values(table: &ParamTable, frame: &MeterFrame) -> Vec<(String, ParamValue)> {
    (0u16..)
        .zip(&frame.raw)
        .filter_map(|(x, &raw)| {
            table
                .by_meter(&frame.address, x)
                .map(|d| (d.path.clone(), ParamValue::Level(meter_db(raw))))
        })
        .collect()
}

/// Every meter def's reading in `values`, in table order.
///
/// `meter/in/3/prefader` is channel 3 of group `in/prefader`, the stereo
/// bus's `l`/`r` are channels 1 and 2, and a block with no instance
/// segment (`meter/sub/poston`) is channel 1 of its group.
fn meter_readings(defs: &[ParamDef], values: &HashMap<String, ParamValue>) -> Vec<MeterReading> {
    defs.iter()
        .filter(|d| matches!(d.target, Target::Meter { .. }))
        .filter_map(|d| {
            let segs: Vec<&str> = d.path.strip_prefix("meter/")?.split('/').collect();
            let (group, channel) = match segs.as_slice() {
                [block, inst, pickoff] => (format!("{block}/{pickoff}"), meter_channel(inst)?),
                [block, pickoff] => (format!("{block}/{pickoff}"), 1),
                _ => return None,
            };
            let peak = match values.get(&d.path) {
                Some(ParamValue::Level(db)) => *db,
                _ => f64::NEG_INFINITY,
            };
            Some(MeterReading::from_peak(
                group,
                channel,
                d.label.clone(),
                peak,
            ))
        })
        .collect()
}

/// A meter's instance segment as a 1-based channel.
fn meter_channel(seg: &str) -> Option<u16> {
    match seg {
        "l" => Some(1),
        "r" => Some(2),
        n => n.parse().ok(),
    }
}

/// When a `meter/on` set now lapses (saturating: a huge hold never ends).
fn hold_deadline(hold: Duration) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    now.checked_add(hold).unwrap_or(now)
}

/// Keeps the meter streams open while `meter/on` is set: renews them
/// every `meter_renew`, turns the switch off after `meter_hold`, and
/// closes them when it goes off.
async fn meterer(core: Arc<Core>) {
    loop {
        core.meter_switch.notified().await;
        if !core.meters_on() {
            continue;
        }
        let mut until = hold_deadline(core.opts.meter_hold);
        while core.meters_on() {
            if tokio::time::Instant::now() >= until {
                core.set_meter_switch(false);
                break;
            }
            if let Err(e) = core.start_meters().await {
                tracing::warn!(error = %e, "yamaha: meter start failed");
            }
            let renew = tokio::time::sleep(core.opts.meter_renew);
            tokio::select! {
                () = renew => {}
                () = core.meter_switch.notified() => {
                    // Set on again: hold from now.
                    until = hold_deadline(core.opts.meter_hold);
                }
            }
        }
        if let Err(e) = core.stop_meters().await {
            tracing::warn!(error = %e, "yamaha: meter stop failed");
        }
    }
}

/// Enumerate `mtrinfo 0..` until the console answers ERROR.
async fn discover_mtrinfo(client: &Client) -> Result<Vec<MtrInfo>> {
    let mut rows = Vec::new();
    for i in 0..MTRINFO_MAX {
        match client.request(&Command::mtrinfo(i)).await {
            Ok(reply) => rows.push(MtrInfo::from_args(&reply.args)?),
            Err(TfError::Rejected { .. }) => break,
            Err(e) => return Err(e),
        }
    }
    Ok(rows)
}

/// The meter table: the console's own, else the embedded TF1 capture.
async fn meter_rows(client: &Client, discover: bool) -> Result<Vec<MtrInfo>> {
    if !discover {
        return embedded_mtrinfo();
    }
    match discover_mtrinfo(client).await {
        Ok(rows) if !rows.is_empty() => Ok(rows),
        Ok(_) => embedded_mtrinfo(),
        Err(e) => {
            tracing::warn!(error = %e, "yamaha: mtrinfo discovery failed; using the embedded TF1 table");
            embedded_mtrinfo()
        }
    }
}

/// Enumerate `prminfo 0..` until the console answers ERROR.
async fn discover_prminfo(client: &Client) -> Result<Vec<PrmInfo>> {
    let mut rows = Vec::new();
    let mut start = 0u32;
    while start < PRMINFO_MAX {
        let end = start.saturating_add(PRMINFO_BATCH);
        let batch = (start..end).map(|i| async move { client.request(&Command::prminfo(i)).await });
        for r in join_all(batch).await {
            match r {
                Ok(reply) => rows.push(PrmInfo::from_args(&reply.args)?),
                Err(TfError::Rejected { .. }) => return Ok(rows),
                Err(e) => return Err(e),
            }
        }
        start = end;
    }
    Ok(rows)
}

struct Inner {
    core: Arc<Core>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// A Yamaha TF console (TF1 first) over RCP.
#[derive(Clone)]
pub struct TfAdapter {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for TfAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TfAdapter")
            .field("id", &self.inner.core.info.id)
            .field("addr", &self.inner.core.client.addr())
            .finish_non_exhaustive()
    }
}

impl TfAdapter {
    /// Connect with default options (sends `scpmode keepalive 10000`).
    ///
    /// # Errors
    /// Connect failure, or the console doesn't answer `devinfo` / reads.
    pub async fn connect(addr: SocketAddr) -> Result<Self> {
        Self::connect_with(addr, TfOptions::default()).await
    }

    /// Connect: `devinfo`, `prminfo` discovery (fallback: embedded TF1
    /// table), full read, then start the NOTIFY pump.
    ///
    /// Sends only reads plus the optional `scpmode keepalive` session
    /// setting; never changes mixer state.
    ///
    /// # Errors
    /// Connect failure, or the console doesn't answer `devinfo` / reads.
    pub async fn connect_with(addr: SocketAddr, opts: TfOptions) -> Result<Self> {
        let client = Client::connect_with(addr, opts.client.clone()).await?;
        let rx = client.subscribe();
        let product = client.devinfo("productname").await?;
        let firmware = client.devinfo("version").await.ok();
        let nonempty = |s: Result<String>| s.ok().filter(|s| !s.is_empty());
        let serial = nonempty(client.devinfo("serialno").await);
        let devicename = nonempty(client.devinfo("devicename").await);

        let limits = ModelLimits::for_product(&product).unwrap_or_else(|| {
            tracing::warn!(%product, "yamaha: unknown model; using prminfo counts unclamped");
            ModelLimits::UNLIMITED
        });
        let rows = if opts.discover_params {
            match discover_prminfo(&client).await {
                Ok(rows) if !rows.is_empty() => rows,
                Ok(_) => embedded_prminfo()?,
                Err(e) => {
                    tracing::warn!(error = %e, "yamaha: prminfo discovery failed; using the embedded TF1 table");
                    embedded_prminfo()?
                }
            }
        } else {
            embedded_prminfo()?
        };
        let meters = meter_rows(&client, opts.discover_params).await?;
        let table = ParamTable::build(&rows, &limits).with_meters(&meters, &limits);

        let ident = opts
            .device_id
            .clone()
            .or_else(|| serial.clone())
            .or(devicename)
            .unwrap_or_else(|| addr.ip().to_string());
        let info = DeviceInfo {
            id: DeviceId::from_parts("yamaha", &product.to_lowercase(), &ident),
            vendor: "Yamaha".to_owned(),
            model: product.clone(),
            serial,
            firmware,
            transport: Transport::Tcp {
                addr: addr.to_string(),
                via: None,
            },
            online: true,
        };
        let (events, _) = broadcast::channel(8192);
        let core = Arc::new(Core {
            client,
            table,
            info,
            product,
            state: Mutex::new(State {
                values: HashMap::new(),
                vocab: Vocab::default(),
            }),
            events,
            online: AtomicBool::new(true),
            rescan: Notify::new(),
            meter_switch: Notify::new(),
            opts,
        });
        core.apply(core.meters_idle(), false);
        core.refresh(false).await?;
        let tasks = vec![
            tokio::spawn(pump(Arc::clone(&core), rx)),
            tokio::spawn(rescanner(Arc::clone(&core))),
            tokio::spawn(meterer(Arc::clone(&core))),
        ];
        Ok(Self {
            inner: Arc::new(Inner { core, tasks }),
        })
    }

    /// The RCP client (escape hatch: raw `get`, `devinfo`, …).
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.inner.core.client
    }

    /// `devinfo productname` as read at connect (`TF1`).
    #[must_use]
    pub fn product(&self) -> &str {
        &self.inner.core.product
    }

    /// The parameter table in use.
    #[must_use]
    pub fn table(&self) -> &ParamTable {
        &self.inner.core.table
    }

    /// Last device-reported state without I/O (kept current by NOTIFYs
    /// and re-reads; [`DeviceAdapter::snapshot`] re-reads everything).
    #[must_use]
    pub fn cached_snapshot(&self) -> DeviceSnapshot {
        self.inner.core.snapshot()
    }

    /// Read the current scene (`sscurrent_ex` + `ssinfo_ex`). Read-only.
    ///
    /// # Errors
    /// Connection failure or a malformed reply.
    pub async fn current_scene(&self) -> Result<Option<SceneState>> {
        self.inner.core.read_scene().await
    }

    /// Recall scene `bank`/`n` (0–99), then re-read everything and emit
    /// [`DeviceEvent::SnapshotReplaced`]. **Changes the whole mix.**
    ///
    /// # Errors
    /// [`DeviceError::DisruptiveWrite`] without
    /// [`WriteGuard::AllowDisruptive`]; console rejection; connection errors.
    pub async fn recall_scene(
        &self,
        bank: SceneBank,
        n: u8,
        guard: WriteGuard,
    ) -> Result<(), DeviceError> {
        if guard != WriteGuard::AllowDisruptive {
            return Err(DeviceError::DisruptiveWrite("scene/recall".to_owned()));
        }
        if n > MAX_SCENE {
            return Err(invalid("scene/recall", "scene number must be 0..=99"));
        }
        Ok(self.inner.core.recall(bank, n).await?)
    }

    /// Overwrite scene `bank`/`n` (0–99) with the current mix
    /// (`ssupdate_ex`, no confirmation on the console). Only with
    /// [`WriteGuard::AllowDisruptive`], the caller's explicit flag.
    ///
    /// # Errors
    /// [`DeviceError::DisruptiveWrite`] without the guard; console
    /// rejection; connection errors.
    pub async fn store_scene(
        &self,
        bank: SceneBank,
        n: u8,
        guard: WriteGuard,
    ) -> Result<(), DeviceError> {
        if guard != WriteGuard::AllowDisruptive {
            return Err(DeviceError::DisruptiveWrite("scene/store".to_owned()));
        }
        if n > MAX_SCENE {
            return Err(invalid("scene/store", "scene number must be 0..=99"));
        }
        Ok(self.inner.core.store(bank, n).await?)
    }
}

// The trait's methods are async; `current` and `set_route` answer at once.
#[allow(clippy::unused_async_trait_impl)]
impl DeviceAdapter for TfAdapter {
    fn info(&self) -> DeviceInfo {
        self.inner.core.info()
    }

    async fn snapshot(&self) -> Result<DeviceSnapshot, DeviceError> {
        let core = &self.inner.core;
        core.refresh(true).await?;
        Ok(core.snapshot())
    }

    /// The mirror: every value came from the console (initial read,
    /// `NOTIFY` lines, write read-backs, post-recall re-reads).
    async fn current(&self) -> Result<DeviceSnapshot, DeviceError> {
        Ok(self.inner.core.snapshot())
    }

    async fn apply_param(
        &self,
        path: &str,
        value: ParamValue,
        guard: WriteGuard,
    ) -> Result<(), DeviceError> {
        let core = &self.inner.core;
        let def = core
            .table
            .by_path(path)
            .ok_or_else(|| DeviceError::UnknownParam(path.to_owned()))?;
        if !def.writable {
            return Err(DeviceError::ReadOnly(path.to_owned()));
        }
        if def.disruptive && guard != WriteGuard::AllowDisruptive {
            return Err(DeviceError::DisruptiveWrite(path.to_owned()));
        }
        match (&def.target, def.kind) {
            (Target::Scene(field @ (SceneField::Recall | SceneField::Store)), _) => {
                let ParamValue::Text(s) = &value else {
                    return Err(invalid(path, "expected text like `A05` or `B22`"));
                };
                let (bank, n) = parse_scene(s).map_err(|e| invalid(path, e.to_string()))?;
                if *field == SceneField::Store {
                    self.store_scene(bank, n, guard).await
                } else {
                    self.recall_scene(bank, n, guard).await
                }
            }
            (Target::MeterSwitch, _) => {
                let ParamValue::Toggle(on) = value else {
                    return Err(invalid(path, "expected on/off"));
                };
                core.set_meter_switch(on);
                Ok(())
            }
            (
                Target::Scene(SceneField::Current | SceneField::Title | SceneField::Modified)
                | Target::Meter { .. },
                _,
            )
            | (Target::Rcp { .. }, ValueKind::Opaque | ValueKind::Meter) => {
                Err(DeviceError::ReadOnly(path.to_owned()))
            }
            (Target::Rcp { address, x, y }, _) => {
                core.write_rcp(def, address, *x, *y, &value).await
            }
        }
    }

    async fn set_route(
        &self,
        _output: ChannelRef,
        _source: Option<ChannelRef>,
    ) -> Result<(), DeviceError> {
        Err(DeviceError::Unsupported(NO_ROUTING.to_owned()))
    }

    fn subscribe(&self) -> broadcast::Receiver<DeviceEvent> {
        self.inner.core.events.subscribe()
    }

    /// The `meter/…` readings. Each call sets `meter/on` (holding the
    /// streams open for [`TfOptions::meter_hold`] more); the first answers
    /// `live: false` with the meters still idle.
    async fn meters(&self) -> Result<DeviceMeters, DeviceError> {
        let core = &self.inner.core;
        let live = core.meters_on();
        core.set_meter_switch(true);
        let readings = meter_readings(core.table.defs(), &core.state.lock().values);
        Ok(DeviceMeters { live, readings })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_params_become_readings() {
        let table = ParamTable::build(&embedded_prminfo().unwrap(), &ModelLimits::TF1)
            .with_meters(&embedded_mtrinfo().unwrap(), &ModelLimits::TF1);
        let values = HashMap::from([
            ("meter/in/3/prefader".to_owned(), ParamValue::Level(-20.0)),
            ("meter/stereo/r/poston".to_owned(), ParamValue::Level(1.0)),
        ]);
        let r = meter_readings(table.defs(), &values);
        assert_eq!(r.len(), 67 * 3, "every meter, `meter/on` left out");
        let in3 = r
            .iter()
            .find(|m| m.group == "in/prefader" && m.channel == 3)
            .unwrap();
        assert!(in3.has_signal() && !in3.is_clipping());
        let st_r = r
            .iter()
            .find(|m| m.group == "stereo/poston" && m.channel == 2)
            .unwrap();
        assert!(st_r.is_clipping());
        assert_eq!(r.iter().filter(|m| m.has_signal()).count(), 2);
    }
}
