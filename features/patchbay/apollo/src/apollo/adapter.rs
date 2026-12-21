//! [`ApolloAdapter`]: one Apollo, as the engine serving it describes it,
//! as a generic [`DeviceAdapter`].
//!
//! - **The tree is the model.** Every param's kind, range and choices
//!   come from the property's own description in the engine's tree, so a
//!   Twin X and an x16D need no tables here, and a property the engine
//!   marks `readonly` or `enabled: false` (+48V on a Dante input) is read
//!   only.
//! - **The device is the source of truth.** A write is `set
//!   <property>/value <v>` (no reply), then `get <property>/value` until
//!   the engine holds the value written, within
//!   [`ApolloOptions::readback_timeout`]; the event carries the read-back.
//!   A value the engine settles elsewhere (clamped, refused) is reported
//!   as [`ApolloError::NotConfirmed`] and the event carries what it holds.
//! - **Events from subscriptions.** Every mapped property's `/value` and
//!   every matrix entry is subscribed; pushes become `ParamChanged` and
//!   `RouteChanged`. A change of shape (an input's `IOType`, a stereo
//!   link, the clock or rate lists) re-reads everything and says
//!   `SnapshotReplaced`.
//! - **Disruptive** params (clock source, sample rate, delay
//!   compensation) need [`WriteGuard::AllowDisruptive`].
//! - **Meters on demand** ([`super::meters`]): each strip's peak and clip
//!   are subscribed only while someone calls `meters`, and unsubscribed
//!   [`METER_HOLD`] after the last call.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use patchbay::device::{
    ChannelRef, Crosspoint, DeviceAdapter, DeviceError, DeviceEvent, DeviceInfo, DeviceMeters,
    DeviceSnapshot, Param, ParamValue, Transport, WriteGuard,
};
use serde_json::Value;
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;

use crate::apollo::meters::{self as meter, METER_HOLD, Readings};
use crate::apollo::params::{self, ParamDef, Params, confirms};
use crate::apollo::routes::{
    self, DAW_IN, DAW_OUT, Field, IN_PREFIX, Matrix, NONE, OUT_PREFIX, Side,
};
use crate::apollo::unit::{Unit, VENDOR};
use crate::client::{Client, ClientEvent, ClientOptions};
use crate::error::{ApolloError, Result};
use crate::protocol::tree::Node;

/// Root values whose change reshapes the tree (the clock and rate lists).
const RESHAPE_ROOT: &[&str] = &[
    "/ClockSourceListChanged/value",
    "/SampleRateListChanged/value",
];

/// Properties whose change reshapes a unit's params: a Mic/Line/Dante
/// switch or a Hi-Z jack changes which preamp controls are `enabled`, a
/// link pairs strips.
const RESHAPE_LEAF: &[&str] = &[
    "IOType",
    "Stereo",
    "HiZ",
    "Active",
    "CueBusCount",
    "TOSLink",
];

/// Adapter tuning.
#[derive(Debug, Clone)]
pub struct ApolloOptions {
    /// Connection options.
    pub client: ClientOptions,
    /// Which unit of the engine (`/devices/<index>`).
    pub device_index: u32,
    /// What stands in for the serial in the device id when the engine
    /// reports none (open-apollo): the config entry's name.
    pub fallback_id: String,
    /// Whether this adapter carries the engine's I/O matrix. `None`: the
    /// engine's first unit does.
    pub matrix: Option<bool>,
    /// How long a write waits for its read-back to agree.
    pub readback_timeout: Duration,
    /// Quiet time after a reshaping change before re-reading.
    pub rescan_debounce: Duration,
}

impl Default for ApolloOptions {
    fn default() -> Self {
        Self {
            client: ClientOptions::default(),
            device_index: 0,
            fallback_id: "apollo".to_owned(),
            matrix: None,
            readback_timeout: Duration::from_secs(2),
            rescan_debounce: Duration::from_millis(300),
        }
    }
}

/// One full read of a unit.
struct Read {
    unit: Unit,
    params: Params,
    matrix: Option<Matrix>,
    /// The oldest reply the read is made of.
    seq: u64,
}

struct State {
    unit: Unit,
    defs: Vec<ParamDef>,
    by_path: HashMap<String, usize>,
    by_ua: HashMap<String, usize>,
    values: HashMap<String, ParamValue>,
    matrix: Option<Matrix>,
    subscribed: HashSet<String>,
    /// The sequence number of the newest value applied, per UA value
    /// path: pushes are applied on the pump task, read-backs on the
    /// writer's, and an older value never overwrites a newer one.
    seen: HashMap<String, u64>,
    /// Everything before this is older than the last full read.
    floor: u64,
}

impl State {
    fn new(read: Read) -> Self {
        let mut st = Self {
            unit: read.unit,
            defs: Vec::new(),
            by_path: HashMap::new(),
            by_ua: HashMap::new(),
            values: HashMap::new(),
            matrix: read.matrix,
            subscribed: HashSet::new(),
            seen: HashMap::new(),
            floor: read.seq,
        };
        st.set_defs(read.params);
        st
    }

    /// Whether a value of `path` numbered `seq` is newer than what the
    /// mirror holds; if so it is recorded as the newest.
    fn fresh(&mut self, path: &str, seq: u64) -> bool {
        if seq < self.floor || self.seen.get(path).is_some_and(|s| *s >= seq) {
            return false;
        }
        self.seen.insert(path.to_owned(), seq);
        true
    }

    /// Whether `path` took a value newer than a read numbered `seq`.
    fn newer_than(&self, path: &str, seq: u64) -> bool {
        self.seen.get(path).is_some_and(|s| *s > seq)
    }

    fn set_defs(&mut self, params: Params) {
        self.by_path = params
            .defs
            .iter()
            .enumerate()
            .map(|(i, d)| (d.path.clone(), i))
            .collect();
        self.by_ua = params
            .defs
            .iter()
            .enumerate()
            .map(|(i, d)| (d.value_path(), i))
            .collect();
        self.defs = params.defs;
        self.values = params.values;
    }

    fn def(&self, path: &str) -> Option<&ParamDef> {
        self.by_path.get(path).and_then(|i| self.defs.get(*i))
    }

    fn crosspoints(&self) -> Vec<Crosspoint> {
        self.matrix
            .as_ref()
            .map(Matrix::crosspoints)
            .unwrap_or_default()
    }

    /// Every path this unit's events come from.
    fn watch_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = self.defs.iter().map(ParamDef::value_path).collect();
        out.extend(RESHAPE_ROOT.iter().map(|p| (*p).to_owned()));
        if let Some(m) = &self.matrix {
            for (side, table) in [(Side::Input, &m.inputs), (Side::Output, &m.outputs)] {
                for k in table.keys() {
                    for field in ["IOType", "ChannelIndex"] {
                        out.push(format!("{}/{k}/{field}/value", side.root()));
                    }
                }
            }
        }
        out
    }
}

/// The on-demand meter subscription.
#[derive(Default)]
struct Metering {
    /// Metered until then (each `meters` call moves it); `None`: nobody
    /// has asked.
    until: Option<tokio::time::Instant>,
    /// The engine has the subscriptions.
    live: bool,
    readings: Readings,
}

struct Core {
    client: Client,
    opts: ApolloOptions,
    info: DeviceInfo,
    state: Mutex<State>,
    events: broadcast::Sender<DeviceEvent>,
    online: AtomicBool,
    rescan: Notify,
    /// One write (and its read-back) at a time.
    writing: tokio::sync::Mutex<()>,
    metering: Mutex<Metering>,
    /// Wakes the meter task when `meters` is called.
    meter_wake: Notify,
}

fn invalid(target: &str, reason: impl Into<String>) -> DeviceError {
    DeviceError::InvalidValue {
        target: target.to_owned(),
        reason: reason.into(),
    }
}

/// Read the root: its properties, and each of its own branches
/// (`openapollo`, `dante`, `pluginscenes`, …) recursively; the units and
/// the I/O matrix are read on their own. A branch the engine refuses is
/// left out.
async fn read_root(client: &Client) -> Result<(Node, u64)> {
    let (mut root, seq) = client.get_node_seq("/").await?;
    for (key, branch) in &mut root.children {
        if params::NOT_ENGINE.contains(&key.as_str()) {
            continue;
        }
        match client.get_tree(&format!("/{key}")).await {
            Ok(tree) => *branch = tree,
            Err(ApolloError::Refused { .. }) => {}
            Err(e) => return Err(e),
        }
    }
    Ok((root, seq))
}

/// Read a unit: the root's properties, the device subtree and (when this
/// unit carries it) the I/O matrix, concurrently.
async fn read_unit(
    client: &Client,
    index: u32,
    matrix: Option<bool>,
    prev: Option<&Matrix>,
) -> Result<Read> {
    let device_path = format!("/devices/{index}");
    let (root, devices, device) = tokio::join!(
        read_root(client),
        client.get_node_seq("/devices"),
        client.get_tree_seq(&device_path),
    );
    let (root, root_seq) = root?;
    let (devices, _) = devices?;
    let (device, device_seq) = match device {
        Ok(d) => d,
        Err(ApolloError::Refused { .. }) => {
            return Err(ApolloError::NotFound(format!(
                "{} has no unit {index}",
                client.addr()
            )));
        }
        Err(e) => return Err(e),
    };
    let first = devices.keys().filter_map(|k| k.parse::<u32>().ok()).min();
    let units = devices.children.len();
    let unit = Unit::read(&root, index, &device, units);
    let with_matrix = matrix.unwrap_or_else(|| first == Some(index));
    let matrix = if with_matrix {
        let (ins, outs) = tokio::join!(
            client.get_tree(Side::Input.root()),
            client.get_tree(Side::Output.root()),
        );
        let table = |r: Result<Node>| match r {
            Ok(n) => Ok(routes::read_table(&n)),
            // An engine without a matrix.
            Err(ApolloError::Refused { .. }) => Ok(routes::Table::new()),
            Err(e) => Err(e),
        };
        let m = Matrix::new(table(ins)?, table(outs)?, prev);
        (!m.is_empty()).then_some(m)
    } else {
        None
    };
    let params = params::build(&root, index, &device);
    Ok(Read {
        unit,
        params,
        matrix,
        seq: root_seq.min(device_seq),
    })
}

impl Core {
    fn emit(&self, ev: DeviceEvent) {
        let _ = self.events.send(ev);
    }

    fn info(&self) -> DeviceInfo {
        DeviceInfo {
            online: self.online.load(Ordering::SeqCst),
            ..self.info.clone()
        }
    }

    fn snapshot(&self) -> DeviceSnapshot {
        let st = self.state.lock();
        let params = st
            .defs
            .iter()
            .filter_map(|d| {
                st.values.get(&d.path).map(|v| Param {
                    path: d.path.clone(),
                    label: d.label.clone(),
                    kind: d.kind(),
                    value: v.clone(),
                    writable: d.writable,
                    disruptive: d.disruptive,
                })
            })
            .collect();
        let (inputs, outputs) = st.matrix.as_ref().map_or_else(
            || (Vec::new(), Vec::new()),
            |m| (m.input_groups(), m.output_groups()),
        );
        DeviceSnapshot {
            info: self.info(),
            inputs,
            outputs,
            routes: st.crosspoints(),
            params,
        }
    }

    /// Subscribe to every path not subscribed yet.
    async fn subscribe_all(&self) -> Result<()> {
        let fresh: Vec<String> = {
            let mut st = self.state.lock();
            let paths = st.watch_paths();
            let fresh = paths
                .into_iter()
                .filter(|p| st.subscribed.insert(p.clone()))
                .collect();
            drop(st);
            fresh
        };
        if fresh.is_empty() {
            return Ok(());
        }
        for p in fresh {
            self.client.subscribe(&p).await?;
        }
        // Each subscribe is answered with the current value, as a push on
        // the subscribed path. Until those are in, a `get` of the same
        // path could be answered by one of them. The engine answers in
        // order, so once a `get` of a path nobody pushes is answered,
        // they are all in.
        self.client.get_node("/devices").await?;
        Ok(())
    }

    /// Re-read everything; emit what changed. `true` when the shape
    /// (the set of params or groups) changed.
    async fn refresh(&self) -> Result<bool> {
        let prev = self.state.lock().matrix.clone();
        let read = read_unit(
            &self.client,
            self.opts.device_index,
            self.opts.matrix,
            prev.as_ref(),
        )
        .await?;
        let mut events = Vec::new();
        let reshaped = {
            let mut st = self.state.lock();
            let old_paths: Vec<String> = st.defs.iter().map(|d| d.path.clone()).collect();
            let old_routes = st.crosspoints();
            let old_groups = st
                .matrix
                .as_ref()
                .map(|m| (m.input_groups(), m.output_groups()));
            let old_values = std::mem::take(&mut st.values);
            let old_matrix = st.matrix.take();
            st.unit = read.unit;
            st.matrix = read.matrix;
            st.set_defs(read.params);
            // A push or read-back that landed while the read was out is
            // newer than the read: keep it.
            let kept: Vec<(String, ParamValue)> = st
                .defs
                .iter()
                .filter(|d| st.newer_than(&d.value_path(), read.seq))
                .filter_map(|d| old_values.get(&d.path).map(|v| (d.path.clone(), v.clone())))
                .collect();
            st.values.extend(kept);
            if let (Some(old), Some(_)) = (old_matrix.as_ref(), st.matrix.as_ref()) {
                let mut moved = Vec::new();
                for (side, table) in [(Side::Input, &old.inputs), (Side::Output, &old.outputs)] {
                    for (k, e) in table {
                        let root = side.root();
                        if st.newer_than(&format!("{root}/{k}/IOType/value"), read.seq) {
                            moved.push((side, *k, Field::IoType, Value::String(e.io_type.clone())));
                        }
                        if st.newer_than(&format!("{root}/{k}/ChannelIndex/value"), read.seq) {
                            moved.push((side, *k, Field::Channel, Value::from(e.channel)));
                        }
                    }
                }
                if let Some(m) = st.matrix.as_mut() {
                    for (side, k, field, v) in moved {
                        m.update(side, k, field, &v);
                    }
                }
            }
            st.floor = st.floor.max(read.seq);
            for d in &st.defs {
                if let Some(v) = st.values.get(&d.path)
                    && old_values.get(&d.path) != Some(v)
                {
                    events.push(DeviceEvent::ParamChanged {
                        path: d.path.clone(),
                        value: v.clone(),
                    });
                }
            }
            events.extend(
                st.crosspoints()
                    .into_iter()
                    .filter(|c| !old_routes.contains(c))
                    .map(DeviceEvent::RouteChanged),
            );
            let new_paths: Vec<String> = st.defs.iter().map(|d| d.path.clone()).collect();
            let new_groups = st
                .matrix
                .as_ref()
                .map(|m| (m.input_groups(), m.output_groups()));
            drop(st);
            new_paths != old_paths || new_groups != old_groups
        };
        for ev in events {
            self.emit(ev);
        }
        self.subscribe_all().await?;
        Ok(reshaped)
    }

    fn on_push(&self, path: &str, data: &Value, seq: u64) {
        if path.contains("/meters/")
            && let Some((strip, index, prop)) = meter::parse_push(path, self.opts.device_index)
        {
            if !self
                .metering
                .lock()
                .readings
                .apply(strip, index, prop, data)
            {
                tracing::trace!(path, %data, "apollo: undecodable meter push");
            }
            return;
        }
        if RESHAPE_ROOT.contains(&path) {
            if data.as_bool() == Some(true) {
                self.rescan.notify_one();
            }
            return;
        }
        if let Some((side, index, field)) = routes::parse_route_path(path) {
            let changed = {
                let mut st = self.state.lock();
                if st.matrix.is_none() || !st.fresh(path, seq) {
                    return;
                }
                let before = st.crosspoints();
                let Some(m) = st.matrix.as_mut() else {
                    return;
                };
                if !m.update(side, index, field, data) {
                    return;
                }
                let after = st.crosspoints();
                drop(st);
                after
                    .into_iter()
                    .filter(|c| !before.contains(c))
                    .collect::<Vec<_>>()
            };
            for c in changed {
                self.emit(DeviceEvent::RouteChanged(c));
            }
            return;
        }
        let update = {
            let mut st = self.state.lock();
            let Some(def) = st.by_ua.get(path).and_then(|i| st.defs.get(*i)) else {
                tracing::trace!(path, "apollo: push for an unmapped path");
                return;
            };
            let Some(v) = def.decode(data) else {
                tracing::debug!(path, %data, "apollo: undecodable push");
                return;
            };
            let p = def.path.clone();
            let reshape = def
                .ua
                .rsplit('/')
                .next()
                .is_some_and(|leaf| RESHAPE_LEAF.contains(&leaf));
            if !st.fresh(path, seq) {
                return;
            }
            if st.values.get(&p) == Some(&v) {
                return;
            }
            st.values.insert(p.clone(), v.clone());
            drop(st);
            Some((p, v, reshape))
        };
        if let Some((p, v, reshape)) = update {
            let unit_offline = p == "device/online" && v == ParamValue::Toggle(false);
            self.emit(DeviceEvent::ParamChanged { path: p, value: v });
            if reshape {
                self.rescan.notify_one();
            }
            if unit_offline {
                // The engine is up but the unit is gone (powered off,
                // unplugged): the hub drops it and looks again.
                self.online.store(false, Ordering::SeqCst);
                self.emit(DeviceEvent::Offline);
            }
        }
    }

    /// Read `property` until it decodes to something `want` accepts, or
    /// the read-back timeout; returns the last value read.
    async fn read_back(
        &self,
        def: &ParamDef,
        written: &ParamValue,
    ) -> Result<(ParamValue, u64, bool)> {
        let mut last = None;
        let polled = tokio::time::timeout(self.opts.readback_timeout, async {
            let mut delay = Duration::from_millis(10);
            loop {
                tokio::time::sleep(delay).await;
                let (raw, seq) = self.client.get_value_seq(&def.ua).await?;
                let v = def.decode(&raw).ok_or_else(|| {
                    ApolloError::NotConfirmed(format!("{}: unreadable {raw}", def.path))
                })?;
                if confirms(written, &v) {
                    return Ok::<_, ApolloError>((v, seq));
                }
                last = Some((v, seq));
                delay = delay.saturating_mul(2).min(Duration::from_millis(200));
            }
        })
        .await;
        match polled {
            Ok(Ok((v, seq))) => Ok((v, seq, true)),
            Ok(Err(e)) => Err(e),
            Err(_) => last
                .map(|(v, seq)| (v, seq, false))
                .ok_or_else(|| ApolloError::Timeout {
                    command: format!("get {}", def.value_path()),
                }),
        }
    }

    async fn write_param(&self, def: ParamDef, value: ParamValue) -> Result<(), DeviceError> {
        let wire = def.encode(&value).map_err(|r| invalid(&def.path, r))?;
        let _writing = self.writing.lock().await;
        self.client.set(&def.ua, wire).await?;
        let (got, seq, ok) = self.read_back(&def, &value).await?;
        let changed = {
            let mut st = self.state.lock();
            st.fresh(&def.value_path(), seq)
                && st.values.insert(def.path.clone(), got.clone()) != Some(got.clone())
        };
        if changed || ok {
            self.emit(DeviceEvent::ParamChanged {
                path: def.path.clone(),
                value: got.clone(),
            });
        }
        if ok {
            Ok(())
        } else {
            Err(ApolloError::NotConfirmed(format!(
                "{}: wrote {value:?}, the engine holds {got:?}",
                def.path
            ))
            .into())
        }
    }

    /// Write one matrix entry and read it back.
    async fn write_entry(&self, side: Side, index: u32, io_type: &str, channel: u32) -> Result<()> {
        let base = format!("{}/{index}", side.root());
        let type_path = format!("{base}/IOType");
        let chan_path = format!("{base}/ChannelIndex");
        let cur = self
            .state
            .lock()
            .matrix
            .as_ref()
            .and_then(|m| match side {
                Side::Input => m.inputs.get(&index),
                Side::Output => m.outputs.get(&index),
            })
            .cloned();
        if cur.as_ref().is_none_or(|e| e.io_type != io_type) {
            self.client
                .set(&type_path, Value::String(io_type.to_owned()))
                .await?;
        }
        if io_type != NONE && cur.as_ref().is_none_or(|e| e.channel != channel) {
            self.client.set(&chan_path, Value::from(channel)).await?;
        }
        let polled = tokio::time::timeout(self.opts.readback_timeout, async {
            let mut wait = Duration::from_millis(10);
            loop {
                tokio::time::sleep(wait).await;
                let (t, c) = tokio::join!(
                    self.client.get_value_seq(&type_path),
                    self.client.get_value_seq(&chan_path),
                );
                let ((t, t_seq), (c, c_seq)) = (t?, c?);
                {
                    let mut st = self.state.lock();
                    let t_fresh = st.fresh(&format!("{type_path}/value"), t_seq);
                    let c_fresh = st.fresh(&format!("{chan_path}/value"), c_seq);
                    if let Some(m) = st.matrix.as_mut() {
                        if t_fresh {
                            m.update(side, index, Field::IoType, &t);
                        }
                        if c_fresh {
                            m.update(side, index, Field::Channel, &c);
                        }
                    }
                }
                let type_ok = t.as_str() == Some(io_type);
                let chan_ok = io_type == NONE || c.as_i64() == Some(i64::from(channel));
                if type_ok && chan_ok {
                    return Ok::<_, ApolloError>(());
                }
                wait = wait.saturating_mul(2).min(Duration::from_millis(200));
            }
        })
        .await;
        polled.unwrap_or_else(|_| {
            Err(ApolloError::NotConfirmed(format!(
                "{base}: wrote {io_type} {channel}, the engine holds something else"
            )))
        })
    }

    async fn route(
        &self,
        output: &ChannelRef,
        source: Option<&ChannelRef>,
    ) -> Result<(), DeviceError> {
        let unknown = |c: &ChannelRef| DeviceError::UnknownPort(c.to_string());
        // Resolve against a copy of the matrix; write without the lock.
        let matrix = self.state.lock().matrix.clone();
        let plan: Vec<(Side, u32, String, u32)> = {
            let m = matrix.as_ref().ok_or_else(|| {
                DeviceError::Unsupported(
                    "this unit carries no I/O matrix (on a multi-unit engine the first unit does)"
                        .to_owned(),
                )
            })?;
            if output.group == DAW_IN {
                let index = m
                    .index_of(Side::Input, output.channel)
                    .ok_or_else(|| unknown(output))?;
                match source {
                    None => vec![(Side::Input, index, NONE.to_owned(), 0)],
                    Some(src) => {
                        let io = src
                            .group
                            .strip_prefix(IN_PREFIX)
                            .ok_or_else(|| unknown(src))?;
                        let n = m.channels_of(&src.group).ok_or_else(|| unknown(src))?;
                        let ch = u32::from(src.channel).saturating_add(1);
                        if ch > n {
                            return Err(unknown(src));
                        }
                        vec![(Side::Input, index, io.to_owned(), ch)]
                    }
                }
            } else if let Some(io) = output.group.strip_prefix(OUT_PREFIX) {
                let n = m
                    .channels_of(&output.group)
                    .ok_or_else(|| unknown(output))?;
                let ch = u32::from(output.channel).saturating_add(1);
                if ch > n {
                    return Err(unknown(output));
                }
                match source {
                    // Silence: every playback channel sent here stops.
                    None => m
                        .outputs
                        .iter()
                        .filter(|(_, e)| e.io_type == io && e.channel == ch)
                        .map(|(k, _)| (Side::Output, *k, NONE.to_owned(), 0))
                        .collect(),
                    Some(src) if src.group == DAW_OUT => {
                        let index = m
                            .index_of(Side::Output, src.channel)
                            .ok_or_else(|| unknown(src))?;
                        // Router semantics: this destination has one
                        // source, so any other playback channel sent here
                        // stops first.
                        let mut plan: Vec<(Side, u32, String, u32)> = m
                            .outputs
                            .iter()
                            .filter(|(k, e)| **k != index && e.io_type == io && e.channel == ch)
                            .map(|(k, _)| (Side::Output, *k, NONE.to_owned(), 0))
                            .collect();
                        plan.push((Side::Output, index, io.to_owned(), ch));
                        plan
                    }
                    Some(src) => {
                        return Err(invalid(
                            &output.to_string(),
                            format!("{src}: a destination takes a {DAW_OUT} channel"),
                        ));
                    }
                }
            } else {
                return Err(unknown(output));
            }
        };
        let before = self.state.lock().crosspoints();
        let _writing = self.writing.lock().await;
        let mut result = Ok(());
        for (side, index, io, ch) in plan {
            if let Err(e) = self.write_entry(side, index, &io, ch).await {
                result = Err(e.into());
                break;
            }
        }
        let after = self.state.lock().crosspoints();
        for c in after.into_iter().filter(|c| !before.contains(c)) {
            self.emit(DeviceEvent::RouteChanged(c));
        }
        result
    }
}

impl Core {
    /// The meters now, and keep them subscribed for [`METER_HOLD`] more.
    fn meters(&self) -> DeviceMeters {
        let live = {
            let mut m = self.metering.lock();
            let now = tokio::time::Instant::now();
            m.until = Some(now.checked_add(METER_HOLD).unwrap_or(now));
            m.live
        };
        self.meter_wake.notify_one();
        let st = self.state.lock();
        let strips = meter::metered(&st.defs, self.opts.device_index);
        let readings = self.metering.lock().readings.readings(&strips, &st.values);
        drop(st);
        DeviceMeters { live, readings }
    }

    /// Whether someone asked for meters within the hold.
    fn metering_wanted(&self) -> Option<tokio::time::Instant> {
        self.metering
            .lock()
            .until
            .filter(|u| tokio::time::Instant::now() < *u)
    }
}

/// Holds the meter subscriptions while `meters` is being called:
/// subscribes every strip's peak and clip, waits until a hold passes with
/// no call, unsubscribes.
async fn meterer(core: Arc<Core>) {
    loop {
        core.meter_wake.notified().await;
        if core.metering_wanted().is_none() {
            continue;
        }
        let unit = core.opts.device_index;
        let paths: Vec<String> = meter::metered(&core.state.lock().defs, unit)
            .iter()
            .flat_map(|m| meter::paths(unit, m))
            .collect();
        for p in &paths {
            if let Err(e) = core.client.subscribe(p).await {
                tracing::warn!(error = %e, "apollo: meter subscribe failed");
                break;
            }
        }
        core.metering.lock().live = true;
        while let Some(until) = core.metering_wanted() {
            tokio::select! {
                () = tokio::time::sleep_until(until) => {}
                () = core.meter_wake.notified() => {}
            }
        }
        for p in &paths {
            if let Err(e) = core.client.unsubscribe(p).await {
                tracing::debug!(error = %e, "apollo: meter unsubscribe failed");
                break;
            }
        }
        let mut m = core.metering.lock();
        m.live = false;
        m.readings = Readings::default();
    }
}

/// Client events → device events.
async fn pump(core: Arc<Core>, mut rx: broadcast::Receiver<ClientEvent>) {
    loop {
        match rx.recv().await {
            Ok(ClientEvent::Push { path, data, seq }) => core.on_push(&path, &data, seq),
            Ok(ClientEvent::Closed) | Err(broadcast::error::RecvError::Closed) => {
                core.online.store(false, Ordering::SeqCst);
                core.emit(DeviceEvent::Offline);
                break;
            }
            Err(broadcast::error::RecvError::Lagged(missed)) => {
                tracing::warn!(missed, "apollo: event pump lagged; re-reading");
                core.rescan.notify_one();
            }
        }
    }
}

/// Debounced full re-reads.
async fn rescanner(core: Arc<Core>) {
    loop {
        core.rescan.notified().await;
        tokio::time::sleep(core.opts.rescan_debounce).await;
        match core.refresh().await {
            Ok(_) => core.emit(DeviceEvent::SnapshotReplaced),
            Err(e) => tracing::warn!(error = %e, "apollo: re-read failed"),
        }
    }
}

struct Inner {
    core: Arc<Core>,
    tasks: Vec<JoinHandle<()>>,
    /// Gone when the last clone of the adapter goes ([`ApolloAdapter::liveness`]).
    alive: Arc<()>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

/// One Apollo behind a UA Mixer Engine.
#[derive(Clone)]
pub struct ApolloAdapter {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for ApolloAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApolloAdapter")
            .field("id", &self.inner.core.info.id)
            .field("addr", &self.inner.core.client.addr())
            .field("unit", &self.inner.core.opts.device_index)
            .finish_non_exhaustive()
    }
}

impl ApolloAdapter {
    /// Connect to unit 0 of the engine at `addr`, default options.
    ///
    /// # Errors
    /// See [`ApolloAdapter::connect_with`].
    pub async fn connect(addr: SocketAddr) -> Result<Self> {
        Self::connect_with(addr, ApolloOptions::default()).await
    }

    /// Connect: read the unit (and the matrix, when it carries it),
    /// subscribe to everything mapped, start the event pump.
    ///
    /// Sends only `get` and `subscribe`: connecting never changes the
    /// engine's state.
    ///
    /// # Errors
    /// Connect failure, [`ApolloError::NotFound`] when the engine has no
    /// such unit, or a read failure.
    pub async fn connect_with(addr: SocketAddr, opts: ApolloOptions) -> Result<Self> {
        let client = Client::connect_with(addr, opts.client.clone()).await?;
        let rx = client.subscribe_events();
        let read = read_unit(&client, opts.device_index, opts.matrix, None).await?;
        let unit = read.unit.clone();
        let info = DeviceInfo {
            id: unit.device_id(&opts.fallback_id),
            vendor: VENDOR.to_owned(),
            model: unit.model.clone(),
            serial: unit.serial.clone(),
            firmware: None,
            transport: Transport::Tcp {
                addr: addr.to_string(),
                via: Some("UA Mixer Engine".to_owned()),
            },
            online: true,
        };
        let (events, _) = broadcast::channel(8192);
        let core = Arc::new(Core {
            client,
            opts,
            info,
            state: Mutex::new(State::new(read)),
            events,
            online: AtomicBool::new(unit.online),
            rescan: Notify::new(),
            writing: tokio::sync::Mutex::new(()),
            metering: Mutex::new(Metering::default()),
            meter_wake: Notify::new(),
        });
        let tasks = vec![
            tokio::spawn(pump(Arc::clone(&core), rx)),
            tokio::spawn(rescanner(Arc::clone(&core))),
            tokio::spawn(meterer(Arc::clone(&core))),
        ];
        core.subscribe_all().await?;
        Ok(Self {
            inner: Arc::new(Inner {
                core,
                tasks,
                alive: Arc::new(()),
            }),
        })
    }

    /// The unit as last read.
    #[must_use]
    pub fn unit(&self) -> Unit {
        self.inner.core.state.lock().unit.clone()
    }

    /// A handle that stops upgrading when the last clone of this adapter
    /// goes (the family's claim on a unit lasts as long as its adapter).
    #[must_use]
    pub fn liveness(&self) -> std::sync::Weak<()> {
        Arc::downgrade(&self.inner.alive)
    }

    /// The engine connection (escape hatch: raw `get`, a path patchbay
    /// doesn't map).
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.inner.core.client
    }

    /// The UA property a patchbay path maps to.
    #[must_use]
    pub fn ua_path(&self, path: &str) -> Option<String> {
        self.inner.core.state.lock().def(path).map(|d| d.ua.clone())
    }

    /// The mirror, without I/O (kept current by pushes and read-backs).
    #[must_use]
    pub fn cached_snapshot(&self) -> DeviceSnapshot {
        self.inner.core.snapshot()
    }
}

impl DeviceAdapter for ApolloAdapter {
    fn info(&self) -> DeviceInfo {
        self.inner.core.info()
    }

    async fn snapshot(&self) -> Result<DeviceSnapshot, DeviceError> {
        let core = &self.inner.core;
        if core.refresh().await? {
            core.emit(DeviceEvent::SnapshotReplaced);
        }
        Ok(core.snapshot())
    }

    /// The mirror: every value came from the engine (the connect read,
    /// subscription pushes, write read-backs, re-reads).
    #[allow(clippy::unused_async_trait_impl)]
    async fn current(&self) -> Result<DeviceSnapshot, DeviceError> {
        let core = Arc::clone(&self.inner.core);
        Ok(core.snapshot())
    }

    async fn apply_param(
        &self,
        path: &str,
        value: ParamValue,
        guard: WriteGuard,
    ) -> Result<(), DeviceError> {
        let core = &self.inner.core;
        let def = core
            .state
            .lock()
            .def(path)
            .cloned()
            .ok_or_else(|| DeviceError::UnknownParam(path.to_owned()))?;
        if !def.writable {
            return Err(DeviceError::ReadOnly(path.to_owned()));
        }
        if def.disruptive && guard != WriteGuard::AllowDisruptive {
            return Err(DeviceError::DisruptiveWrite(path.to_owned()));
        }
        if core.client.is_closed() {
            return Err(DeviceError::Offline);
        }
        core.write_param(def, value).await
    }

    async fn set_route(
        &self,
        output: ChannelRef,
        source: Option<ChannelRef>,
    ) -> Result<(), DeviceError> {
        self.inner.core.route(&output, source.as_ref()).await
    }

    fn subscribe(&self) -> broadcast::Receiver<DeviceEvent> {
        self.inner.core.events.subscribe()
    }

    /// Each strip's peak and clip. The first call subscribes them (the
    /// engine then sends each as it moves) and answers `live: false`;
    /// they are unsubscribed [`METER_HOLD`] after the last call.
    #[allow(clippy::unused_async_trait_impl)]
    async fn meters(&self) -> Result<DeviceMeters, DeviceError> {
        let core = &self.inner.core;
        if core.client.is_closed() {
            return Err(DeviceError::Offline);
        }
        Ok(core.meters())
    }
}
