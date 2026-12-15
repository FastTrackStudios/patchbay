//! Read-only: every unit of the engines given (default `127.0.0.1:4710`
//! and `:4810`) as patchbay's `DeviceSnapshot`, JSON on stdout. With
//! `--raw`, the engine's own tree (`get /?recursive=1`) instead.
//!
//! ```bash
//! cargo run -p patchbay-apollo --features server --example apollo_dump > apollo.json
//! cargo run -p patchbay-apollo --features server --example apollo_dump -- --raw 127.0.0.1:4810
//! ```
//!
//! Sends only `get` and `subscribe`: it never changes anything.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::net::SocketAddr;
use std::time::Duration;

use patchbay::device::DeviceAdapter;
use patchbay_apollo::protocol::command::Command;
use patchbay_apollo::{ApolloAdapter, ApolloOptions, Client, discovery, probe_all};

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let raw = args.iter().any(|a| a == "--raw");
    let mut addrs: Vec<SocketAddr> = args.iter().filter_map(|a| a.parse().ok()).collect();
    if addrs.is_empty() {
        addrs = discovery::local_endpoints(2);
    }
    let mut out = serde_json::Map::new();
    if raw {
        for addr in addrs {
            match Client::connect(addr).await {
                Ok(c) => match c.request(&Command::get_recursive("/")).await {
                    Ok(tree) => {
                        out.insert(addr.to_string(), tree);
                    }
                    Err(e) => eprintln!("{addr}: {e}"),
                },
                Err(e) => eprintln!("{addr}: {e}"),
            }
        }
    } else {
        for f in probe_all(&addrs, Duration::from_secs(2)).await {
            let opts = ApolloOptions {
                device_index: f.unit.index,
                ..ApolloOptions::default()
            };
            let snap = match ApolloAdapter::connect_with(f.addr, opts).await {
                Ok(a) => a.current().await,
                Err(e) => {
                    eprintln!("{}: {e}", f.addr);
                    continue;
                }
            };
            match snap.map(|s| serde_json::to_value(&s)) {
                Ok(Ok(v)) => {
                    out.insert(format!("{}#{}", f.addr, f.unit.index), v);
                }
                Ok(Err(e)) => eprintln!("{}: {e}", f.addr),
                Err(e) => eprintln!("{}: {e}", f.addr),
            }
        }
    }
    match serde_json::to_string_pretty(&serde_json::Value::Object(out)) {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("{e}"),
    }
}
