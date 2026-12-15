//! Derived port names, the engine side: one task per online device whose
//! family has a [`PortNamer`] re-derives on every routing/name change,
//! and [`PortNaming`] holds the results and turns them into aliases on
//! the matching `PipeWire` ports.
//!
//! Derived aliases are never persisted and never written into the user's
//! `aliases`: they are computed against the live graph each time they
//! are read, so a node that appears later (hot-plug, a PCI path that
//! moved) is named the moment it shows up, and the user's own alias for
//! a port always wins.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

use crate::device::DeviceEvent;
use crate::family::Adapter;
use crate::naming::{NamingInput, PortNamer, aux_channel};
use crate::proto::{DerivedNames, DeviceConfig, DevicePortNames, PortNameView, PortSide};
use crate::server::presets::PresetStore;
use crate::server::store::GraphStore;

/// How long a burst of changes (a whole routing page rewritten) settles
/// before re-deriving once.
const DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, Default)]
struct Entry {
    id: String,
    kind: String,
    names: Option<DerivedNames>,
    error: String,
    updated_ms: u64,
    generation: u64,
}

/// Every device's derived names, by config entry name.
#[derive(Default)]
pub(crate) struct PortNaming {
    entries: RwLock<BTreeMap<String, Entry>>,
}

/// One port a device names: `(node.name, port.name, label)`.
pub(crate) type NamedPort = (String, String, String);

/// The ports of `store` that `names` labels: every port of a node on
/// `names.card` whose side and `AUX` channel have a derived channel.
pub(crate) fn named_ports(names: &DerivedNames, store: &GraphStore) -> Vec<NamedPort> {
    let mut out = Vec::new();
    if names.card.is_empty() {
        return out;
    }
    let nodes: HashMap<u32, &str> = store
        .nodes
        .values()
        .filter(|n| n.alsa_card == names.card)
        .map(|n| (n.id, n.name.as_str()))
        .collect();
    for port in store.ports.values() {
        let Some(node) = nodes.get(&port.node_id) else {
            continue;
        };
        let (Some(side), Some(channel)) = (PortSide::of_port(&port.name), aux_channel(&port.name))
        else {
            continue;
        };
        let Some(derived) = names
            .side(side)
            .and_then(|s| s.channels.iter().find(|c| c.channel == channel))
        else {
            continue;
        };
        out.push(((*node).to_owned(), port.name.clone(), derived.label.clone()));
    }
    out.sort();
    out
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or_default()
}

impl PortNaming {
    /// Record a derivation for `config`. Returns whether anything a
    /// reader sees changed (an identical re-derivation is a no-op).
    pub(crate) fn record(
        &self,
        config: &DeviceConfig,
        id: &str,
        result: Result<DerivedNames, String>,
    ) -> bool {
        let mut entries = self.entries.write();
        let entry = entries.entry(config.name.clone()).or_default();
        id.clone_into(&mut entry.id);
        entry.kind.clone_from(&config.kind);
        let (names, error) = match result {
            Ok(n) => (Some(n), String::new()),
            // Keep the last good names through a failed read: a
            // transient error must not strip every port's name.
            Err(e) => (entry.names.clone(), e),
        };
        if entry.names == names && entry.error == error && entry.updated_ms != 0 {
            return false;
        }
        entry.names = names;
        entry.error = error;
        entry.updated_ms = now_ms();
        entry.generation = entry.generation.saturating_add(1);
        true
    }

    /// `node.name:port.name` → derived label, for every device, against
    /// the live graph. A port two devices claim keeps the first.
    pub(crate) fn aliases(&self, store: &GraphStore) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for entry in self.entries.read().values() {
            let Some(names) = &entry.names else { continue };
            for (node, port, label) in named_ports(names, store) {
                out.entry(format!("{node}:{port}")).or_insert(label);
            }
        }
        out
    }

    /// The views `port_names` answers, for `device` (a config name; empty
    /// = every device), with each port's user alias beside its derived one.
    pub(crate) fn views(
        &self,
        device: &str,
        store: &GraphStore,
        user: &HashMap<String, String>,
    ) -> Vec<DevicePortNames> {
        self.entries
            .read()
            .iter()
            .filter(|(name, _)| device.is_empty() || name.eq_ignore_ascii_case(device))
            .map(|(name, e)| {
                let ports: Vec<PortNameView> = e
                    .names
                    .as_ref()
                    .map(|n| named_ports(n, store))
                    .unwrap_or_default()
                    .into_iter()
                    .map(|(node, port, derived)| PortNameView {
                        user: user
                            .get(&format!("{node}:{port}"))
                            .cloned()
                            .unwrap_or_default(),
                        node,
                        port,
                        derived,
                    })
                    .collect();
                let mut nodes: Vec<String> = ports.iter().map(|p| p.node.clone()).collect();
                nodes.dedup();
                DevicePortNames {
                    device: name.clone(),
                    id: e.id.clone(),
                    kind: e.kind.clone(),
                    names: e.names.clone(),
                    nodes,
                    ports,
                    error: e.error.clone(),
                    updated_ms: e.updated_ms,
                    generation: e.generation,
                }
            })
            .collect()
    }
}

/// Everything one device's naming needs.
#[derive(Clone)]
pub(crate) struct NamingCtx {
    pub namer: Arc<dyn PortNamer>,
    pub config: DeviceConfig,
    pub presets: Arc<PresetStore>,
    pub naming: Arc<PortNaming>,
}

impl NamingCtx {
    /// Import the vendor's channel names the config lacks (`all`), or
    /// only when the config has none for this device yet. Returns how
    /// many were added.
    pub(crate) async fn import(&self, all: bool) -> u32 {
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            if !all && !this.presets.channel_names(&this.config.name).is_empty() {
                return 0;
            }
            let found = this.namer.import_names(&this.config);
            if found.is_empty() {
                return 0;
            }
            let added = this
                .presets
                .set_channel_names(&this.config.name, found, true);
            tracing::info!(device = %this.config.name, added, "imported channel names");
            added
        })
        .await
        .unwrap_or_default()
    }

    /// Derive once from the adapter's current state and record it.
    pub(crate) async fn derive(&self, adapter: &Adapter, id: &str) -> bool {
        let result = match adapter.current().await {
            Ok(snapshot) => {
                let input = NamingInput {
                    config: self.config.clone(),
                    snapshot,
                    names: self.presets.channel_names(&self.config.name),
                };
                self.namer.derive(input).await
            }
            Err(e) => Err(format!("reading the device: {e}")),
        };
        if let Err(e) = &result {
            tracing::warn!(device = %self.config.name, error = %e, "port names not derived");
        }
        let changed = self.naming.record(&self.config, id, result);
        if changed {
            tracing::info!(device = %self.config.name, "port names derived");
        }
        changed
    }
}

/// Is `ev` a change the names may depend on?
fn relevant(namer: &dyn PortNamer, ev: &DeviceEvent) -> bool {
    match ev {
        DeviceEvent::RouteChanged(_) | DeviceEvent::SnapshotReplaced => true,
        DeviceEvent::ParamChanged { path, .. } => namer.relevant(path),
        DeviceEvent::Online | DeviceEvent::Offline => false,
    }
}

/// For the life of one device session: import names if the config has
/// none, derive, then re-derive after every relevant change (debounced).
/// Ends when the device's events end.
pub(crate) async fn run(
    ctx: NamingCtx,
    adapter: Adapter,
    id: String,
    mut rx: broadcast::Receiver<DeviceEvent>,
) {
    ctx.import(false).await;
    loop {
        ctx.derive(&adapter, &id).await;
        // Wait for a change that matters.
        loop {
            match rx.recv().await {
                Ok(ev) if relevant(&*ctx.namer, &ev) => break,
                Ok(DeviceEvent::Offline) | Err(RecvError::Closed) => return,
                Ok(_) => {}
                Err(RecvError::Lagged(_)) => break,
            }
        }
        // Let the burst settle.
        loop {
            match tokio::time::timeout(DEBOUNCE, rx.recv()).await {
                Err(_elapsed) => break,
                Ok(Ok(DeviceEvent::Offline) | Err(RecvError::Closed)) => return,
                Ok(Ok(_) | Err(RecvError::Lagged(_))) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::{Carried, ChannelSpec, build_side};
    use crate::proto::{DerivedNames, PortDirection};
    use crate::server::plan::fixtures::{node, port, store_with};

    fn galaxy_names(label5: &str) -> DerivedNames {
        DerivedNames {
            card: "Galaxy32".into(),
            sides: vec![
                build_side(
                    PortSide::Capture,
                    "DAW In",
                    vec![ChannelSpec {
                        channel: 4,
                        carries: Some(Carried::new(label5, "ADAT_IN0:1")),
                    }],
                ),
                build_side(
                    PortSide::Playback,
                    "DAW Out",
                    vec![ChannelSpec {
                        channel: 2,
                        carries: Some(Carried::new("Click", "COM_PLAY0:3")),
                    }],
                ),
            ],
        }
    }

    /// Two nodes on the Galaxy's card (its source and its sink), one on
    /// another card. The PCI path in the node name is irrelevant.
    fn graph(pci: &str) -> GraphStore {
        let mut src = node(1, &format!("alsa_input.pci-{pci}.multichannel-input"));
        src.alsa_card = "Galaxy32".into();
        let mut sink = node(2, &format!("alsa_output.pci-{pci}.multichannel-output"));
        sink.alsa_card = "Galaxy32".into();
        let mut other = node(3, "alsa_input.pci-0000_6b_00.0.multichannel-input");
        other.alsa_card = "x16D".into();
        store_with(
            &[src, sink, other],
            &[
                port(10, 1, "capture_AUX4", PortDirection::Output),
                port(11, 1, "capture_AUX5", PortDirection::Output),
                port(20, 2, "playback_AUX2", PortDirection::Input),
                port(21, 2, "monitor_AUX2", PortDirection::Output),
                port(30, 3, "capture_AUX4", PortDirection::Output),
            ],
            &[],
        )
    }

    fn config() -> DeviceConfig {
        DeviceConfig::new("galaxy32", "antelope-galaxy32")
    }

    #[test]
    fn names_land_on_the_cards_nodes_by_alsa_card_wherever_its_pci_path_is() {
        let naming = PortNaming::default();
        assert!(naming.record(
            &config(),
            "antelope:galaxy32:1",
            Ok(galaxy_names("Evo DI 1"))
        ));
        for pci in ["0000_6f_00.0", "0000_71_00.0"] {
            let aliases = naming.aliases(&graph(pci));
            let get = |k: &str| aliases.get(&k.replace("PCI", pci)).map(String::as_str);
            assert_eq!(
                get("alsa_input.pci-PCI.multichannel-input:capture_AUX4"),
                Some("DAW In 5 · Evo DI 1")
            );
            assert_eq!(
                get("alsa_output.pci-PCI.multichannel-output:playback_AUX2"),
                Some("DAW Out 3 · Click")
            );
            assert_eq!(
                get("alsa_output.pci-PCI.multichannel-output:monitor_AUX2"),
                Some("DAW Out 3 · Click")
            );
            assert_eq!(
                aliases.len(),
                3,
                "AUX5 has no derived channel, x16D is not ours"
            );
        }
    }

    /// The same card after a profile change (`pro-audio`): new node names,
    /// 1-based port numbers. The names follow the card.
    #[test]
    fn names_follow_the_card_into_a_pro_audio_profile() {
        let naming = PortNaming::default();
        naming.record(&config(), "g", Ok(galaxy_names("Evo DI 1")));
        let mut src = node(5, "alsa_input.pci-0000_6f_00.0.pro-input-0");
        src.alsa_card = "Galaxy32".into();
        let mut sink = node(6, "alsa_output.pci-0000_6f_00.0.pro-output-0");
        sink.alsa_card = "Galaxy32".into();
        let store = store_with(
            &[src, sink],
            &[
                port(50, 5, "capture_5", PortDirection::Output),
                port(60, 6, "playback_3", PortDirection::Input),
                port(61, 6, "monitor_3", PortDirection::Output),
            ],
            &[],
        );
        let aliases = naming.aliases(&store);
        assert_eq!(
            aliases
                .get("alsa_input.pci-0000_6f_00.0.pro-input-0:capture_5")
                .map(String::as_str),
            Some("DAW In 5 · Evo DI 1")
        );
        assert_eq!(
            aliases
                .get("alsa_output.pci-0000_6f_00.0.pro-output-0:playback_3")
                .map(String::as_str),
            Some("DAW Out 3 · Click")
        );
        assert_eq!(aliases.len(), 3);
    }

    #[test]
    fn a_new_derivation_replaces_the_names_and_an_identical_one_is_a_no_op() {
        let naming = PortNaming::default();
        let store = graph("0000_6f_00.0");
        naming.record(&config(), "g", Ok(galaxy_names("Evo DI 1")));
        assert!(!naming.record(&config(), "g", Ok(galaxy_names("Evo DI 1"))));
        assert!(naming.record(&config(), "g", Ok(galaxy_names("Bass DI"))));
        let key = "alsa_input.pci-0000_6f_00.0.multichannel-input:capture_AUX4";
        assert_eq!(
            naming.aliases(&store).get(key).map(String::as_str),
            Some("DAW In 5 · Bass DI")
        );
        // A failed read keeps the last good names and says why.
        assert!(naming.record(&config(), "g", Err("timeout".into())));
        let views = naming.views("galaxy32", &store, &HashMap::new());
        let view = views.first();
        assert_eq!(view.map(|v| v.error.as_str()), Some("timeout"));
        assert_eq!(view.map(|v| v.generation), Some(3));
        assert_eq!(
            naming.aliases(&store).get(key).map(String::as_str),
            Some("DAW In 5 · Bass DI")
        );
    }

    #[test]
    fn views_show_the_users_alias_beside_the_derived_one() {
        let naming = PortNaming::default();
        let store = graph("0000_6f_00.0");
        naming.record(&config(), "g", Ok(galaxy_names("Evo DI 1")));
        let user: HashMap<String, String> = [(
            "alsa_input.pci-0000_6f_00.0.multichannel-input:capture_AUX4".to_owned(),
            "My DI".to_owned(),
        )]
        .into();
        let views = naming.views("", &store, &user);
        let ports = views.first().map(|v| v.ports.clone()).unwrap_or_default();
        let p = ports.iter().find(|p| p.port == "capture_AUX4");
        assert_eq!(
            p.map(|p| (p.derived.as_str(), p.user.as_str())),
            Some(("DAW In 5 · Evo DI 1", "My DI"))
        );
        assert_eq!(views.first().map(|v| v.nodes.len()), Some(2));
    }
}
