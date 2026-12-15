//! The family's `connect`, without an engine (`ConnectCtx::in_memory()`),
//! against fake UA Mixer Engines. Nothing here reaches a real engine:
//! every case pins `addr` or hands the family its fakes as endpoints.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod common;

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use common::fake_engine::{Fake, OA_TWINX, OA_X16D, UA_X16D_X4};
use patchbay::family::{ConnectCtx, ConnectError, DeviceFamily};
use patchbay::proto::DeviceConfig;
use patchbay_apollo::family::{ApolloFamily, EndpointSource, KIND};

struct Fakes(Vec<SocketAddr>);

impl EndpointSource for Fakes {
    fn endpoints(&self) -> Pin<Box<dyn Future<Output = Vec<SocketAddr>> + Send + '_>> {
        let addrs = self.0.clone();
        Box::pin(async move { addrs })
    }
}

fn entry(name: &str, addr: &str, serial: &str) -> DeviceConfig {
    let mut c = DeviceConfig::new(name, KIND);
    addr.clone_into(&mut c.addr);
    serial.clone_into(&mut c.serial);
    c
}

#[tokio::test]
async fn a_pinned_engine_connects_and_names_the_unit_for_its_entry() {
    let fake = Fake::start(OA_TWINX).await;
    let family = ApolloFamily::with_endpoints(Arc::new(Fakes(vec![])));
    let a = family
        .connect(
            entry("apollo", &fake.addr.to_string(), ""),
            ConnectCtx::in_memory(),
        )
        .await
        .unwrap();
    let info = a.info();
    assert_eq!(info.vendor, "Universal Audio");
    assert_eq!(info.model, "Apollo Twin X");
    // open-apollo reports no serial: the entry's name stands in.
    assert_eq!(info.id.as_str(), "uaudio:apollo-twin-x:apollo");
}

#[tokio::test]
async fn two_entries_get_two_units_and_keep_them() {
    let x16d = Fake::start(OA_X16D).await;
    let twin = Fake::start(OA_TWINX).await;
    let family = ApolloFamily::with_endpoints(Arc::new(Fakes(vec![x16d.addr, twin.addr])));
    let ctx = ConnectCtx::in_memory();
    let first = family
        .connect(entry("apollo", "", ""), ctx.clone())
        .await
        .unwrap();
    let second = family
        .connect(entry("apollo-2", "", ""), ctx.clone())
        .await
        .unwrap();
    assert_eq!(first.info().model, "Apollo x16D");
    assert_eq!(second.info().model, "Apollo Twin X");
    // Where each was found is remembered.
    assert_eq!(ctx.cache().get("apollo-2"), Some(twin.addr.to_string()));
    // Every unit is held.
    let third = family.connect(entry("apollo-3", "", ""), ctx.clone()).await;
    assert!(
        matches!(third, Err(ConnectError::NotFound(_))),
        "{:?}",
        third.err()
    );

    // Both drop (a driver reload); `apollo-2` reconnects first and still
    // gets its own unit, not the first one found.
    drop((first, second));
    let second = family
        .connect(entry("apollo-2", "", ""), ctx.clone())
        .await
        .unwrap();
    assert_eq!(second.info().model, "Apollo Twin X");
    let first = family.connect(entry("apollo", "", ""), ctx).await.unwrap();
    assert_eq!(first.info().model, "Apollo x16D");
}

#[tokio::test]
async fn a_serial_picks_the_unit_by_name_or_model() {
    let x16d = Fake::start(OA_X16D).await;
    let twin = Fake::start(OA_TWINX).await;
    let family = ApolloFamily::with_endpoints(Arc::new(Fakes(vec![x16d.addr, twin.addr])));
    let a = family
        .connect(entry("desk", "", "Apollo Twin X"), ConnectCtx::in_memory())
        .await
        .unwrap();
    assert_eq!(a.info().model, "Apollo Twin X");
    // The pinned serial stands in for the missing hardware one.
    assert_eq!(a.info().id.as_str(), "uaudio:apollo-twin-x:Apollo Twin X");
    let none = family
        .connect(entry("desk", "", "Apollo x8p"), ConnectCtx::in_memory())
        .await;
    assert!(matches!(none, Err(ConnectError::NotFound(_))));
}

#[tokio::test]
async fn offline_units_are_not_connected() {
    // UA's engine knows an x4 Gen 2 that is switched off.
    let ua = Fake::start(UA_X16D_X4).await;
    let family = ApolloFamily::with_endpoints(Arc::new(Fakes(vec![ua.addr])));
    let x4 = family
        .connect(entry("x4", "", "Apollo x4 Gen 2"), ConnectCtx::in_memory())
        .await;
    assert!(matches!(x4, Err(ConnectError::NotFound(_))));
    let x16d = family
        .connect(entry("apollo", "", ""), ConnectCtx::in_memory())
        .await
        .unwrap();
    assert_eq!(x16d.info().id.as_str(), "uaudio:apollo-x16d:hw1265815588");
}

#[tokio::test]
async fn a_pinned_address_that_refuses_is_offline_not_missing() {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let family = ApolloFamily::with_endpoints(Arc::new(Fakes(vec![])));
    let err = family
        .connect(
            entry("apollo", &closed.to_string(), ""),
            ConnectCtx::in_memory(),
        )
        .await
        .err()
        .expect("connected to a closed port");
    assert!(matches!(err, ConnectError::Failed(_)), "{err:?}");
    // Nothing anywhere: not found.
    let err = family
        .connect(entry("apollo", "", ""), ConnectCtx::in_memory())
        .await
        .err()
        .unwrap();
    assert!(matches!(err, ConnectError::NotFound(_)), "{err:?}");
}

#[test]
fn it_says_what_it_is() {
    let family = ApolloFamily::default();
    let info = family.info();
    assert_eq!(info.kind, "uaudio-apollo");
    assert_eq!(info.label, "Universal Audio Apollo");
    assert!(info.available && info.discovers && info.platforms.is_empty());
    let names: Vec<String> = family.defaults().into_iter().map(|d| d.name).collect();
    assert_eq!(names, ["apollo", "apollo-2"]);
}
