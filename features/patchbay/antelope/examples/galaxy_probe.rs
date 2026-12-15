//! READ-ONLY: print what the Antelope panel reads that patchbay's core
//! families don't — one cyclic state frame, both trim banks, the panning
//! law, DAW mode, mic emulations, the surround section and the config of
//! every loaded AFX insert. Sends the handshake and only `get_*` reads the
//! panel itself sends (`~/.local/state/open-antelope/selectors.jsonl`),
//! one at a time with a pause between them.
//!
//! ```bash
//! cargo run -p patchbay-antelope --features server --example galaxy_probe
//! ```

use std::time::Duration;

use patchbay_antelope::Galaxy32Adapter;
use serde_json::{Value, json};

const PAUSE: Duration = Duration::from_millis(150);

async fn read(dev: &patchbay_antelope::Galaxy32, method: &str, ext2: u64, ext3: u64) -> Value {
    tokio::time::sleep(PAUSE).await;
    let kw = vec![("ext3".to_owned(), json!(ext3))];
    match dev.raw_request(method, Vec::new(), kw, (ext2, ext3)).await {
        Ok(v) => v,
        Err(e) => json!(format!("error: {e}")),
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let adapter = Galaxy32Adapter::discover_and_connect(None, Duration::from_millis(1500)).await?;
    let dev = adapter.device();
    tokio::time::sleep(Duration::from_millis(500)).await;
    if let Some(state) = dev.client().latest_state() {
        let mut s = (*state).clone();
        if let Some(o) = s.as_object_mut() {
            o.retain(|k, _| !k.starts_with("peaks") && k != "afx_meters");
        }
        println!("== cyclic\n{s}");
    }
    for (method, ext2, ext3) in [
        ("get_trim_configs", 15, 1),
        ("get_trim_configs", 15, 2),
        ("get_panning_law", 18, 0),
        ("get_daw_mode", 19, 0),
        ("get_mic_emulations", 22, 0),
        ("get_mic_line_links", 11, 7),
        ("get_surround_global", 27, 0),
        ("get_surround", 26, 0),
    ] {
        println!(
            "== {method} {ext3}\n{}",
            read(dev, method, ext2, ext3).await
        );
    }
    let cat = adapter.afx_catalog();
    for strip in 0..32_u8 {
        tokio::time::sleep(PAUSE).await;
        for ins in dev.get_afx_strip(strip).await? {
            let Some(effect) = cat.by_type(ins.effect) else {
                println!("strip {strip}: type {} not in schema", ins.effect);
                continue;
            };
            let Some((call, key)) = effect.read_call(ins.inst) else {
                println!("strip {strip}: {} has no per-instance read", effect.name);
                continue;
            };
            tokio::time::sleep(PAUSE).await;
            let v = dev
                .client()
                .request_call(&call, key)
                .await
                .unwrap_or_else(|e| json!(format!("error: {e}")));
            println!("strip {strip} {} #{}: {v}", effect.name, ins.inst);
        }
    }
    Ok(())
}
