//! Signal and clip dots for a device's channels, above its console.
//!
//! One dot per meter channel, grouped by bank: dim when silent, green
//! with signal, red when clipping. The component reads `device_meters`
//! once a second while it is mounted; that read is what keeps the
//! device's meter stream on, so leaving the page stops metering. A
//! device with no meters draws nothing and stops asking.

use dioxus::prelude::*;

use crate::proto::{DeviceMeterReading, DeviceMetersView};
use crate::ui::state;

/// The dots for device `id`. Mount it with `key: "{id}"`, so another
/// device gets a fresh poll.
#[component]
pub fn MeterDots(id: String) -> Element {
    let handle = state::use_patchbay();
    let mut meters = use_signal(|| None::<DeviceMetersView>);
    use_future(move || {
        let handle = handle.clone();
        let id = id.clone();
        async move {
            // No meters, offline or gone: stop asking until remounted.
            while let Ok(v) = handle.0.device_meters(id.clone()).await {
                if meters.peek().as_ref() != Some(&v) {
                    meters.set(Some(v));
                }
                state::sleep_secs(1).await;
            }
            meters.set(None);
        }
    });
    let Some(v) = meters.read().clone() else {
        return rsx! {};
    };
    let groups = groups(&v.readings);
    rsx! {
        div { class: "meter-dots",
            title: "{v.signal} with signal, {v.clipping} clipping",
            for (group, readings) in groups {
                div { class: "meter-group", key: "{group}",
                    span { class: "meter-group-name", "{group}" }
                    for r in readings {
                        span {
                            key: "{r.channel}",
                            class: dot_class(&r),
                            title: "{r.label}: {peak_text(r.peak_db)}",
                        }
                    }
                }
            }
        }
    }
}

/// Readings by group, in the device's order.
fn groups(readings: &[DeviceMeterReading]) -> Vec<(String, Vec<DeviceMeterReading>)> {
    let mut out: Vec<(String, Vec<DeviceMeterReading>)> = Vec::new();
    for r in readings {
        match out.last_mut() {
            Some((g, rs)) if *g == r.group => rs.push(r.clone()),
            _ => out.push((r.group.clone(), vec![r.clone()])),
        }
    }
    out
}

const fn dot_class(r: &DeviceMeterReading) -> &'static str {
    if r.clip {
        "meter-dot clip"
    } else if r.signal {
        "meter-dot sig"
    } else {
        "meter-dot"
    }
}

fn peak_text(db: Option<f64>) -> String {
    db.map_or_else(|| "silent".to_owned(), |d| format!("{d:.1} dBFS"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(group: &str, channel: u32, signal: bool, clip: bool) -> DeviceMeterReading {
        DeviceMeterReading {
            group: group.to_owned(),
            channel,
            label: String::new(),
            peak_db: None,
            clip,
            signal,
        }
    }

    #[test]
    fn groups_keep_the_device_order_and_dots_say_the_worst() {
        let rs = [
            r("adat", 1, false, false),
            r("adat", 2, true, false),
            r("spdif", 1, true, true),
        ];
        let g = groups(&rs);
        assert_eq!(g.len(), 2);
        assert_eq!((g[0].0.as_str(), g[0].1.len()), ("adat", 2));
        assert_eq!(dot_class(&rs[0]), "meter-dot");
        assert_eq!(dot_class(&rs[1]), "meter-dot sig");
        assert_eq!(dot_class(&rs[2]), "meter-dot clip");
    }
}
