//! `PATCHBAY_LAN=off`: no Bonjour, and this machine's engine ports are
//! left alone too (they drive real hardware). A binary of its own: the
//! switch is the process's environment.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::time::{Duration, Instant};

use patchbay_apollo::discovery::{browse, candidates, discover};

#[tokio::test]
async fn with_the_lan_off_nothing_is_probed() {
    // SAFETY: before anything in this process reads the environment
    // (nextest runs each test in a process of its own).
    unsafe {
        std::env::set_var("PATCHBAY_LAN", "off");
    }
    let started = Instant::now();
    assert!(browse(Duration::from_secs(2)).await.is_err());
    assert_eq!(candidates(Duration::from_secs(2)).await.len(), 0);
    assert_eq!(
        discover(Duration::from_secs(2), Duration::from_secs(1))
            .await
            .len(),
        0
    );
    assert!(started.elapsed() < Duration::from_millis(500), "it looked");
}
