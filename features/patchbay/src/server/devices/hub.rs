//! [`DeviceHub`]: owns every configured hardware adapter.
//!
//! One supervisor task per config entry connects (discovering if
//! needed), forwards the adapter's events into the RPC stream, and on
//! a drop reconnects with exponential backoff. Nothing here touches
//! `PipeWire`: a device being offline only ever fails device calls, and
//! the hub runs the same on macOS (no `PipeWire` engine) as on Linux.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::device::{DeviceEvent, DeviceInfo, WriteGuard};
use crate::proto::{
    ChangeOp, DeviceChannel, DeviceConfig, DeviceCrosspoint, DeviceEventKind, DeviceEventWire,
    DeviceLinkState, DeviceMetersView, DeviceParamValue, DeviceRestoreReport, DeviceRestoreStatus,
    DeviceSettingSnapshot, DeviceSnapshotInfo, DeviceSummary, DeviceView, FamilyInfo, ParamView,
    PatchbayError, path_in_prefix,
};
use futures_util::FutureExt as _;
use parking_lot::Mutex;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use super::cache::DiscoveryCache;
use super::{meters, names, wire};
use crate::family::{Adapter, ConnectCtx, ConnectError, DeviceFamily, Families};
use crate::server::plan::devices::{self as planner, DeviceOp};
use crate::server::presets::PresetStore;
use crate::server::telemetry as tel;

const BACKOFF_MIN: Duration = Duration::from_secs(2);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// How long a session has to last before the backoff is considered
/// earned back.
///
/// Resetting on `connect` alone makes a flapping device reconnect at
/// [`BACKOFF_MIN`] forever. Against the Antelope Manager Server that
/// churn is not harmless: connecting every two seconds broke its
/// heartbeat to the Galaxy 32 and it tore the Thunderbolt device down
/// (`Heart beat exception` → `_stop_device` → `Stopping server for
/// device`). A connection that dies immediately has not proved
/// anything, so it does not earn a fresh backoff.
const SESSION_EARNS_RESET: Duration = Duration::from_secs(30);

/// Live state of one configured device.
struct SlotState {
    adapter: Option<Adapter>,
    /// Last known identity (kept while offline).
    info: Option<DeviceInfo>,
    link: DeviceLinkState,
    error: String,
    /// Reached at least once (a later failure is *offline*, not *not
    /// found*).
    ever_online: bool,
}

struct Slot {
    config: DeviceConfig,
    state: Mutex<SlotState>,
    /// Its family's port naming, if any ([`DeviceFamily::port_namer`]).
    naming: Option<super::naming::NamingCtx>,
}

impl Slot {
    fn summary(&self) -> DeviceSummary {
        let st = self.state.lock();
        let mut s = blank_summary(&self.config.name, &self.config.kind);
        if let Some(info) = st
            .adapter
            .as_ref()
            .map(|a| a.info())
            .or_else(|| st.info.clone())
        {
            wire::apply_info(&mut s, &info);
        }
        s.state = st.link;
        s.error.clone_from(&st.error);
        s
    }

    fn adapter(&self) -> Result<Adapter, PatchbayError> {
        let st = self.state.lock();
        st.adapter.clone().ok_or_else(|| {
            let why = if st.error.is_empty() {
                format!("{} is {:?}", self.config.name, st.link)
            } else {
                format!("{} is {:?}: {}", self.config.name, st.link, st.error)
            };
            PatchbayError::device("offline", why)
        })
    }

    fn id(&self) -> String {
        let st = self.state.lock();
        st.info
            .as_ref()
            .map(|i| i.id.to_string())
            .unwrap_or_default()
    }
}

/// A summary with only the config half filled in.
pub(crate) fn blank_summary(name: &str, kind: &str) -> DeviceSummary {
    DeviceSummary {
        id: String::new(),
        name: name.to_owned(),
        kind: kind.to_owned(),
        vendor: String::new(),
        model: String::new(),
        serial: String::new(),
        firmware: String::new(),
        transport: String::new(),
        state: DeviceLinkState::Connecting,
        error: String::new(),
    }
}

/// Every configured device + the event hub the RPC stream serves.
pub(crate) struct DeviceHub {
    slots: Vec<Arc<Slot>>,
    events: architect::PubSub<DeviceEventWire>,
    presets: Arc<PresetStore>,
    infos: Vec<FamilyInfo>,
}

/// `PATCHBAY_DEVICES=off` (or `0`/`false`) disables the device layer.
pub(crate) fn devices_disabled_by_env() -> bool {
    std::env::var("PATCHBAY_DEVICES").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false"
        )
    })
}

impl DeviceHub {
    /// Build from config and start a supervisor per enabled entry, each
    /// connected by the family for its `kind`. With no `devices` section
    /// the families' defaults are used ([`Families::defaults`]).
    ///
    /// Needs a tokio runtime to supervise; without one (a sync caller)
    /// the devices are listed but stay offline.
    pub(crate) fn start(
        presets: Arc<PresetStore>,
        families: &Families,
        naming: Arc<super::naming::PortNaming>,
    ) -> Self {
        Self::start_inner(
            presets,
            families,
            &ConnectCtx::new(Arc::new(DiscoveryCache::open())),
            &naming,
        )
    }

    /// [`Self::start`] with the connect context given (a test's in-memory
    /// discovery cache).
    #[cfg(test)]
    pub(crate) fn start_with(
        presets: Arc<PresetStore>,
        families: &Families,
        ctx: &ConnectCtx,
    ) -> Self {
        Self::start_inner(presets, families, ctx, &Arc::default())
    }

    /// [`Self::start_with`], recording derived port names in `naming`
    /// (the engine's, which its alias and route planning read).
    pub(crate) fn start_inner(
        presets: Arc<PresetStore>,
        families: &Families,
        ctx: &ConnectCtx,
        naming: &Arc<super::naming::PortNaming>,
    ) -> Self {
        let events = architect::PubSub::sliding(4096);
        // Each family's info and defaults, asked once and guarded: a
        // family that panics there is reported, never takes the engine
        // down.
        let infos: Vec<FamilyInfo> = families.all().iter().map(guarded_info).collect();
        let configs = if devices_disabled_by_env() {
            Vec::new()
        } else {
            let c = presets.device_configs();
            if c.is_empty() {
                families.all().iter().flat_map(guarded_defaults).collect()
            } else {
                c
            }
        };
        let runtime = tokio::runtime::Handle::try_current().ok();
        let mut slots = Vec::new();
        for config in configs {
            let kind = families.find(&config.kind).cloned();
            let (link, error) = match (!config.is_enabled(), kind.as_ref(), &runtime) {
                (true, _, _) => (DeviceLinkState::Disabled, String::new()),
                (false, None, _) => (
                    DeviceLinkState::Offline,
                    super::registry::no_family(
                        &config.kind,
                        &families.kinds(),
                        crate::family::FAMILIES_HERE,
                    ),
                ),
                (false, Some(_), None) => (
                    DeviceLinkState::Offline,
                    "no async runtime to supervise the device".to_owned(),
                ),
                (false, Some(k), Some(_))
                    if config.addr.is_empty()
                        && infos.iter().any(|i| i.kind == k.kind() && i.discovers) =>
                {
                    (DeviceLinkState::Searching, String::new())
                }
                (false, Some(_), Some(_)) => (DeviceLinkState::Connecting, String::new()),
            };
            let naming_ctx =
                kind.as_ref()
                    .and_then(guarded_namer)
                    .map(|namer| super::naming::NamingCtx {
                        namer,
                        config: config.clone(),
                        presets: Arc::clone(&presets),
                        naming: Arc::clone(naming),
                    });
            let slot = Arc::new(Slot {
                config,
                naming: naming_ctx,
                state: Mutex::new(SlotState {
                    adapter: None,
                    info: None,
                    link,
                    error,
                    ever_online: false,
                }),
            });
            if let (
                DeviceLinkState::Connecting | DeviceLinkState::Searching,
                Some(rt),
                Some(kind),
            ) = (link, &runtime, kind)
            {
                rt.spawn(supervise(
                    Arc::clone(&slot),
                    kind,
                    ctx.clone(),
                    events.clone(),
                ));
            }
            slots.push(slot);
        }
        Self {
            slots,
            events,
            presets,
            infos,
        }
    }

    /// Re-derive the port names of `query` (any device addressing; empty
    /// = every device that names its ports), importing the vendor's
    /// channel names the config lacks first when `import` is set.
    /// Returns how many devices were derived.
    pub(crate) async fn refresh_port_names(
        &self,
        query: &str,
        import: bool,
    ) -> Result<u32, PatchbayError> {
        let slots: Vec<Arc<Slot>> = if query.is_empty() {
            self.slots.clone()
        } else {
            vec![Arc::clone(self.resolve(query)?)]
        };
        let mut n = 0_u32;
        for slot in slots {
            let Some(ctx) = &slot.naming else { continue };
            if import {
                ctx.import(true).await;
            }
            let Ok(adapter) = slot.adapter() else {
                continue;
            };
            ctx.derive(&adapter, &slot.id()).await;
            n = n.saturating_add(1);
        }
        Ok(n)
    }

    /// Rename a device-side channel (`ADAT_IN0:1`) in patchbay's own
    /// channel names (empty clears it), then re-derive that device.
    pub(crate) async fn set_channel_name(
        &self,
        query: &str,
        channel: String,
        name: String,
    ) -> Result<(), PatchbayError> {
        let slot = Arc::clone(self.resolve(query)?);
        let device = slot.config.name.clone();
        let presets = Arc::clone(&self.presets);
        tokio::task::spawn_blocking(move || {
            presets.set_channel_names(&device, [(channel, name)], false)
        })
        .await
        .map_err(|e| PatchbayError::Internal(e.to_string()))?;
        if let (Some(ctx), Ok(adapter)) = (&slot.naming, slot.adapter()) {
            ctx.derive(&adapter, &slot.id()).await;
        }
        Ok(())
    }

    /// Config name of the device `query` addresses.
    pub(crate) fn device_name(&self, query: &str) -> Result<String, PatchbayError> {
        self.resolve(query).map(|s| s.config.name.clone())
    }

    /// What each family is, in order: asked once, when the hub started.
    pub(crate) fn family_infos(&self) -> Vec<FamilyInfo> {
        self.infos.clone()
    }

    pub(crate) const fn events(&self) -> &architect::PubSub<DeviceEventWire> {
        &self.events
    }

    pub(crate) fn list(&self) -> Vec<DeviceSummary> {
        self.slots.iter().map(|s| s.summary()).collect()
    }

    /// Resolve a device reference: exact id or config name first, then
    /// a unique case-insensitive substring of id / name / model / serial.
    fn resolve(&self, query: &str) -> Result<&Arc<Slot>, PatchbayError> {
        let q = query.trim();
        if q.is_empty() {
            return Err(PatchbayError::not_found("device", &q));
        }
        if let Some(s) = self
            .slots
            .iter()
            .find(|s| s.id() == q || s.config.name == q)
        {
            return Ok(s);
        }
        let ql = q.to_lowercase();
        let hits: Vec<&Arc<Slot>> = self
            .slots
            .iter()
            .filter(|s| {
                let sum = s.summary();
                [&sum.id, &sum.name, &sum.model, &sum.serial]
                    .iter()
                    .any(|f| f.to_lowercase().contains(&ql))
            })
            .collect();
        match hits.as_slice() {
            [one] => Ok(one),
            [] => Err(PatchbayError::not_found("device", &q)),
            many => Err(PatchbayError::device(
                "ambiguous_device",
                format!(
                    "'{q}' matches {} devices ({}); use the full id",
                    many.len(),
                    many.iter()
                        .map(|s| s.summary().id)
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )),
        }
    }

    /// The adapter's current view of the whole device (its live mirror
    /// where it keeps one — see `DeviceAdapter::current`).
    pub(crate) async fn view(&self, id: &str) -> Result<DeviceView, PatchbayError> {
        let slot = self.resolve(id)?;
        let adapter = slot.adapter()?;
        let snap = adapter.current().await.map_err(|e| wire::error(&e))?;
        Ok(wire::view(slot.summary(), &snap))
    }

    /// The device as the change planner sees it: its canonical id, its
    /// params (channel names included) and its routing, from the
    /// adapter's current view.
    pub(crate) async fn plan_state(
        &self,
        query: &str,
    ) -> Result<crate::server::plan::changes::DeviceState, PatchbayError> {
        let slot = Arc::clone(self.resolve(query)?);
        let v = self.view(query).await?;
        let names = self.name_params(&slot, &v);
        Ok(crate::server::plan::changes::DeviceState {
            id: v.summary.id.clone(),
            input_groups: v.inputs.iter().map(|g| g.id.clone()).collect(),
            params: v.params.into_iter().chain(names).collect(),
            routes: v.routes,
        })
    }

    /// The device's level meters, read now (on demand: see
    /// `DeviceAdapter::meters`).
    pub(crate) async fn meters(&self, id: &str) -> Result<DeviceMetersView, PatchbayError> {
        let slot = self.resolve(id)?;
        let adapter = slot.adapter()?;
        let read = adapter.meters().await.map_err(|e| wire::error(&e))?;
        let v = meters::view(&slot.summary(), Ok(read));
        tel::set(
            tel::METER_CHANNELS,
            i64::try_from(v.readings.len()).unwrap_or(i64::MAX),
        );
        Ok(v)
    }

    /// Every configured device's meters, read concurrently; a device that
    /// is offline or has none says why.
    pub(crate) async fn all_meters(&self) -> Vec<DeviceMetersView> {
        let reads = self.slots.iter().map(|slot| async move {
            let read = match slot.adapter() {
                Ok(a) => a.meters().await.map_err(|e| meters::reason(&e)),
                Err(e) => Err(e.to_string()),
            };
            meters::view(&slot.summary(), read)
        });
        let out = futures_util::future::join_all(reads).await;
        tel::set(
            tel::METER_DEVICES,
            i64::try_from(out.len()).unwrap_or(i64::MAX),
        );
        out
    }

    /// Fresh read of the whole device from the hardware.
    async fn fresh_view(&self, id: &str) -> Result<DeviceView, PatchbayError> {
        let slot = self.resolve(id)?;
        let adapter = slot.adapter()?;
        let snap = adapter.snapshot().await.map_err(|e| wire::error(&e))?;
        Ok(wire::view(slot.summary(), &snap))
    }

    /// The device's params under `prefix`, its channel names
    /// (`name/<GROUP>/<n>`, see [`names`]) included when its family
    /// names its ports.
    pub(crate) async fn params(
        &self,
        id: &str,
        prefix: &str,
    ) -> Result<Vec<ParamView>, PatchbayError> {
        let slot = Arc::clone(self.resolve(id)?);
        let v = self.view(id).await?;
        let names = self.name_params(&slot, &v);
        Ok(v.params
            .into_iter()
            .chain(names)
            .filter(|p| path_in_prefix(&p.path, prefix))
            .collect())
    }

    /// `slot`'s channel-name params (none unless its family names ports).
    fn name_params(&self, slot: &Slot, v: &DeviceView) -> Vec<ParamView> {
        if slot.naming.is_none() {
            return Vec::new();
        }
        names::params(
            v.inputs.iter().chain(&v.outputs),
            &self.presets.channel_names(&slot.config.name),
        )
    }

    /// Write a `name/<GROUP>/<n>` param: patchbay's channel name, not
    /// the device. Returns the param as it now reads.
    async fn set_name_param(
        &self,
        id: &str,
        path: &str,
        value: &DeviceParamValue,
    ) -> Result<ParamView, PatchbayError> {
        let slot = Arc::clone(self.resolve(id)?);
        let v = self.view(id).await?;
        let key = slot
            .naming
            .as_ref()
            .and_then(|_| names::channel_key(path, v.inputs.iter().chain(&v.outputs)))
            .ok_or_else(|| PatchbayError::not_found("device param", &path))?;
        let DeviceParamValue::Text(name) = value else {
            return Err(PatchbayError::device(
                "invalid_value",
                format!("{path}: a channel name is text"),
            ));
        };
        self.set_channel_name(id, key, name.trim().to_owned())
            .await?;
        self.name_params(&slot, &v)
            .into_iter()
            .find(|p| p.path == path)
            .ok_or_else(|| PatchbayError::not_found("device param", &path))
    }

    async fn apply(
        adapter: &Adapter,
        path: &str,
        value: &DeviceParamValue,
        allow_disruptive: bool,
    ) -> Result<(), PatchbayError> {
        let guard = if allow_disruptive {
            WriteGuard::AllowDisruptive
        } else {
            WriteGuard::Normal
        };
        adapter
            .apply_param(path, wire::value_from_wire(value), guard)
            .await
            .map_err(|e| wire::error(&e))
    }

    pub(crate) async fn set_param(
        &self,
        id: &str,
        path: &str,
        value: &DeviceParamValue,
        allow_disruptive: bool,
    ) -> Result<ParamView, PatchbayError> {
        if path.starts_with(names::PREFIX) {
            return self.set_name_param(id, path, value).await;
        }
        let slot = self.resolve(id)?;
        let adapter = slot.adapter()?;
        Self::apply(&adapter, path, value, allow_disruptive).await?;
        // Source of truth is the device: `apply_param` confirmed the write
        // by reading it back, and the adapter's mirror holds that value.
        let snap = adapter.current().await.map_err(|e| wire::error(&e))?;
        snap.param(path)
            .map(wire::param)
            .ok_or_else(|| PatchbayError::not_found("device param", &path))
    }

    pub(crate) async fn set_route(
        &self,
        id: &str,
        output: &DeviceChannel,
        source: Option<&DeviceChannel>,
    ) -> Result<DeviceCrosspoint, PatchbayError> {
        let slot = self.resolve(id)?;
        let adapter = slot.adapter()?;
        let out = wire::channel_from_wire(output);
        adapter
            .set_route(out.clone(), source.map(wire::channel_from_wire))
            .await
            .map_err(|e| wire::error(&e))?;
        let snap = adapter.current().await.map_err(|e| wire::error(&e))?;
        Ok(DeviceCrosspoint {
            output: output.clone(),
            source: snap
                .source_of(&out)
                .ok_or_else(|| PatchbayError::not_found("device output", &output.label()))?
                .map(wire::channel),
        })
    }

    // ── Snapshots ────────────────────────────────────────────────────

    pub(crate) async fn save_snapshot(
        &self,
        id: &str,
        name: &str,
        include: Vec<String>,
        exclude: Vec<String>,
    ) -> Result<DeviceSnapshotInfo, PatchbayError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(PatchbayError::Internal("snapshot name is empty".into()));
        }
        // A saved snapshot must be exactly what the hardware holds now.
        let live = self.fresh_view(id).await?;
        let (params, routes) = planner::capture(&live, &include, &exclude);
        let snap = DeviceSettingSnapshot {
            name: name.to_owned(),
            device: live.summary.id.clone(),
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            include,
            exclude,
            params,
            routes,
        };
        let info = snap.info();
        let presets = Arc::clone(&self.presets);
        tokio::task::spawn_blocking(move || presets.save_device_snapshot(snap))
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))?;
        Ok(info)
    }

    pub(crate) fn snapshots(&self) -> Vec<DeviceSnapshotInfo> {
        self.presets
            .device_snapshots()
            .iter()
            .map(DeviceSettingSnapshot::info)
            .collect()
    }

    pub(crate) async fn delete_snapshot(&self, name: &str) -> Result<(), PatchbayError> {
        let presets = Arc::clone(&self.presets);
        let n = name.to_owned();
        let removed = tokio::task::spawn_blocking(move || presets.delete_device_snapshot(&n))
            .await
            .map_err(|e| PatchbayError::Internal(e.to_string()))?;
        if removed {
            Ok(())
        } else {
            Err(PatchbayError::not_found("device snapshot", &name))
        }
    }

    /// Diff (`dry_run`) or restore a saved snapshot onto its device.
    ///
    /// Also returns the ops that put back every item it wrote (newest
    /// first, on the device's canonical id), for the change journal.
    pub(crate) async fn restore(
        &self,
        name: &str,
        only: &[String],
        dry_run: bool,
        allow_disruptive: bool,
    ) -> Result<(DeviceRestoreReport, Vec<ChangeOp>), PatchbayError> {
        let snap = self
            .presets
            .device_snapshot(name)
            .ok_or_else(|| PatchbayError::not_found("device snapshot", &name))?;
        let slot = self.resolve(&snap.device)?;
        let adapter = slot.adapter()?;
        let live = wire::view(
            slot.summary(),
            &adapter.snapshot().await.map_err(|e| wire::error(&e))?,
        );
        let plan = planner::plan(&live, &snap, only, allow_disruptive);
        let mut items = Vec::with_capacity(plan.items.len());
        let mut inverse = Vec::new();
        for p in plan.items {
            let mut item = p.item;
            if let (false, Some(op)) = (dry_run, p.op) {
                let res = match &op {
                    DeviceOp::Param { path, value } => {
                        Self::apply(&adapter, path, value, allow_disruptive).await
                    }
                    DeviceOp::Route { output, source } => adapter
                        .set_route(
                            wire::channel_from_wire(output),
                            source.as_ref().map(wire::channel_from_wire),
                        )
                        .await
                        .map_err(|e| wire::error(&e)),
                };
                match res {
                    Ok(()) => {
                        item.status = DeviceRestoreStatus::Applied;
                        inverse.extend(inverse_of(&live, &op));
                    }
                    Err(e) => {
                        item.status = DeviceRestoreStatus::Failed;
                        item.error = e.to_string();
                    }
                }
            }
            items.push(item);
        }
        inverse.reverse();
        Ok((
            DeviceRestoreReport {
                snapshot: snap.name,
                device: snap.device,
                dry_run,
                unchanged: plan.unchanged,
                items,
            },
            inverse,
        ))
    }
}

/// The op that puts `op`'s target back to what `live` held before it.
fn inverse_of(live: &DeviceView, op: &DeviceOp) -> Option<ChangeOp> {
    let device = live.summary.id.clone();
    match op {
        DeviceOp::Param { path, .. } => {
            live.params
                .iter()
                .find(|p| p.path == *path)
                .map(|p| ChangeOp::SetDeviceParam {
                    device,
                    path: path.clone(),
                    value: p.value.clone(),
                })
        }
        DeviceOp::Route { output, .. } => {
            live.routes
                .iter()
                .find(|c| c.output == *output)
                .map(|c| ChangeOp::SetDeviceRoute {
                    device,
                    output: output.clone(),
                    source: c.source.clone(),
                })
        }
    }
}

fn publish(events: &architect::PubSub<DeviceEventWire>, device: &str, event: DeviceEventKind) {
    events.publish(DeviceEventWire {
        device: device.to_owned(),
        event,
    });
}

/// What a family's code panicked with, as text.
fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic".to_owned())
}

/// A family's info, or one that says it panicked.
fn guarded_info(family: &Arc<dyn DeviceFamily>) -> FamilyInfo {
    std::panic::catch_unwind(AssertUnwindSafe(|| family.info())).unwrap_or_else(|panic| {
        let why = panic_text(&*panic);
        tracing::warn!(kind = family.kind(), panic = %why, "patchbay: a device family's info() panicked");
        FamilyInfo {
            kind: family.kind().to_owned(),
            label: family.kind().to_owned(),
            platforms: Vec::new(),
            available: false,
            unavailable: format!("its info() panicked: {why}"),
            origin: String::new(),
            discovers: false,
        }
    })
}

/// A family's port naming, or none when asking panicked.
fn guarded_namer(family: &Arc<dyn DeviceFamily>) -> Option<Arc<dyn crate::naming::PortNamer>> {
    std::panic::catch_unwind(AssertUnwindSafe(|| family.port_namer())).unwrap_or_else(|panic| {
        tracing::warn!(kind = family.kind(), panic = %panic_text(&*panic), "patchbay: a device family's port_namer() panicked");
        None
    })
}

/// A family's default devices, or none when asking panicked.
fn guarded_defaults(family: &Arc<dyn DeviceFamily>) -> Vec<DeviceConfig> {
    std::panic::catch_unwind(AssertUnwindSafe(|| family.defaults())).unwrap_or_else(|panic| {
        tracing::warn!(kind = family.kind(), panic = %panic_text(&*panic), "patchbay: a device family's defaults() panicked");
        Vec::new()
    })
}

/// Connect one device and take what the hub needs from the adapter (its
/// events, its info), with every call into the family's code guarded: a
/// panic in `connect`, or in the adapter's `subscribe` or `info`, is a
/// failed connect like any other, retried with the same backoff.
async fn connect_guarded(
    family: &dyn DeviceFamily,
    config: &DeviceConfig,
    ctx: &ConnectCtx,
) -> Result<(Adapter, broadcast::Receiver<DeviceEvent>, DeviceInfo), ConnectError> {
    let connect = std::panic::catch_unwind(AssertUnwindSafe(|| {
        family.connect(config.clone(), ctx.clone())
    }))
    .map_err(|panic| ConnectError::Failed(format!("connect panicked: {}", panic_text(&*panic))))?;
    let adapter = AssertUnwindSafe(connect)
        .catch_unwind()
        .await
        .map_err(|panic| {
            ConnectError::Failed(format!("connect panicked: {}", panic_text(&*panic)))
        })??;
    // Subscribe before announcing so nothing slips between.
    std::panic::catch_unwind(AssertUnwindSafe(|| (adapter.subscribe(), adapter.info())))
        .map(|(rx, info)| (adapter, rx, info))
        .map_err(|panic| {
            ConnectError::Failed(format!("the device panicked: {}", panic_text(&*panic)))
        })
}

/// State after a failed connect attempt: discovery finding nothing is
/// *not found* — unless the device was reached before, then it's
/// *offline* (it went away).
const fn link_after_failure(e: &ConnectError, ever_online: bool) -> DeviceLinkState {
    match (e, ever_online) {
        (ConnectError::NotFound(_), false) => DeviceLinkState::NotFound,
        _ => DeviceLinkState::Offline,
    }
}

/// Connect → forward events → on drop, back off and reconnect. Runs for
/// the life of the process.
async fn supervise(
    slot: Arc<Slot>,
    family: Arc<dyn DeviceFamily>,
    ctx: ConnectCtx,
    events: architect::PubSub<DeviceEventWire>,
) {
    let mut backoff = BACKOFF_MIN;
    loop {
        match connect_guarded(&*family, &slot.config, &ctx).await {
            Ok((adapter, mut rx, info)) => {
                let up_since = std::time::Instant::now();
                let id = info.id.to_string();
                {
                    let mut st = slot.state.lock();
                    st.adapter = Some(Arc::clone(&adapter));
                    st.info = Some(info);
                    st.link = DeviceLinkState::Online;
                    st.error.clear();
                    st.ever_online = true;
                }
                tracing::info!(device = %id, name = %slot.config.name, "device online");
                publish(&events, &id, DeviceEventKind::Online);
                // Derived port names follow the device for this session.
                let naming = slot.naming.clone().and_then(|ctx| {
                    let rx =
                        std::panic::catch_unwind(AssertUnwindSafe(|| adapter.subscribe())).ok()?;
                    Some(tokio::spawn(super::naming::run(
                        ctx,
                        Arc::clone(&adapter),
                        id.clone(),
                        rx,
                    )))
                });
                let reason = loop {
                    match rx.recv().await {
                        Ok(DeviceEvent::Offline) => break "connection closed".to_owned(),
                        Ok(ev) => publish(&events, &id, wire::event(&ev)),
                        Err(RecvError::Lagged(n)) => {
                            tracing::warn!(device = %id, missed = n, "device events lagged");
                            publish(&events, &id, DeviceEventKind::SnapshotReplaced);
                        }
                        Err(RecvError::Closed) => break "event channel closed".to_owned(),
                    }
                };
                {
                    let mut st = slot.state.lock();
                    st.adapter = None;
                    st.link = DeviceLinkState::Offline;
                    st.error.clone_from(&reason);
                }
                if let Some(task) = naming {
                    task.abort();
                }
                tracing::warn!(device = %id, %reason, "device offline; reconnecting");
                publish(&events, &id, DeviceEventKind::Offline);
                if up_since.elapsed() >= SESSION_EARNS_RESET {
                    backoff = BACKOFF_MIN;
                }
            }
            Err(e) => {
                let mut st = slot.state.lock();
                st.link = link_after_failure(&e, st.ever_online);
                let msg = e.message().to_owned();
                if st.error != msg {
                    tracing::info!(name = %slot.config.name, error = %msg, "device connect failed");
                }
                st.error = msg;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = backoff.saturating_mul(2).min(BACKOFF_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_states() {
        let nf = ConnectError::NotFound("x".into());
        let failed = ConnectError::Failed("x".into());
        assert_eq!(link_after_failure(&nf, false), DeviceLinkState::NotFound);
        assert_eq!(link_after_failure(&nf, true), DeviceLinkState::Offline);
        assert_eq!(link_after_failure(&failed, false), DeviceLinkState::Offline);
    }
}
