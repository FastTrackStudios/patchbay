//! Rig scenes: capture, recall and delete — the dishonest skin around
//! [`crate::server::plan::scenes`].
//!
//! Recall reads each section's live side, asks the planner what differs,
//! and (unless it's a dry run) writes the plan's ops one by one, in the
//! fixed order clock → devices → buses → routes → links. The first
//! section that fails stops the recall; the report says which sections
//! were already applied.

use std::future::Future;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::proto::{
    PatchbayError, RigScene, SceneBus, SceneChangeStatus, SceneClock, SceneDevice, SceneInfo,
    SceneLinks, SceneRecall, SceneReport, SceneSave, SceneSection, SceneSectionReport,
};
use crate::server::plan::scenes::{
    self as planner, ClockOp, Extras, LiveClock, SectionPlan, not_run, section_state,
};
use crate::server::telemetry as tel;

use super::{PatchbayBackend, apply_named_routes};

/// A section's outcome before it becomes a report line.
struct Outcome {
    plan: SectionPlan<()>,
    error: String,
    note: String,
}

impl Outcome {
    fn failed(error: &impl ToString) -> Self {
        Self {
            plan: SectionPlan::default(),
            error: error.to_string(),
            note: String::new(),
        }
    }

    fn report(self, section: SceneSection) -> SceneSectionReport {
        SceneSectionReport {
            section,
            state: section_state(&self.plan.changes, !self.error.is_empty()),
            unchanged: self.plan.unchanged,
            changes: self.plan.changes,
            error: self.error,
            note: self.note,
        }
    }
}

/// Write `plan`'s ops in order (unless `dry_run`), marking the changes
/// each one carries as applied or failed. Stops at the first failed op:
/// what it didn't reach stays `Planned`.
async fn run<Op, F, Fut>(plan: SectionPlan<Op>, dry_run: bool, mut write: F) -> Outcome
where
    F: FnMut(Op) -> Fut,
    Fut: Future<Output = Result<(), PatchbayError>>,
{
    let SectionPlan {
        unchanged,
        mut changes,
        ops,
    } = plan;
    if !dry_run {
        for planned in ops {
            let result = write(planned.op).await;
            for at in planned.changes {
                let Some(c) = changes.get_mut(at) else {
                    continue;
                };
                match &result {
                    Ok(()) => c.status = SceneChangeStatus::Applied,
                    Err(e) => {
                        c.status = SceneChangeStatus::Failed;
                        c.error = e.to_string();
                    }
                }
            }
            if result.is_err() {
                break;
            }
        }
    }
    Outcome {
        plan: SectionPlan {
            unchanged,
            changes,
            ops: Vec::new(),
        },
        error: String::new(),
        note: String::new(),
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn invalid(msg: impl Into<String>) -> PatchbayError {
    PatchbayError::device("invalid_value", msg)
}

impl PatchbayBackend {
    pub(super) fn scene_infos(&self) -> Vec<SceneInfo> {
        self.inner
            .presets
            .scenes()
            .iter()
            .map(RigScene::info)
            .collect()
    }

    pub(super) fn scene_by_name(&self, name: &str) -> Result<RigScene, PatchbayError> {
        self.inner
            .presets
            .scene(name)
            .ok_or_else(|| PatchbayError::not_found("scene", &name))
    }

    // ── Save ────────────────────────────────────────────────────────

    pub(super) async fn scene_save(&self, req: SceneSave) -> Result<SceneInfo, PatchbayError> {
        let name = req.name.trim().to_owned();
        if name.is_empty() {
            return Err(invalid("scene name is empty"));
        }
        if name.contains('@') {
            return Err(invalid(
                "a scene name can't contain '@' (it names device snapshots)",
            ));
        }
        tel::set(tel::SCENE_NAME, name.clone());
        let keep = |s: SceneSection| !req.skip.contains(&s);

        let links = if keep(SceneSection::Links) {
            Some(self.capture_links(&req)?)
        } else {
            None
        };
        let clock = if keep(SceneSection::Clock) {
            Some(
                self.blocking(|_| SceneClock {
                    force_quantum: crate::server::clock::clock_info().force_quantum,
                    defaults: Some(crate::server::clock::clock_defaults()),
                })
                .await?,
            )
        } else {
            None
        };
        let devices = if keep(SceneSection::Devices) {
            self.capture_devices(&name, &req).await?
        } else {
            Vec::new()
        };
        let presets = &self.inner.presets;
        let scene = RigScene {
            name,
            description: req.description,
            created: now_secs(),
            clock,
            devices,
            buses: keep(SceneSection::Buses)
                .then(|| presets.input_buses().iter().map(SceneBus::of).collect()),
            routes: keep(SceneSection::Routes).then(|| presets.routes()),
            links,
        };
        let info = scene.info();
        self.blocking(move |this| this.inner.presets.save_scene(scene))
            .await?;
        Ok(info)
    }

    fn capture_links(&self, req: &SceneSave) -> Result<SceneLinks, PatchbayError> {
        let preset = req.preset.trim();
        if preset.is_empty() {
            return Ok(SceneLinks {
                preset: String::new(),
                links: self.links_by_names(),
                exclusive: req.exclusive,
            });
        }
        if self.inner.presets.preset(preset).is_none() {
            return Err(PatchbayError::not_found("preset", &preset));
        }
        Ok(SceneLinks {
            preset: preset.to_owned(),
            links: Vec::new(),
            exclusive: req.exclusive,
        })
    }

    /// The referenced snapshots, then a fresh snapshot of each `capture`
    /// device. If a capture fails, the snapshots this call created are
    /// deleted again and the error returned.
    async fn capture_devices(
        &self,
        scene: &str,
        req: &SceneSave,
    ) -> Result<Vec<SceneDevice>, PatchbayError> {
        let mut out = Vec::new();
        for name in &req.snapshots {
            let snap = self
                .inner
                .presets
                .device_snapshot(name)
                .ok_or_else(|| PatchbayError::not_found("device snapshot", name))?;
            out.push(SceneDevice {
                device: snap.device,
                snapshot: snap.name,
                owned: false,
            });
        }
        let mut created = Vec::new();
        for query in &req.capture {
            match self.capture_device(scene, query).await {
                Ok((device, fresh)) => {
                    if fresh {
                        created.push(device.snapshot.clone());
                    }
                    out.push(device);
                }
                Err(e) => {
                    for snapshot in created {
                        // Best-effort cleanup: a leftover snapshot is
                        // harmless and listed in `device snapshot list`.
                        let _ = self.inner.devices.delete_snapshot(&snapshot).await;
                    }
                    return Err(e);
                }
            }
        }
        Ok(out)
    }

    /// Snapshot one device as `<scene>@<device>`; also says whether the
    /// snapshot is new (not an overwrite of an earlier save).
    async fn capture_device(
        &self,
        scene: &str,
        query: &str,
    ) -> Result<(SceneDevice, bool), PatchbayError> {
        let device = self.inner.devices.device_name(query)?;
        let snapshot = format!("{scene}@{device}");
        let fresh = self.inner.presets.device_snapshot(&snapshot).is_none();
        let info = self
            .inner
            .devices
            .save_snapshot(query, &snapshot, Vec::new(), Vec::new())
            .await?;
        Ok((
            SceneDevice {
                device: info.device,
                snapshot: info.name,
                owned: true,
            },
            fresh,
        ))
    }

    // ── Delete ──────────────────────────────────────────────────────

    pub(super) async fn scene_delete(&self, name: String) -> Result<(), PatchbayError> {
        self.blocking(move |this| this.inner.presets.delete_scene(&name).ok_or(name))
            .await?
            .map(drop)
            .map_err(|name| PatchbayError::not_found("scene", &name))
    }

    // ── Recall ──────────────────────────────────────────────────────

    pub(super) async fn scene_recall(
        &self,
        name: &str,
        recall: &SceneRecall,
    ) -> Result<SceneReport, PatchbayError> {
        let scene = self.scene_by_name(name)?;
        let sections = planner::selected_sections(&scene, &recall.only)
            .map_err(|absent| invalid(format!("scene '{name}' holds no {absent} section")))?;
        tel::set(tel::SCENE_NAME, scene.name.clone());
        tel::set(tel::SCENE_DRY_RUN, recall.dry_run);
        tel::set(
            tel::SCENE_SECTIONS,
            sections
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(","),
        );

        let mut report = SceneReport {
            scene: scene.name.clone(),
            dry_run: recall.dry_run,
            sections: Vec::with_capacity(sections.len()),
        };
        for section in sections {
            let line = if report.failed().is_some() {
                not_run(section)
            } else {
                self.recall_section(&scene, section, recall)
                    .await
                    .report(section)
            };
            report.sections.push(line);
        }

        if let Some(failed) = report.failed() {
            tel::set(tel::SCENE_FAILED_SECTION, failed.section.as_str());
        }
        let count = |s| i64::try_from(report.count(s)).unwrap_or(i64::MAX);
        tel::set(tel::SCENE_PLANNED, count(SceneChangeStatus::Planned));
        tel::set(tel::SCENE_APPLIED, count(SceneChangeStatus::Applied));
        tel::set(
            tel::SCENE_SKIPPED_DISRUPTIVE,
            count(SceneChangeStatus::SkippedDisruptive),
        );
        Ok(report)
    }

    async fn recall_section(
        &self,
        scene: &RigScene,
        section: SceneSection,
        recall: &SceneRecall,
    ) -> Outcome {
        let empty = Vec::new();
        match section {
            SceneSection::Clock => match &scene.clock {
                Some(clock) => self.recall_clock(clock, recall.dry_run).await,
                None => Outcome::failed(&"no clock section"),
            },
            SceneSection::Devices => self.recall_devices(&scene.devices, recall).await,
            SceneSection::Buses => {
                self.recall_buses(scene.buses.as_ref().unwrap_or(&empty), recall.dry_run)
                    .await
            }
            SceneSection::Routes => {
                let routes = scene.routes.clone().unwrap_or_default();
                self.recall_routes(routes, recall.dry_run).await
            }
            SceneSection::Links => match &scene.links {
                Some(links) => self.recall_links(links, recall).await,
                None => Outcome::failed(&"no links section"),
            },
        }
    }

    async fn recall_clock(&self, clock: &SceneClock, dry_run: bool) -> Outcome {
        let live = self
            .blocking(|_| LiveClock {
                force_quantum: crate::server::clock::clock_info().force_quantum,
                defaults: crate::server::clock::clock_defaults(),
            })
            .await;
        let live = match live {
            Ok(live) => live,
            Err(e) => return Outcome::failed(&e),
        };
        let plan = planner::plan_clock(clock, live);
        let touches_defaults = plan
            .ops
            .iter()
            .any(|o| matches!(o.op, ClockOp::Defaults(_)));
        let mut out = run(plan, dry_run, |op| self.write_clock(op)).await;
        if touches_defaults {
            "clock defaults take effect on the next PipeWire restart".clone_into(&mut out.note);
        }
        out
    }

    async fn write_clock(&self, op: ClockOp) -> Result<(), PatchbayError> {
        self.blocking(move |_| match op {
            ClockOp::ForceQuantum(frames) => {
                crate::server::clock::force_quantum(frames);
                Ok(())
            }
            ClockOp::Defaults(d) => {
                crate::server::clock::set_clock_defaults(d).map_err(PatchbayError::Internal)
            }
        })
        .await?
    }

    /// Restore each device's snapshot in turn; stop at the first device
    /// that errors or has a failed write.
    async fn recall_devices(&self, devices: &[SceneDevice], recall: &SceneRecall) -> Outcome {
        let mut out = Outcome {
            plan: SectionPlan::default(),
            error: String::new(),
            note: String::new(),
        };
        for d in devices {
            let label = self
                .inner
                .devices
                .device_name(&d.device)
                .unwrap_or_else(|_| d.device.clone());
            let restored = self
                .inner
                .devices
                .restore(&d.snapshot, &[], recall.dry_run, recall.allow_disruptive)
                .await;
            let report = match restored {
                Ok((report, inverse)) => {
                    if !recall.dry_run && !inverse.is_empty() {
                        let lines = report
                            .items
                            .iter()
                            .filter(|i| i.status == crate::proto::DeviceRestoreStatus::Applied)
                            .map(|i| {
                                format!(
                                    "{} {}: {} → {}",
                                    report.device, i.path, i.current, i.target
                                )
                            })
                            .collect();
                        self.record_change(
                            super::changes::RPC_ORIGIN,
                            format!("scene device snapshot '{}'", d.snapshot),
                            lines,
                            inverse,
                        );
                    }
                    report
                }
                Err(e) => {
                    out.error = format!("{label} (snapshot '{}'): {e}", d.snapshot);
                    return out;
                }
            };
            out.plan.unchanged = out.plan.unchanged.saturating_add(report.unchanged);
            out.plan
                .changes
                .extend(planner::device_changes(&label, &report));
            if out
                .plan
                .changes
                .iter()
                .any(|c| c.status == SceneChangeStatus::Failed)
            {
                return out;
            }
        }
        out
    }

    async fn recall_buses(&self, buses: &[SceneBus], dry_run: bool) -> Outcome {
        let plan = planner::plan_buses(&self.inner.presets.input_buses(), buses);
        let wrote = !dry_run && !plan.ops.is_empty();
        let out = run(plan, dry_run, |bus| {
            self.bus_op(move |ctx| crate::server::input_buses::restore(ctx, &bus).map(drop))
        })
        .await;
        if wrote {
            self.reapply_routes().await;
        }
        out
    }

    async fn recall_routes(&self, routes: Vec<crate::proto::NamedRoute>, dry_run: bool) -> Outcome {
        let plan = planner::plan_routes(&self.inner.presets.routes(), &routes);
        let wrote = !dry_run && !plan.ops.is_empty();
        let out = run(plan, dry_run, |route| {
            self.blocking(move |this| this.inner.presets.set_route(route))
        })
        .await;
        if wrote {
            self.reapply_routes().await;
        }
        out
    }

    /// Re-resolve every enabled route (and bus binding) now, as a route
    /// edit does. Idempotent; only ever creates links.
    async fn reapply_routes(&self) {
        // A failed join only means this pass didn't run; the next graph
        // settle applies routes anyway.
        let _ = self
            .blocking(|this| {
                apply_named_routes(
                    &this.inner.store,
                    &this.inner.presets,
                    &this.inner.naming,
                    &this.inner.engine,
                )
            })
            .await;
    }

    async fn recall_links(&self, links: &SceneLinks, recall: &SceneRecall) -> Outcome {
        let wanted = if links.preset.is_empty() {
            links.links.clone()
        } else {
            match self.inner.presets.preset(&links.preset) {
                Some(p) => p.links,
                None => {
                    return Outcome::failed(&format!(
                        "routing preset '{}' not found",
                        links.preset
                    ));
                }
            }
        };
        // Plan against one consistent view of the graph: removal must not
        // race a half-applied create.
        let plan = {
            let store = self.inner.store.read();
            planner::plan_links(
                &store,
                &wanted,
                Extras::new(links.exclusive, recall.allow_disruptive),
            )
        };
        let engine = &self.inner.engine;
        run(plan, recall.dry_run, |cmd| {
            std::future::ready(engine.send(cmd).map_err(PatchbayError::EngineUnavailable))
        })
        .await
    }
}
