//! The Universal Audio Apollo family: how the hub finds and connects an
//! Apollo.
//!
//! `kind = "uaudio-apollo"`; two default devices, `apollo` and
//! `apollo-2`, auto-discovered (a rig of one Apollo leaves `apollo-2`
//! *not found*, as a rig without a TF leaves `tf1`).
//!
//! An engine can serve several units (UA's own, for a multi-unit rig),
//! and open-apollo runs one engine per unit; either way a config entry is
//! one unit. Which one:
//!
//! - `serial` set: the unit it names (serial, hardware id, device name
//!   or model, case-insensitive);
//! - else the unit this entry had last time (in this process), so an
//!   open-apollo daemon that moved port after a driver reload is
//!   followed;
//! - else the first unit no other entry holds right now.
//!
//! `addr` (`host` or `host:port`, default port 4710) pins the engine;
//! without it the family probes the address cached for the entry, this
//! machine's engine ports and Bonjour (see [`crate::discovery`]).

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use patchbay::family::{Adapter, ConnectCtx, ConnectError, ConnectFuture, DeviceFamily};
use patchbay::proto::{DeviceConfig, FamilyInfo};

use crate::discovery::{Found, probe_all};
use crate::{ApolloAdapter, ApolloOptions, ENGINE_PORT};

pub use crate::KIND;

/// How long a probe of one engine may take.
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// How long Bonjour is browsed.
const BROWSE_FOR: Duration = Duration::from_secs(2);

/// Where the family looks for engines when the config pins none.
///
/// The real one is this machine's engine ports and Bonjour
/// ([`crate::discovery::candidates`]); a test hands the family its fakes,
/// so no test reaches a real engine.
pub trait EndpointSource: Send + Sync {
    /// Addresses to probe, best first.
    fn endpoints(&self) -> Pin<Box<dyn Future<Output = Vec<SocketAddr>> + Send + '_>>;
}

/// This machine's engine ports, then Bonjour. Nothing under
/// `PATCHBAY_LAN=off`.
#[derive(Debug, Clone, Copy, Default)]
pub struct EngineEndpoints;

impl EndpointSource for EngineEndpoints {
    fn endpoints(&self) -> Pin<Box<dyn Future<Output = Vec<SocketAddr>> + Send + '_>> {
        Box::pin(crate::discovery::candidates(BROWSE_FOR))
    }
}

/// Universal Audio Apollo interfaces.
#[derive(Clone)]
pub struct ApolloFamily {
    endpoints: Arc<dyn EndpointSource>,
    claims: Arc<Claims>,
}

impl Default for ApolloFamily {
    /// The family on the real endpoints.
    fn default() -> Self {
        Self::with_endpoints(Arc::new(EngineEndpoints))
    }
}

impl ApolloFamily {
    /// The family looking for engines at `source`, with claims of its own
    /// (a test's family doesn't share units with another's).
    #[must_use]
    pub fn with_endpoints(source: Arc<dyn EndpointSource>) -> Self {
        Self {
            endpoints: source,
            claims: Arc::new(Claims::default()),
        }
    }
}

/// Which entry holds which unit, and which unit each entry had last.
#[derive(Default)]
struct Claims {
    /// entry name → (unit key, the adapter's liveness).
    held: Mutex<HashMap<String, (String, Weak<()>)>>,
    /// entry name → the unit key it had last.
    sticky: Mutex<HashMap<String, String>>,
}

/// One process-wide set of claims for the registered family.
static SHARED: LazyLock<Arc<Claims>> = LazyLock::new(|| Arc::new(Claims::default()));

impl Claims {
    fn claim(&self, entry: &str, key: &str, alive: Weak<()>) {
        self.held
            .lock()
            .insert(entry.to_owned(), (key.to_owned(), alive));
        self.sticky.lock().insert(entry.to_owned(), key.to_owned());
    }

    fn last(&self, entry: &str) -> Option<String> {
        self.sticky.lock().get(entry).cloned()
    }

    /// Pick a unit for `entry` among `candidates` (unit keys, in preference
    /// order) and mark it held, in one step: entries connecting at the same
    /// time must not both pick the same free unit. The unit it had last
    /// wins if it is still free. The returned token holds the reservation
    /// until the real claim replaces it; dropping it frees the unit.
    fn reserve(&self, entry: &str, candidates: &[String]) -> Option<(String, Arc<()>)> {
        let mut held = self.held.lock();
        let free = |key: &String| {
            !held
                .iter()
                .any(|(e, (k, alive))| e != entry && k == key && alive.upgrade().is_some())
        };
        let last = self.sticky.lock().get(entry).cloned();
        let key = last
            .filter(|l| candidates.contains(l) && free(l))
            .or_else(|| candidates.iter().find(|k| free(k)).cloned())?;
        let token = Arc::new(());
        held.insert(entry.to_owned(), (key.clone(), Arc::downgrade(&token)));
        Some((key, token))
    }
}

impl DeviceFamily for ApolloFamily {
    fn kind(&self) -> &'static str {
        KIND
    }

    fn info(&self) -> FamilyInfo {
        FamilyInfo::linked(KIND, "Universal Audio Apollo", &[], true)
    }

    fn defaults(&self) -> Vec<DeviceConfig> {
        vec![
            DeviceConfig::new("apollo", KIND),
            DeviceConfig::new("apollo-2", KIND),
        ]
    }

    fn connect(&self, config: DeviceConfig, ctx: ConnectCtx) -> ConnectFuture {
        let family = self.clone();
        Box::pin(async move { family.connect_entry(config, ctx).await })
    }

    fn port_namer(&self) -> Option<std::sync::Arc<dyn patchbay::naming::PortNamer>> {
        Some(std::sync::Arc::new(crate::ApolloNamer))
    }

    /// The matrix's DAW and Dante groups. The console's own monitor mix
    /// (input strips into the monitor outputs) is not a crosspoint and is
    /// not here.
    fn topology(&self, _view: &patchbay::proto::DeviceView) -> patchbay::topology::DeviceTopology {
        patchbay::topology::DeviceTopology {
            dante_rx: vec!["IN.Dante".to_owned()],
            dante_tx: vec!["OUT.Dante".to_owned()],
            capture: vec![crate::apollo::routes::DAW_IN.to_owned()],
            playback: vec![crate::apollo::routes::DAW_OUT.to_owned()],
            ..patchbay::topology::DeviceTopology::default()
        }
    }
}

/// `host` / `host:port` (default port 4710).
async fn resolve(raw: &str) -> Result<SocketAddr, ConnectError> {
    let with_port = if raw
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
    {
        raw.to_owned()
    } else {
        format!("{raw}:{ENGINE_PORT}")
    };
    tokio::net::lookup_host(&with_port)
        .await
        .map_err(|e| ConnectError::Failed(format!("addr '{raw}': {e}")))?
        .next()
        .ok_or_else(|| ConnectError::Failed(format!("addr '{raw}' did not resolve")))
}

impl ApolloFamily {
    /// The process-wide family: claims shared by every engine this
    /// process starts.
    #[must_use]
    pub fn shared() -> Self {
        Self {
            endpoints: Arc::new(EngineEndpoints),
            claims: Arc::clone(&SHARED),
        }
    }

    fn choose<'a>(
        &self,
        cfg: &DeviceConfig,
        found: &'a [Found],
    ) -> Result<(&'a Found, Option<Arc<()>>), ConnectError> {
        let online: Vec<&Found> = found.iter().filter(|f| f.unit.online).collect();
        if online.is_empty() {
            let offline: Vec<String> = found.iter().map(|f| f.unit.name.clone()).collect();
            return Err(ConnectError::NotFound(if offline.is_empty() {
                "no UA Mixer Engine answered".to_owned()
            } else {
                format!(
                    "the engine knows only offline units: {}",
                    offline.join(", ")
                )
            }));
        }
        if !cfg.serial.is_empty() {
            return online
                .into_iter()
                .find(|f| f.unit.matches(&cfg.serial))
                .map(|f| (f, None))
                .ok_or_else(|| {
                    ConnectError::NotFound(format!("no online Apollo matches '{}'", cfg.serial))
                });
        }
        let keys: Vec<String> = online.iter().map(|f| f.unit.unit_key()).collect();
        let (key, token) = self.claims.reserve(&cfg.name, &keys).ok_or_else(|| {
            ConnectError::NotFound("every Apollo found is held by another device entry".to_owned())
        })?;
        let f = online
            .into_iter()
            .find(|f| f.unit.unit_key() == key)
            .expect("reserved key comes from the online units");
        Ok((f, Some(token)))
    }

    async fn connect_entry(
        &self,
        cfg: DeviceConfig,
        ctx: ConnectCtx,
    ) -> Result<Adapter, ConnectError> {
        let raw = cfg.addr.trim();
        let pinned = if raw.is_empty() {
            None
        } else {
            Some(resolve(raw).await?)
        };
        let mut addrs = Vec::new();
        if let Some(a) = pinned {
            addrs.push(a);
        } else {
            if let Some(a) = ctx.cache().get(&cfg.name).and_then(|c| c.parse().ok()) {
                addrs.push(a);
            }
            for a in self.endpoints.endpoints().await {
                if !addrs.contains(&a) {
                    addrs.push(a);
                }
            }
        }
        let found = probe_all(&addrs, PROBE_TIMEOUT).await;
        if found.is_empty() && pinned.is_some() {
            return Err(ConnectError::Failed(format!(
                "no UA Mixer Engine answered at {raw}"
            )));
        }
        // `_reservation` keeps the unit held while the adapter connects.
        let (chosen, _reservation) = self.choose(&cfg, &found)?;
        let fallback = if cfg.serial.is_empty() {
            cfg.name.clone()
        } else {
            cfg.serial.clone()
        };
        let adapter = ApolloAdapter::connect_with(
            chosen.addr,
            ApolloOptions {
                device_index: chosen.unit.index,
                fallback_id: fallback,
                ..ApolloOptions::default()
            },
        )
        .await
        .map_err(|e| ConnectError::Failed(format!("{}: {e}", chosen.addr)))?;
        self.claims
            .claim(&cfg.name, &chosen.unit.unit_key(), adapter.liveness());
        if pinned.is_none() {
            ctx.cache().remember(&cfg.name, &chosen.addr.to_string());
        }
        tracing::info!(
            entry = %cfg.name,
            addr = %chosen.addr,
            unit = chosen.unit.index,
            name = %chosen.unit.name,
            "apollo: connected"
        );
        let adapter: Adapter = Arc::new(adapter);
        Ok(adapter)
    }
}
