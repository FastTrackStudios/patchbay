//! READ-ONLY: print the Galaxy32's stereo-link tables (`get_*_links`)
//! and the live DAW IN routing, the inputs patchbay's derived port names
//! are built from. Sends only the handshake and `get_*` reads.
//!
//! ```bash
//! cargo run -p patchbay-antelope --example galaxy_links
//! ```

use std::time::Duration;

use patchbay_antelope::Galaxy32Adapter;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let adapter = Galaxy32Adapter::discover_and_connect(None, Duration::from_millis(1500)).await?;
    let dev = adapter.device();
    for (name, ext3) in [
        ("get_preamps_links", 0_u64),
        ("get_adats_links", 1),
        ("get_spdifs_links", 2),
        ("get_mixer_links", 3),
        ("get_afx_links", 4),
        ("get_mic_line_links", 7),
    ] {
        let kw = vec![("ext3".to_owned(), serde_json::json!(ext3))];
        match dev.raw_request(name, Vec::new(), kw, (11, ext3)).await {
            Ok(v) => println!("{name:<20} {v}"),
            Err(e) => println!("{name:<20} error: {e}"),
        }
    }
    for page in [2_u8, 3] {
        let r = dev.get_routing(page).await?;
        println!(
            "page {page}: {:?}",
            r.slots.iter().map(|s| (s.ty, s.ch)).collect::<Vec<_>>()
        );
    }
    Ok(())
}
