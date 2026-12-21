//! Dante subscription cleanup (`patchbay dante subscriptions prune` /
//! `remove`): find receive subscriptions whose source is gone and clear
//! them over ARC.
//!
//! The plan is a pure function of a network scan, so it can be shown
//! (the default is a dry run) and tested; removal goes through
//! [`DanteControl`], so tests drive it against a fake and only the
//! engine's real network ever writes.

use crate::dante::{DanteControl, DanteDeviceState, Endpoint};
use crate::proto::{
    DanteDevice, DantePruneFilter, DantePrunePlan, DanteRemoveReport, PatchbayError,
    PruneCandidate, PruneReason,
};

/// Channels per ARC removal request. The request carries a count and one
/// word per channel; Dante Controller removes a channel range in requests
/// of about this size, and a small batch keeps one refused request from
/// taking a whole bank with it.
pub const MAX_PER_REQUEST: usize = 16;

/// What a prune of `devices` with `filter` would remove.
///
/// `local_inferno` is this host's own Inferno device name while the Dante
/// stack runs: it does not answer mDNS discovery, so subscriptions to it
/// would otherwise all look stale.
#[must_use]
pub fn plan(
    devices: &[DanteDevice],
    filter: &DantePruneFilter,
    local_inferno: Option<&str>,
) -> DantePrunePlan {
    let stale_only = filter.stale || filter.to.trim().is_empty();
    let mut notes = Vec::new();
    let mut candidates = Vec::new();
    for device in devices {
        if device.unreachable {
            notes.push(format!(
                "{} did not answer ARC; its subscriptions were not checked",
                device.name
            ));
            continue;
        }
        for subscription in &device.subscriptions {
            if subscription.tx_device.is_empty() || !matches_to(&subscription.tx_device, &filter.to)
            {
                continue;
            }
            if local_inferno.is_some_and(|name| name.eq_ignore_ascii_case(&subscription.tx_device))
            {
                continue;
            }
            let reason = match staleness(devices, &subscription.tx_device, &subscription.tx_channel)
            {
                Some(reason) => reason,
                None if stale_only => continue,
                None => PruneReason::Requested,
            };
            candidates.push(PruneCandidate {
                rx_device: device.name.clone(),
                rx_channel: subscription.rx_channel,
                rx_name: rx_name(device, subscription.rx_channel),
                tx_device: subscription.tx_device.clone(),
                tx_channel: subscription.tx_channel.clone(),
                status: subscription.status,
                reason,
            });
        }
    }
    if let Some(name) = local_inferno {
        notes.push(format!(
            "subscriptions to {name} (this host's Inferno device, not in mDNS while the Dante stack runs) were left alone"
        ));
    }
    DantePrunePlan {
        candidates,
        devices: devices.iter().map(|d| d.name.clone()).collect(),
        notes,
    }
}

/// `to` empty, or naming `tx_device` (case-insensitive).
fn matches_to(tx_device: &str, to: &str) -> bool {
    let to = to.trim();
    to.is_empty() || tx_device.eq_ignore_ascii_case(to)
}

/// Why a subscription to `tx_channel@tx_device` is stale, or `None` when
/// its source is (as far as the scan can tell) there.
fn staleness(devices: &[DanteDevice], tx_device: &str, tx_channel: &str) -> Option<PruneReason> {
    let Some(source) = devices
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(tx_device))
    else {
        return Some(PruneReason::TxDeviceMissing);
    };
    // An unreachable source's channels are unknown: not proof of anything.
    let channel_gone = !source.unreachable
        && !tx_channel.is_empty()
        && !source.tx.iter().any(|c| c.name == tx_channel);
    channel_gone.then_some(PruneReason::TxChannelMissing)
}

fn rx_name(device: &DanteDevice, channel: u32) -> String {
    device
        .rx
        .iter()
        .find(|c| c.number == channel)
        .map(|c| c.name.clone())
        .unwrap_or_default()
}

/// `channels` as ARC channel numbers, sorted and deduplicated.
///
/// # Errors
/// A channel is 0 or above 65535 (ARC channels are 1-based `u16`s): one
/// bad number refuses the whole removal rather than clearing a different
/// channel.
pub fn arc_channels(channels: &[u32]) -> Result<Vec<u16>, PatchbayError> {
    let mut out = channels
        .iter()
        .map(|&c| {
            u16::try_from(c).ok().filter(|c| *c != 0).ok_or_else(|| {
                PatchbayError::device(
                    "invalid_value",
                    format!("rx channel {c} out of range (1–65535)"),
                )
            })
        })
        .collect::<Result<Vec<u16>, PatchbayError>>()?;
    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        return Err(PatchbayError::device(
            "invalid_value",
            "no rx channels given",
        ));
    }
    Ok(out)
}

/// Clear `channels` on the device at `endpoint`, [`MAX_PER_REQUEST`] per
/// request, then read the device back to report what is still subscribed.
/// **Writes to the Dante network.**
///
/// # Errors
/// A removal request failed; the requests before it were sent.
pub async fn remove(
    control: &dyn DanteControl,
    endpoint: &Endpoint,
    channels: &[u16],
) -> Result<DanteRemoveReport, PatchbayError> {
    let mut requests = 0u32;
    for batch in channels.chunks(MAX_PER_REQUEST) {
        control
            .unsubscribe_many(endpoint, batch)
            .await
            .map_err(|e| PatchbayError::device("protocol", e.to_string()))?;
        requests = requests.saturating_add(1);
    }
    let after = control.read(endpoint).await;
    Ok(DanteRemoveReport {
        rx_device: endpoint.name.clone(),
        requested: channels.iter().copied().map(u32::from).collect(),
        still_subscribed: still_subscribed(&after, channels),
        requests,
    })
}

/// Which of `channels` `state` still shows subscribed. An unreachable
/// read-back proves nothing, so it reports every channel.
fn still_subscribed(state: &DanteDeviceState, channels: &[u16]) -> Vec<u32> {
    channels
        .iter()
        .filter(|&&c| {
            !state.reachable
                || state
                    .rx
                    .iter()
                    .any(|rx| rx.number == c && rx.is_subscribed())
        })
        .copied()
        .map(u32::from)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::dante::{ChannelSide, DanteError, RxChannel};
    use crate::device::BoxFuture;
    use crate::proto::{DanteChannel, DanteSubscription};

    fn channel(number: u32, name: &str) -> DanteChannel {
        DanteChannel {
            number,
            name: name.to_owned(),
        }
    }

    fn sub(rx_channel: u32, tx_channel: &str, tx_device: &str, status: u32) -> DanteSubscription {
        DanteSubscription {
            rx_channel,
            tx_channel: tx_channel.to_owned(),
            tx_device: tx_device.to_owned(),
            status,
        }
    }

    fn device(name: &str, tx: &[&str], subscriptions: Vec<DanteSubscription>) -> DanteDevice {
        DanteDevice {
            name: name.to_owned(),
            ip: "192.168.1.10".to_owned(),
            arc_port: 4440,
            tx: tx.iter().zip(1..).map(|(n, i)| channel(i, n)).collect(),
            rx: subscriptions
                .iter()
                .map(|s| channel(s.rx_channel, &format!("In {}", s.rx_channel)))
                .collect(),
            subscriptions,
            unreachable: false,
        }
    }

    /// The studio's case: the Galaxy32 still subscribed to the Inferno
    /// device THEBATTLESHIP, which is gone, plus healthy subscriptions to
    /// the Apollo and one to a renamed Apollo channel.
    fn network() -> Vec<DanteDevice> {
        vec![
            device("Apollo-x16D", &["Mic 1", "Mic 2"], vec![]),
            device(
                "Galaxy32",
                &["01"],
                vec![
                    sub(1, "01", "THEBATTLESHIP", 1),
                    sub(2, "02", "THEBATTLESHIP", 1),
                    sub(3, "Mic 1", "Apollo-x16D", 9),
                    sub(4, "Old Name", "Apollo-x16D", 9),
                    sub(5, "01", "galaxy32", 10),
                ],
            ),
        ]
    }

    fn picked(plan: &DantePrunePlan) -> Vec<(u32, PruneReason)> {
        plan.candidates
            .iter()
            .map(|c| (c.rx_channel, c.reason))
            .collect()
    }

    #[test]
    fn stale_finds_a_missing_device_and_a_missing_channel() {
        let p = plan(&network(), &DantePruneFilter::default(), None);
        assert_eq!(
            picked(&p),
            [
                (1, PruneReason::TxDeviceMissing),
                (2, PruneReason::TxDeviceMissing),
                (4, PruneReason::TxChannelMissing),
            ]
        );
        assert_eq!(p.candidates[0].rx_name, "In 1");
        assert_eq!(p.devices, ["Apollo-x16D", "Galaxy32"]);
    }

    #[test]
    fn to_narrows_to_one_source_and_alone_selects_live_ones_too() {
        let to_gone = DantePruneFilter {
            stale: true,
            to: "thebattleship".to_owned(),
        };
        assert_eq!(picked(&plan(&network(), &to_gone, None)).len(), 2);

        let to_apollo = DantePruneFilter {
            stale: false,
            to: "Apollo-x16D".to_owned(),
        };
        assert_eq!(
            picked(&plan(&network(), &to_apollo, None)),
            [
                (3, PruneReason::Requested),
                (4, PruneReason::TxChannelMissing)
            ]
        );
    }

    #[test]
    fn the_local_inferno_device_is_never_taken_for_stale() {
        let p = plan(
            &network(),
            &DantePruneFilter::default(),
            Some("THEBATTLESHIP"),
        );
        assert_eq!(picked(&p), [(4, PruneReason::TxChannelMissing)]);
        assert!(p.notes.iter().any(|n| n.contains("THEBATTLESHIP")));
    }

    #[test]
    fn an_unreachable_device_is_neither_pruned_nor_proof_of_a_missing_channel() {
        let mut net = network();
        net[0].unreachable = true;
        net[0].tx.clear();
        let mut gone_rx = device("TF", &[], vec![sub(1, "x", "Nowhere", 1)]);
        gone_rx.unreachable = true;
        net.push(gone_rx);
        let p = plan(&net, &DantePruneFilter::default(), None);
        assert_eq!(
            picked(&p),
            [
                (1, PruneReason::TxDeviceMissing),
                (2, PruneReason::TxDeviceMissing)
            ]
        );
        assert_eq!(p.notes.len(), 2);
    }

    #[test]
    fn channels_are_checked_sorted_and_deduplicated() {
        assert_eq!(arc_channels(&[3, 1, 3, 2]).unwrap(), [1, 2, 3]);
        assert!(arc_channels(&[0]).is_err());
        assert!(arc_channels(&[70_000]).is_err());
        assert!(arc_channels(&[]).is_err());
    }

    /// The bytes inferno-net puts on the wire for one removal batch:
    /// header `27FF`, length, transaction id, opcode `3014`, then the
    /// channel count and one big-endian word per channel.
    #[test]
    fn a_removal_batch_encodes_as_one_arc_subscription_remove_request() {
        let channels: Vec<u32> = (1..=3).collect();
        let packet =
            inferno_net::protocol::commands::cmd_remove_subscriptions(&channels, 0x0102).unwrap();
        assert_eq!(
            packet,
            [
                0x27, 0xFF, // protocol id
                0x00, 0x18, // length: 8 header + 4 count + 3 × 4
                0x01, 0x02, // transaction id
                0x30, 0x14, // OPCODE_SUBSCRIPTION_REMOVE
                0x00, 0x00, 0x00, 0x03, // count
                0x00, 0x00, 0x00, 0x01, //
                0x00, 0x00, 0x00, 0x02, //
                0x00, 0x00, 0x00, 0x03, //
            ]
        );
        assert!(inferno_net::protocol::commands::cmd_remove_subscriptions(&[], 1).is_err());
    }

    /// Records every call; reads back whatever `after` says.
    struct Fake {
        calls: Mutex<Vec<Vec<u16>>>,
        after: Vec<RxChannel>,
    }

    fn rx(number: u16, subscribed: bool) -> RxChannel {
        RxChannel {
            number,
            name: format!("In {number}"),
            tx_channel: subscribed.then(|| "01".to_owned()),
            tx_device: subscribed.then(|| "THEBATTLESHIP".to_owned()),
            status: 1,
        }
    }

    fn endpoint() -> Endpoint {
        Endpoint {
            name: "Galaxy32".to_owned(),
            addr: SocketAddr::from(([192, 168, 1, 10], 4440)),
        }
    }

    impl DanteControl for Fake {
        fn discover(&self, _: Duration) -> BoxFuture<'_, Result<Vec<Endpoint>, DanteError>> {
            Box::pin(async { Ok(vec![endpoint()]) })
        }
        fn read<'a>(&'a self, endpoint: &'a Endpoint) -> BoxFuture<'a, DanteDeviceState> {
            Box::pin(async move {
                DanteDeviceState {
                    rx: self.after.clone(),
                    reachable: true,
                    ..DanteDeviceState::unreachable(endpoint.clone())
                }
            })
        }
        fn subscribe<'a>(
            &'a self,
            _: &'a Endpoint,
            _: u16,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), DanteError>> {
            Box::pin(async { Err(DanteError::Invalid("a prune never subscribes".to_owned())) })
        }
        fn unsubscribe<'a>(
            &'a self,
            _: &'a Endpoint,
            channel: u16,
        ) -> BoxFuture<'a, Result<(), DanteError>> {
            self.calls.lock().unwrap().push(vec![channel]);
            Box::pin(async { Ok(()) })
        }
        fn unsubscribe_many<'a>(
            &'a self,
            _: &'a Endpoint,
            channels: &'a [u16],
        ) -> BoxFuture<'a, Result<(), DanteError>> {
            self.calls.lock().unwrap().push(channels.to_vec());
            Box::pin(async { Ok(()) })
        }
        fn set_device_name<'a>(
            &'a self,
            _: &'a Endpoint,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), DanteError>> {
            Box::pin(async { Err(DanteError::Invalid("no".to_owned())) })
        }
        fn set_channel_name<'a>(
            &'a self,
            _: &'a Endpoint,
            _: ChannelSide,
            _: u16,
            _: &'a str,
        ) -> BoxFuture<'a, Result<(), DanteError>> {
            Box::pin(async { Err(DanteError::Invalid("no".to_owned())) })
        }
    }

    #[tokio::test]
    async fn seventy_six_channels_go_in_batches_and_the_read_back_is_reported() {
        let fake = Fake {
            calls: Mutex::new(Vec::new()),
            after: vec![rx(1, false), rx(2, true)],
        };
        let channels: Vec<u16> = (1..=76).collect();
        let report = remove(&fake, &endpoint(), &channels).await.unwrap();
        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(
            calls.iter().map(Vec::len).collect::<Vec<_>>(),
            [16, 16, 16, 16, 12]
        );
        assert_eq!(calls.concat(), channels);
        assert_eq!(report.requests, 5);
        assert_eq!(report.still_subscribed, [2]);
        assert_eq!(report.requested.len(), 76);
    }

    #[test]
    fn an_unreachable_read_back_proves_nothing() {
        let state = DanteDeviceState::unreachable(endpoint());
        assert_eq!(still_subscribed(&state, &[1, 2]), [1, 2]);
    }
}
