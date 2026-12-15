//! Channel names as device params: `name/<GROUP>/<n>` (`n` 1-based),
//! one per channel of every router group of a device whose family names
//! its ports.
//!
//! The names are patchbay's own (`channel_names` in the config, keyed
//! `<GROUP>:<n>`), not the device's: a family imports the vendor's names
//! once, and from then on these params read and write patchbay's copy.
//! An empty name clears the entry (the vendor default shows again).

use std::collections::BTreeMap;

use crate::proto::{DeviceParamKind, DeviceParamValue, DevicePortGroup, ParamView};

/// Path prefix of every channel-name param.
pub(crate) const PREFIX: &str = "name/";

/// The channel-name params of a device with these router groups, valued
/// from `names` (`<GROUP>:<n>` → name; a channel without one reads `""`).
#[must_use]
pub(crate) fn params<'a>(
    groups: impl IntoIterator<Item = &'a DevicePortGroup>,
    names: &BTreeMap<String, String>,
) -> Vec<ParamView> {
    groups
        .into_iter()
        .flat_map(|g| (1..=g.channels).map(move |n| (g, n)))
        .map(|(g, n)| ParamView {
            path: format!("{PREFIX}{}/{n}", g.id),
            label: format!("{} ch {n} name", g.name),
            kind: DeviceParamKind::Text,
            value: DeviceParamValue::Text(names.get(&key(&g.id, n)).cloned().unwrap_or_default()),
            writable: true,
            disruptive: false,
        })
        .collect()
}

/// The `channel_names` key a name path addresses, if the path names a
/// channel of one of `groups`.
#[must_use]
pub(crate) fn channel_key<'a>(
    path: &str,
    groups: impl IntoIterator<Item = &'a DevicePortGroup>,
) -> Option<String> {
    let (group, n) = path.strip_prefix(PREFIX)?.split_once('/')?;
    let n: u16 = n.parse().ok()?;
    groups
        .into_iter()
        .any(|g| g.id == group && (1..=g.channels).contains(&n))
        .then(|| key(group, n))
}

fn key(group: &str, n: u16) -> String {
    format!("{group}:{n}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn groups() -> Vec<DevicePortGroup> {
        vec![
            DevicePortGroup {
                id: "ADAT_IN0".into(),
                name: "ADAT IN 1-8".into(),
                channels: 8,
            },
            DevicePortGroup {
                id: "SPDIF_OUT0".into(),
                name: "SPDIF OUT".into(),
                channels: 2,
            },
        ]
    }

    #[test]
    fn every_channel_is_a_text_param_valued_from_the_names() {
        let names = BTreeMap::from([("ADAT_IN0:3".to_owned(), "Sphere L".to_owned())]);
        let p = params(&groups(), &names);
        assert_eq!(p.len(), 10);
        assert_eq!(p[2].path, "name/ADAT_IN0/3");
        assert_eq!(p[2].label, "ADAT IN 1-8 ch 3 name");
        assert_eq!(p[2].value, DeviceParamValue::Text("Sphere L".into()));
        assert_eq!(p[0].value, DeviceParamValue::Text(String::new()));
        assert_eq!(p[9].path, "name/SPDIF_OUT0/2");
        assert!(
            p.iter()
                .all(|x| x.writable && x.kind == DeviceParamKind::Text)
        );
    }

    #[test]
    fn only_existing_channels_have_a_key() {
        let g = groups();
        assert_eq!(
            channel_key("name/ADAT_IN0/8", &g).as_deref(),
            Some("ADAT_IN0:8")
        );
        assert_eq!(channel_key("name/ADAT_IN0/9", &g), None);
        assert_eq!(channel_key("name/ADAT_IN0/0", &g), None);
        assert_eq!(channel_key("name/LINE_IN0/1", &g), None);
        assert_eq!(channel_key("mixer/1/strip/1/level", &g), None);
    }
}
