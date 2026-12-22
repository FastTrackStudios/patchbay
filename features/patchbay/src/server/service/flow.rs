//! The signal-flow graph and the named sources over it: the skin that
//! gathers what [`crate::server::plan::flow`] joins.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use crate::proto::{
    DanteDevice, DeviceLinkState, DeviceSummary, FlowGraph, PatchbayError, SignalSource,
};
use crate::server::plan::flow::{DeviceFlow, FlowInput, build};

use super::PatchbayBackend;

/// Device kinds the graph reads directly (the `PipeWire` mirror, the
/// Dante scan), not as routers.
const READ_DIRECTLY: [&str; 2] = ["system-audio", "dante"];

impl PatchbayBackend {
    /// The rig as one graph. The Dante scan takes seconds, so the last
    /// one is used (and refreshed behind it once it ages); `rescan` waits
    /// for a new one.
    pub(super) async fn flow_now(&self, rescan: bool) -> Result<FlowGraph, PatchbayError> {
        let mut notes = Vec::new();
        let dante = self.dante_for_flow(rescan, &mut notes).await;
        let devices = self.device_flows(&mut notes).await;
        let mut aliases: HashMap<String, String> = self
            .inner
            .presets
            .aliases()
            .into_iter()
            .map(|a| (a.target, a.alias))
            .collect();
        // Aliases hold ports and nodes alike; only ports are channels.
        aliases.retain(|target, _| target.contains(':'));
        let sources = self.inner.presets.sources();
        let store = self.inner.store.read();
        Ok(build(FlowInput {
            devices: &devices,
            dante: &dante,
            store: &store,
            aliases: &aliases,
            sources,
            notes,
        }))
    }

    async fn dante_for_flow(&self, rescan: bool, notes: &mut Vec<String>) -> Vec<DanteDevice> {
        let last = if rescan {
            None
        } else {
            self.inner.dante.last()
        };
        if let Some(last) = last {
            if last.aged && !self.inner.dante.refreshing.swap(true, Ordering::AcqRel) {
                let this = self.clone();
                tokio::spawn(async move {
                    if let Err(e) = this.inner.dante.network().await {
                        tracing::warn!(error = %e, "background Dante scan failed");
                    }
                    this.inner.dante.refreshing.store(false, Ordering::Release);
                });
            }
            return last.devices;
        }
        match self.inner.dante.network().await {
            Ok(devices) => devices,
            Err(e) => {
                notes.push(format!("the Dante network could not be read: {e}"));
                Vec::new()
            }
        }
    }

    /// Every online router with its family's account of its inside; a
    /// device that can't be read is a note.
    async fn device_flows(&self, notes: &mut Vec<String>) -> Vec<DeviceFlow> {
        let routers: Vec<DeviceSummary> = self
            .inner
            .devices
            .list()
            .into_iter()
            .filter(|d| !READ_DIRECTLY.contains(&d.kind.as_str()))
            .collect();
        let cards: HashMap<String, String> = {
            let store = self.inner.store.read();
            self.inner
                .naming
                .views("", &store, &HashMap::new())
                .into_iter()
                .filter_map(|v| Some((v.device, v.names?.card)))
                .collect()
        };
        let views = futures_util::future::join_all(
            routers
                .iter()
                .filter(|d| d.state == DeviceLinkState::Online)
                .map(|d| async move { (d, self.inner.devices.view(&d.name).await) }),
        )
        .await;
        for d in &routers {
            // Configured but never found is a device this rig may not
            // have; one that was here and left is news.
            if d.state == DeviceLinkState::Offline {
                notes.push(format!(
                    "{} is offline: its routing is missing here",
                    d.name
                ));
            }
        }
        let mut flows = Vec::with_capacity(views.len());
        for (d, view) in views {
            match view {
                Ok(view) => flows.push(DeviceFlow {
                    topology: self.inner.families.topology(&d.kind, &view),
                    card: cards.get(&d.name).cloned().unwrap_or_default(),
                    names: self.inner.presets.channel_names(&d.name),
                    view,
                }),
                Err(e) => notes.push(format!("{} could not be read: {e}", d.name)),
            }
        }
        flows
    }

    pub(super) fn source_save(&self, source: SignalSource) -> Result<SignalSource, PatchbayError> {
        let source = checked(source)?;
        self.inner.presets.save_source(source.clone());
        Ok(source)
    }

    pub(super) fn source_delete(&self, name: &str) -> Result<(), PatchbayError> {
        if self.inner.presets.delete_source(name.trim()) {
            Ok(())
        } else {
            Err(PatchbayError::not_found("source", &name))
        }
    }
}

/// A source as it is stored: trimmed, each channel once.
fn checked(source: SignalSource) -> Result<SignalSource, PatchbayError> {
    let name = source.name.trim().to_owned();
    if name.is_empty() {
        return Err(PatchbayError::device(
            "invalid_value",
            "a source needs a name",
        ));
    }
    let mut members = source.members;
    for m in &mut members {
        m.point = m.point.trim().to_owned();
        m.role = m.role.trim().to_owned();
    }
    members.retain(|m| !m.point.is_empty());
    let mut seen = std::collections::HashSet::new();
    members.retain(|m| seen.insert(m.point.to_lowercase()));
    Ok(SignalSource {
        name,
        color: source
            .color
            .checked_rem(SignalSource::COLORS)
            .unwrap_or_default(),
        members,
    })
}

#[cfg(test)]
mod tests {
    use super::checked;
    use crate::proto::{SignalSource, SourceMember};

    #[test]
    fn a_source_holds_each_channel_once() {
        let member = |role: &str, point: &str| SourceMember {
            role: role.into(),
            point: point.into(),
        };
        let saved = checked(SignalSource {
            name: " Acoustic guitar ".into(),
            color: 11,
            members: vec![
                member("Mic L", "galaxy32/ADAT_IN0:3"),
                member("again", " Galaxy32/adat_in0:3 "),
                member("DI", ""),
            ],
        })
        .expect("named");
        assert_eq!(saved.name, "Acoustic guitar");
        assert_eq!(saved.color, 3);
        assert_eq!(saved.members, vec![member("Mic L", "galaxy32/ADAT_IN0:3")]);
        assert!(checked(SignalSource::default()).is_err());
    }
}
