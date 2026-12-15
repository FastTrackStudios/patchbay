//! Tray mode (`fts-patchbay --tray`, Linux): a `StatusNotifierItem` that
//! sits in the panel for the whole session, with the window opened from
//! it.
//!
//! - The process only ever **joins** the engine (`EngineOptions::join_only`):
//!   the engine is the `patchbay` user service's. While it is down the
//!   item says "Engine offline" and keeps trying; it never starts a second
//!   engine.
//! - The window starts hidden and is drawn only once it is first opened;
//!   closing it hides it, and the tray stays.
//! - One tray per session ([`instance`]): a later `fts-patchbay` opens the
//!   running tray's window instead of a second app.
//! - Quit ends the tray and its window, never the engine.
//!
//! Why not Architect's `architect-presence`: its Linux tray drives a
//! `dioxus-native` (winit) window through the workspace launcher's
//! `MainWindow`, and this window is dioxus-desktop (tao + WebKitGTK); it
//! also needs an Architect repin from v0.12.6 to v0.15. The item here is
//! `ksni` (zbus underneath, the same bus crate presence uses) behind this
//! one module.

pub mod instance;
mod item;
pub mod status;

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use patchbay::proto::ServiceAction;
use tokio::sync::{Notify, mpsc};

use status::{Engine, Health, HealthGate, Status, Unit};

/// What the tray (or a later launch) asks of the window's thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiAsk {
    /// Open or raise the window.
    Show,
}

/// The window's end of [`UiAsk`]s: sent from the tray's and the instance
/// socket's threads, heard by the window ([`take_ui_asks`]).
static UI: OnceLock<(
    mpsc::UnboundedSender<UiAsk>,
    Mutex<Option<mpsc::UnboundedReceiver<UiAsk>>>,
)> = OnceLock::new();

fn ui() -> &'static (
    mpsc::UnboundedSender<UiAsk>,
    Mutex<Option<mpsc::UnboundedReceiver<UiAsk>>>,
) {
    UI.get_or_init(|| {
        let (tx, rx) = mpsc::unbounded_channel();
        (tx, Mutex::new(Some(rx)))
    })
}

/// Asks the window for something; asks made before it is up wait for it.
pub fn ask_ui(ask: UiAsk) {
    let _ = ui().0.send(ask);
}

/// The window's asks, once.
pub fn take_ui_asks() -> Option<mpsc::UnboundedReceiver<UiAsk>> {
    ui().1.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// How often the engine's clock, devices and units are read.
const POLL: Duration = Duration::from_secs(5);
/// How often the full health check (with its Dante network scan) runs.
const HEALTH_EVERY: Duration = Duration::from_secs(60);
/// How soon a failing health check is checked again before it is shown.
const CONFIRM: Duration = Duration::from_secs(10);

/// Starts the tray item and its poller on the engine runtime. Returns
/// once the item is on the bus (or failed to be).
///
/// # Errors
/// The engine runtime could not be made, or the item could not be served
/// (no session bus).
pub fn start() -> Result<(), String> {
    let runtime = patchbay::server::runtime().map_err(|e| e.to_string())?;
    let refresh = Arc::new(Notify::new());
    let tray = item::PatchbayTray::new(runtime.handle().clone(), Arc::clone(&refresh));
    let handle = runtime.block_on(item::spawn(tray))?;
    runtime.spawn(poll_forever(handle, refresh));
    Ok(())
}

/// Reads the engine every [`POLL`] (or when a menu pick asks for it) and
/// hands what it read to the item.
async fn poll_forever(handle: ksni::Handle<item::PatchbayTray>, refresh: Arc<Notify>) {
    let mut gate = HealthGate::default();
    let mut next_health = tokio::time::Instant::now();
    loop {
        let health_due = tokio::time::Instant::now() >= next_health;
        let (mut status, checked) = read(health_due).await;
        if status.engine == Engine::Online {
            if let Some(health) = checked {
                let soon = gate.heard(health);
                next_health =
                    tokio::time::Instant::now() + if soon { CONFIRM } else { HEALTH_EVERY };
            }
        } else {
            // Offline: check health again as soon as it is back.
            gate.reset();
            next_health = tokio::time::Instant::now();
        }
        status.health = gate.shown();
        if handle.update(|t| t.set_status(status)).await.is_none() {
            tracing::warn!("patchbay tray: the item is gone; stopping the poller");
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(POLL) => {}
            () = refresh.notified() => {}
        }
    }
}

/// One reading of the engine (its `health` left for the caller), and the
/// health check's result when `health_due`.
async fn read(health_due: bool) -> (Status, Option<Health>) {
    let engine = match patchbay::home::engine().await {
        Ok(engine) => engine,
        Err(why) => {
            let status = Status {
                engine: Engine::Offline(why),
                ..Status::default()
            };
            return (status, None);
        }
    };
    let c = engine.client();
    let (clock, devices, services) = futures_util::join!(c.clock(), c.list_devices(), c.services());
    let clock = match clock {
        Ok(clock) => clock,
        Err(e) => {
            // The link broke (the service restarted): join again next time.
            engine.mark_lost();
            let status = Status {
                engine: Engine::Offline(format!("the engine stopped answering: {e}")),
                ..Status::default()
            };
            return (status, None);
        }
    };
    let checked = if health_due {
        match patchbay::report::collect_health(c).await {
            Ok(report) => {
                for finding in report.issues.iter().filter(|i| i.severity == "error") {
                    tracing::warn!(
                        code = %finding.code,
                        target = %finding.target,
                        detail = %finding.detail,
                        "patchbay tray: health finding"
                    );
                }
                Some(Health::of(&report))
            }
            Err(e) => {
                tracing::warn!(error = %e, "patchbay tray: health check failed");
                None
            }
        }
    } else {
        None
    };
    let status = Status {
        engine: Engine::Online,
        clock: Some(clock),
        devices: devices.ok().map(|d| status::devices_online(&d)),
        health: None,
        units: services
            .map(|s| {
                s.into_iter()
                    .filter(|s| s.present)
                    .map(|s| Unit {
                        unit: s.unit,
                        label: s.label,
                    })
                    .collect()
            })
            .unwrap_or_default(),
    };
    (status, checked)
}

/// Forces the graph quantum (`0` = automatic) on the engine.
async fn set_quantum(frames: u32) {
    match patchbay::home::engine().await {
        Ok(engine) => {
            if let Err(e) = engine.client().force_quantum(frames).await {
                tracing::warn!(frames, error = %e, "patchbay tray: setting the quantum failed");
            } else {
                tracing::info!(frames, "patchbay tray: quantum set");
            }
        }
        Err(e) => tracing::warn!(error = %e, "patchbay tray: no engine to set the quantum on"),
    }
}

/// Restarts one managed unit through the engine (its whitelist decides).
async fn restart(unit: String) {
    match patchbay::home::engine().await {
        Ok(engine) => {
            match engine
                .client()
                .service_action(unit.clone(), ServiceAction::Restart)
                .await
            {
                Ok(()) => tracing::info!(%unit, "patchbay tray: restarted"),
                Err(e) => tracing::warn!(%unit, error = %e, "patchbay tray: restart failed"),
            }
        }
        Err(e) => tracing::warn!(error = %e, "patchbay tray: no engine to restart through"),
    }
}

#[cfg(test)]
mod tests {
    use patchbay::server::{Engine, EngineError, EngineOptions};

    /// A join-only start on a port nobody serves is Offline, and starts
    /// nothing: the port stays free.
    #[test]
    fn join_only_never_starts_an_engine() {
        // Free loopback port, released before the start.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .unwrap_or(0);
        assert_ne!(port, 0);
        let addr = format!("127.0.0.1:{port}");
        let mut opts = EngineOptions::new(addr.clone());
        opts.join_only = true;
        opts.discover_peers = false;
        let started = Engine::start_or_attach_blocking(opts);
        assert!(
            matches!(started, Err(EngineError::Offline { .. })),
            "{:?}",
            started.err()
        );
        // Nothing took the port.
        assert!(std::net::TcpListener::bind(&addr).is_ok());
    }
}
