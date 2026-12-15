//! Finding UA Mixer Engines and the Apollos they serve.
//!
//! Two ways to look, both refused under `PATCHBAY_LAN=off`:
//!
//! - **Bonjour.** Engines advertise `_uamixer._tcp` (UA's own engine,
//!   with the computer's name and port 4710; open-apollo's daemon the
//!   same, when its `zeroconf` dependency is present).
//! - **This machine's engine ports.** open-apollo runs one daemon per
//!   Apollo on loopback, 4710, 4810, … ([`crate::PORT_STRIDE`]); UA's
//!   engine listens on 4710. Loopback is not the LAN, but these daemons
//!   drive real hardware, so a test process (LAN off) leaves them alone
//!   too.
//!
//! A probe connects and reads only: the root's `SerialNumber`/`Version`,
//! `/devices`, and each `/devices/<n>` (its own properties, not the
//! subtree).

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use crate::apollo::unit::Unit;
use crate::client::{Client, ClientOptions, ENGINE_PORT, PORT_STRIDE};
use crate::error::{ApolloError, Result};

/// The Bonjour service UA Mixer Engines advertise.
pub const SERVICE_TYPE: &str = "_uamixer._tcp.local.";

/// How many loopback engine ports [`local_endpoints`] tries (4710 …
/// 5010).
pub const LOCAL_UNITS: u16 = 4;

/// One unit found on an engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The engine's address.
    pub addr: SocketAddr,
    /// The unit.
    pub unit: Unit,
}

/// This machine's engine ports: `127.0.0.1:4710`, `:4810`, … (`count`
/// of them).
#[must_use]
pub fn local_endpoints(count: u16) -> Vec<SocketAddr> {
    (0..count)
        .filter_map(|k| {
            k.checked_mul(PORT_STRIDE)
                .and_then(|off| ENGINE_PORT.checked_add(off))
        })
        .map(|port| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port))
        .collect()
}

/// Browse Bonjour for `_uamixer._tcp` for `timeout`; every IPv4 address
/// resolved, with its port.
///
/// # Errors
/// [`ApolloError::NotFound`] with [`patchbay::lan::OFF`] under
/// `PATCHBAY_LAN=off`; [`ApolloError::Protocol`] when mDNS can't start.
pub async fn browse(timeout: Duration) -> Result<Vec<SocketAddr>> {
    if !patchbay::lan::enabled() {
        return Err(ApolloError::NotFound(patchbay::lan::OFF.to_owned()));
    }
    tokio::task::spawn_blocking(move || {
        let daemon = mdns_sd::ServiceDaemon::new()
            .map_err(|e| ApolloError::Protocol(format!("mDNS: {e}")))?;
        let rx = daemon
            .browse(SERVICE_TYPE)
            .map_err(|e| ApolloError::Protocol(format!("mDNS browse: {e}")))?;
        let started = std::time::Instant::now();
        let mut found = Vec::new();
        while let Some(left) = timeout.checked_sub(started.elapsed()) {
            match rx.recv_timeout(left) {
                Ok(mdns_sd::ServiceEvent::ServiceResolved(info)) => {
                    let port = info.get_port();
                    for ip in info.get_addresses_v4() {
                        let addr = SocketAddr::new(IpAddr::V4(*ip), port);
                        if !found.contains(&addr) {
                            found.push(addr);
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        let _ = daemon.shutdown();
        Ok(found)
    })
    .await
    .map_err(|e| ApolloError::Protocol(format!("mDNS browse task: {e}")))?
}

/// The units an engine serves, read only.
///
/// # Errors
/// Connect or read failures.
pub async fn probe(addr: SocketAddr, timeout: Duration) -> Result<Vec<Unit>> {
    let client = Client::connect_with(
        addr,
        ClientOptions {
            connect_timeout: timeout,
            request_timeout: timeout,
        },
    )
    .await?;
    let (root, devices) = tokio::join!(client.get_node("/"), client.get_node("/devices"));
    let (root, devices) = (root?, devices?);
    let indices: Vec<u32> = devices
        .keys()
        .filter_map(|k| k.parse::<u32>().ok())
        .collect();
    let mut units = Vec::with_capacity(indices.len());
    for i in &indices {
        let device = client.get_node(&format!("/devices/{i}")).await?;
        units.push(Unit::read(&root, *i, &device, indices.len()));
    }
    Ok(units)
}

/// Probe every address concurrently; the units found, in address order
/// then unit order. A unit seen at two addresses (an engine on loopback
/// and on its Bonjour address) is kept at the first.
pub async fn probe_all(addrs: &[SocketAddr], timeout: Duration) -> Vec<Found> {
    let mut set = tokio::task::JoinSet::new();
    for (i, addr) in addrs.iter().enumerate() {
        let addr = *addr;
        set.spawn(async move { (i, addr, probe(addr, timeout).await) });
    }
    let mut results = Vec::new();
    while let Some(joined) = set.join_next().await {
        if let Ok(r) = joined {
            results.push(r);
        }
    }
    results.sort_by_key(|(i, _, _)| *i);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (_, addr, r) in results {
        match r {
            Ok(units) => {
                for unit in units {
                    // Same unit, same engine port, another address.
                    let key = (unit.unit_key(), addr.port(), unit.index);
                    if seen.insert(key) {
                        out.push(Found { addr, unit });
                    }
                }
            }
            Err(e) => tracing::debug!(%addr, error = %e, "apollo: no engine here"),
        }
    }
    out
}

/// Look everywhere: this machine's engine ports, then Bonjour for
/// `browse_for`. Nothing under `PATCHBAY_LAN=off`.
pub async fn discover(browse_for: Duration, probe_timeout: Duration) -> Vec<Found> {
    probe_all(&candidates(browse_for).await, probe_timeout).await
}

/// The addresses [`discover`] probes: [`local_endpoints`] then what
/// Bonjour resolved. Empty under `PATCHBAY_LAN=off`.
pub async fn candidates(browse_for: Duration) -> Vec<SocketAddr> {
    if !patchbay::lan::enabled() {
        return Vec::new();
    }
    let mut addrs = local_endpoints(LOCAL_UNITS);
    match browse(browse_for).await {
        Ok(found) => {
            for a in found {
                if !addrs.contains(&a) {
                    addrs.push(a);
                }
            }
        }
        Err(e) => tracing::debug!(error = %e, "apollo: Bonjour browse failed"),
    }
    addrs
}
