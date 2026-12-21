//! The backend's skin over the rig views: gather what the clock report,
//! the prune plan and the recovery supervisor need (device params, shell
//! reads, the clock, the time), hand it to their honest cores
//! ([`clock_view`], [`dante_prune`], [`recovery`]) and run what they
//! decide.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::PatchbayBackend;
use crate::proto::{
    ClockReport, DanteDevice, DantePruneFilter, DantePrunePlan, DeviceClock, DeviceLinkState,
    DeviceSummary, PatchbayError, RecoveryConfig, RecoveryStatus,
};
use crate::server::{clock, clock_view, dante_prune, recovery};

/// How long one device's params may take in a clock report.
const PARAMS_TIMEOUT: Duration = Duration::from_secs(5);
/// Every this many supervisor looks, sample the locks too.
const LOCK_SAMPLE_TICKS: u64 = 6;

/// Unix seconds now (0 before 1970, which never happens).
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn joined(e: &tokio::task::JoinError) -> PatchbayError {
    PatchbayError::Internal(e.to_string())
}

impl PatchbayBackend {
    pub(super) async fn rig_clock_report(&self) -> Result<ClockReport, PatchbayError> {
        let mut devices = self.device_clocks().await;
        let (graph, dump) = tokio::task::spawn_blocking(|| (clock::clock_info(), clock::pw_dump()))
            .await
            .map_err(|e| joined(&e))?;
        self.inner.locks.lock().observe(&mut devices, now_unix());
        Ok(clock_view::report(
            graph,
            devices,
            clock_view::alsa_nodes(&dump),
        ))
    }

    /// Every online device's clocks, read from its live mirror.
    async fn device_clocks(&self) -> Vec<DeviceClock> {
        let online: Vec<DeviceSummary> = self
            .inner
            .devices
            .list()
            .into_iter()
            .filter(|d| d.state == DeviceLinkState::Online && d.kind != "system-audio")
            .collect();
        let reads = online.iter().map(|d| async move {
            let params =
                tokio::time::timeout(PARAMS_TIMEOUT, self.inner.devices.params(&d.name, ""))
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default();
            clock_view::device_clocks(d, &params)
        });
        futures_util::future::join_all(reads)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    pub(super) async fn rig_dante_prune_plan(
        &self,
        filter: DantePruneFilter,
    ) -> Result<DantePrunePlan, PatchbayError> {
        let devices: Vec<DanteDevice> = self.inner.dante.network().await?;
        let local = tokio::task::spawn_blocking(local_inferno)
            .await
            .map_err(|e| joined(&e))?;
        Ok(dante_prune::plan(&devices, &filter, local.as_deref()))
    }

    pub(super) fn rig_recovery_status(&self) -> RecoveryStatus {
        self.inner
            .recovery
            .lock()
            .status(&self.inner.presets.recovery(), now_unix())
    }

    pub(super) async fn rig_set_recovery(
        &self,
        config: RecoveryConfig,
    ) -> Result<RecoveryStatus, PatchbayError> {
        self.blocking(move |this| this.inner.presets.set_recovery(config))
            .await?;
        Ok(self.rig_recovery_status())
    }

    /// Run the recovery supervisor in this engine: every few seconds look
    /// at the device families and restart the user unit behind one that
    /// went offline (see [`recovery`]). Call it once, from the engine that
    /// serves the rig, never from a CLI's private engine or a test.
    /// `PATCHBAY_RECOVERY=off` keeps it from starting.
    pub fn start_recovery(&self) {
        if !cfg!(target_os = "linux")
            || std::env::var("PATCHBAY_RECOVERY").is_ok_and(|v| v.eq_ignore_ascii_case("off"))
            || crate::server::devices::devices_disabled_by_env()
        {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!("patchbay recovery: no async runtime, supervisor not started");
            return;
        };
        self.inner.recovery.lock().set_running();
        let this = self.clone();
        runtime.spawn(async move {
            tokio::time::sleep(Duration::from_secs(recovery::STARTUP_DELAY_SECS)).await;
            let mut tick = 0u64;
            loop {
                this.recovery_tick().await;
                tick = tick.wrapping_add(1);
                if tick.is_multiple_of(LOCK_SAMPLE_TICKS) {
                    // Feeds the lock history; the report itself is not needed.
                    drop(this.rig_clock_report().await);
                }
                tokio::time::sleep(Duration::from_secs(recovery::TICK_SECS)).await;
            }
        });
    }

    /// One look: sense, decide, run the restarts, record them.
    async fn recovery_tick(&self) {
        let config = self.inner.presets.recovery();
        let devices = self.inner.devices.list();
        let Ok(host) = tokio::task::spawn_blocking(recovery::sense_host).await else {
            return;
        };
        let restarts = self
            .inner
            .recovery
            .lock()
            .observe(&config, &devices, &host, now_unix());
        for restart in restarts {
            let unit = restart.unit;
            let result = tokio::task::spawn_blocking(move || {
                crate::server::units::action(unit, crate::proto::ServiceAction::Restart)
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
            tracing::warn!(
                family = restart.family,
                unit,
                problem = %restart.problem,
                ok = result.is_ok(),
                error = result.as_ref().err().map(String::as_str),
                "patchbay recovery: restarted a managed unit"
            );
            self.inner
                .recovery
                .lock()
                .finish(&restart, result, now_unix());
        }
    }
}

/// This host's Inferno device name while the Dante stack runs. Blocking.
fn local_inferno() -> Option<String> {
    crate::server::dante::status()
        .active
        .then(crate::server::net::short_hostname)
        .flatten()
}
