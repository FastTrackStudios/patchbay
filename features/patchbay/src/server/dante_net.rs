//! Dante network control for the `dante_*` RPCs (the routing grid):
//! discovery, channel/subscription reads and subscription edits all go
//! through `patchbay-dante` (inferno-net) — the same code the `dante`
//! device adapter uses. This module only converts to the proto types
//! and remembers device endpoints between calls.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use crate::dante::{DanteControl, DanteDeviceState, Endpoint, InfernoControl};
use crate::proto::{DanteChannel, DanteDevice, DanteSubscription, PatchbayError};
use parking_lot::Mutex;

/// Device-name → ARC endpoint, remembered from the last discovery so
/// subscribe/unsubscribe don't need a fresh mDNS browse.
#[derive(Default)]
pub(crate) struct DanteEndpoints {
    control: InfernoControl,
    map: Mutex<HashMap<String, Endpoint>>,
    /// The last scan and when it ended.
    scanned: Mutex<Option<(Instant, Vec<DanteDevice>)>>,
    /// Someone is already refreshing an aged scan in the background.
    pub refreshing: AtomicBool,
}

/// How old a scan may get before a reader that didn't wait for one asks
/// for the next.
const SCAN_AGES: Duration = Duration::from_secs(30);

/// The last scan, for a reader that can't wait seconds for a new one.
pub(crate) struct LastScan {
    pub devices: Vec<DanteDevice>,
    pub aged: bool,
}

fn internal(e: &crate::dante::DanteError) -> PatchbayError {
    PatchbayError::Internal(e.to_string())
}

/// Proto view of one scanned device.
fn to_proto(d: DanteDeviceState) -> DanteDevice {
    let subscriptions =
        d.rx.iter()
            .filter(|c| c.tx_channel.is_some() || c.tx_device.is_some())
            .map(|c| DanteSubscription {
                rx_channel: u32::from(c.number),
                tx_channel: c.tx_channel.clone().unwrap_or_default(),
                tx_device: c.tx_device.clone().unwrap_or_default(),
                status: u32::from(c.status),
            })
            .collect();
    DanteDevice {
        ip: d.endpoint.addr.ip().to_string(),
        arc_port: d.endpoint.addr.port(),
        name: d.endpoint.name,
        tx: d
            .tx
            .into_iter()
            .map(|c| DanteChannel {
                number: u32::from(c.number),
                name: c.name,
            })
            .collect(),
        rx: d
            .rx
            .into_iter()
            .map(|c| DanteChannel {
                number: u32::from(c.number),
                name: c.name,
            })
            .collect(),
        subscriptions,
        unreachable: !d.reachable,
    }
}

impl DanteEndpoints {
    fn endpoint(&self, device: &str) -> Result<Endpoint, PatchbayError> {
        self.map
            .lock()
            .get(device)
            .cloned()
            .ok_or_else(|| PatchbayError::not_found("dante device (refresh the grid)", &device))
    }

    /// Discover devices and fetch channels + subscriptions from each.
    /// Devices that answer mDNS but not ARC come back `unreachable`
    /// (still visible in the grid, greyed).
    pub async fn network(&self) -> Result<Vec<DanteDevice>, PatchbayError> {
        // A phone's engine is a controller's address book: it reaches a
        // Dante network through the engine of a machine on it, never
        // scans one itself (`devices::registry::builtin`).
        if cfg!(target_os = "ios") {
            return Ok(Vec::new());
        }
        let found = crate::dante::scan(&self.control, crate::dante::DISCOVER_TIMEOUT)
            .await
            .map_err(|e| internal(&e))?;
        {
            let mut map = self.map.lock();
            for d in &found {
                map.insert(d.endpoint.name.clone(), d.endpoint.clone());
            }
        }
        let devices: Vec<DanteDevice> = found.into_iter().map(to_proto).collect();
        *self.scanned.lock() = Some((Instant::now(), devices.clone()));
        Ok(devices)
    }

    /// What the last [`Self::network`] found, if there was one.
    pub fn last(&self) -> Option<LastScan> {
        let (at, devices) = self.scanned.lock().clone()?;
        Some(LastScan {
            devices,
            aged: at.elapsed() > SCAN_AGES,
        })
    }

    pub async fn subscribe(
        &self,
        rx_device: &str,
        rx_channel: u32,
        tx_device: &str,
        tx_channel: &str,
    ) -> Result<(), PatchbayError> {
        // ARC channel numbers are u16 on the wire. Refuse an
        // out-of-range channel rather than silently wrapping it onto a
        // DIFFERENT channel of the same device.
        let channel = u16::try_from(rx_channel).map_err(|_| {
            PatchbayError::Internal(format!("rx channel {rx_channel} out of range (1–65535)"))
        })?;
        let ep = self.endpoint(rx_device)?;
        self.control
            .subscribe(&ep, channel, tx_channel, tx_device)
            .await
            .map_err(|e| internal(&e))
    }

    pub async fn unsubscribe(&self, rx_device: &str, rx_channel: u32) -> Result<(), PatchbayError> {
        let channel = u16::try_from(rx_channel).map_err(|_| {
            PatchbayError::Internal(format!("rx channel {rx_channel} out of range (1–65535)"))
        })?;
        let ep = self.endpoint(rx_device)?;
        self.control
            .unsubscribe(&ep, channel)
            .await
            .map_err(|e| internal(&e))
    }

    /// Clear `channels` on `rx_device` in batched ARC requests, then read
    /// it back. **Writes to the Dante network.** The device must be one the
    /// last scan found.
    pub async fn remove_subscriptions(
        &self,
        rx_device: &str,
        channels: &[u32],
    ) -> Result<crate::proto::DanteRemoveReport, PatchbayError> {
        let channels = crate::server::dante_prune::arc_channels(channels)?;
        let ep = self.endpoint(rx_device)?;
        crate::server::dante_prune::remove(&self.control, &ep, &channels).await
    }
}
