//! READ-ONLY Galaxy32 dump: everything the adapter can read, as JSON.
//!
//! Sends only the `initialize_format` handshake and `get_*` reads, never a
//! `set_*` call. Writes the generic snapshot plus the raw routing pages,
//! all four mixers, reverbs, AFX chains and instance availability.
//!
//! ```bash
//! cargo run -p patchbay-antelope --features server --example galaxy_dump -- out.json
//! ```

use std::time::Duration;

use patchbay::device::DeviceAdapter;
use patchbay_antelope::Galaxy32Adapter;
use patchbay_antelope::tables::{self, OUTPUT_PAGES};
use serde_json::{Map, Value, json};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = std::env::args()
        .nth(1)
        .ok_or("usage: galaxy_dump <out.json>")?;
    let adapter = Galaxy32Adapter::discover_and_connect(None, Duration::from_millis(1500)).await?;
    let dev = adapter.device();
    let mut root = Map::new();

    let info = DeviceAdapter::info(&adapter);
    root.insert("info".into(), serde_json::to_value(&info)?);

    if let Some(s) = dev.wait_state(Duration::from_secs(2), |_| true).await {
        root.insert("cyclic_state_debug".into(), Value::String(format!("{s:#?}")));
    }

    let mut pages = Vec::new();
    for p in &OUTPUT_PAGES {
        let page = dev.get_routing(p.page).await?;
        pages.push(json!({
            "page": p.page,
            "name": p.name,
            "channels": p.channels,
            "slots": serde_json::to_value(&page.slots)?,
        }));
    }
    root.insert("routing_pages".into(), Value::Array(pages));

    let mut mixers = Vec::new();
    let mut reverbs = Vec::new();
    for m in 0..4u8 {
        mixers.push(json!({ "mixer": m, "strips": serde_json::to_value(dev.get_mixer(m).await?)? }));
        reverbs.push(json!({ "mixer": m, "reverb": serde_json::to_value(dev.get_reverb(m).await?)? }));
    }
    root.insert("mixers".into(), Value::Array(mixers));
    root.insert("reverbs".into(), Value::Array(reverbs));

    let mut afx = Vec::new();
    for strip in 0..tables::AFX_STRIPS {
        let chain = dev.get_afx_strip(strip).await?;
        if !chain.is_empty() {
            afx.push(json!({ "strip": strip, "slots": serde_json::to_value(&chain)? }));
        }
    }
    root.insert("afx_strips".into(), Value::Array(afx));
    root.insert(
        "afx_available".into(),
        serde_json::to_value(dev.get_afx_available().await?)?,
    );

    let snapshot = DeviceAdapter::snapshot(&adapter).await?;
    root.insert("snapshot".into(), serde_json::to_value(&snapshot)?);

    std::fs::write(&out, serde_json::to_string_pretty(&Value::Object(root))?)?;
    println!(
        "wrote {out}: {} params, {} routes",
        snapshot.params.len(),
        snapshot.routes.len()
    );
    Ok(())
}
