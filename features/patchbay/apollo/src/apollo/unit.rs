//! Which Apollo a tree describes: name, model, serial, stable identity.

use patchbay::device::DeviceId;

use crate::protocol::tree::{Node, Prop};

/// The vendor segment of every Apollo's [`DeviceId`].
pub const VENDOR_ID: &str = "uaudio";

/// The vendor as patchbay shows it.
pub const VENDOR: &str = "Universal Audio";

/// One unit an engine serves (`/devices/<index>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    /// Its index under `/devices`.
    pub index: u32,
    /// `DeviceName`: what the owner called it (`Apollo x16D` by default;
    /// Console's DEVICE NAME setting renames it).
    pub name: String,
    /// `DeviceTypeID`: the model (`Apollo x16D`, `Apollo Twin X`).
    pub model: String,
    /// The hardware serial, when the engine reports one.
    pub serial: Option<String>,
    /// `DeviceHwID`, when it looks like a real hardware id (UA's engine;
    /// open-apollo reports `1` for every unit).
    pub hw_id: Option<i64>,
    /// `DeviceOnline`.
    pub online: bool,
    /// `MultiUnitOrder` (0 = the first unit of a multi-unit rig).
    pub order: Option<i64>,
    /// The engine's `Version` (UA's software version it speaks for).
    pub engine_version: Option<String>,
}

/// A serial the engine means: open-apollo says `N/A`.
fn real_serial(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty() && !s.eq_ignore_ascii_case("n/a") && s != "0").then(|| s.to_owned())
}

/// `Apollo x16D` → `apollo-x16d`.
#[must_use]
pub fn model_slug(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    for c in model.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "apollo".to_owned()
    } else {
        out
    }
}

impl Unit {
    /// Read a unit off the root's properties and its device node.
    ///
    /// The serial is the device's own `SerialNumber` when it has one, else
    /// the root's when the engine serves only this unit (UA's engine puts
    /// it at the root; with several units it is ambiguous, so it is not
    /// used).
    #[must_use]
    pub fn read(root: &Node, index: u32, device: &Node, units_in_engine: usize) -> Self {
        let text = |n: &Node, k: &str| n.prop(k).and_then(Prop::str).map(str::to_owned);
        let name = text(device, "DeviceName").unwrap_or_default();
        let model = text(device, "DeviceTypeID")
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| name.clone());
        let serial = text(device, "SerialNumber")
            .and_then(|s| real_serial(&s))
            .or_else(|| {
                (units_in_engine == 1)
                    .then(|| text(root, "SerialNumber"))
                    .flatten()
                    .and_then(|s| real_serial(&s))
            });
        let hw_id = device
            .prop("DeviceHwID")
            .and_then(Prop::i64)
            .filter(|id| *id != 0 && *id != 1);
        Self {
            index,
            name,
            model,
            serial,
            hw_id,
            online: device
                .prop("DeviceOnline")
                .and_then(Prop::bool)
                .unwrap_or(false),
            order: device.prop("MultiUnitOrder").and_then(Prop::i64),
            engine_version: text(root, "Version"),
        }
    }

    /// What tells this unit from another: the serial, else the hardware
    /// id, else nothing (open-apollo reports neither).
    #[must_use]
    pub fn hardware_key(&self) -> Option<String> {
        self.serial
            .clone()
            .or_else(|| self.hw_id.map(|id| format!("hw{id}")))
    }

    /// What a family remembers the unit by between connects: the
    /// hardware key, else model and name (open-apollo: one daemon per
    /// unit, and the daemons can swap ports after a driver reload).
    #[must_use]
    pub fn unit_key(&self) -> String {
        // The model is part of the key: open-apollo reports hw id 1 for every
        // unit, so a Twin X and an x16D would otherwise share `hw1`.
        let slug = model_slug(&self.model);
        match self.hardware_key() {
            Some(hw) => format!("{slug}/{hw}"),
            None => format!("{slug}/{}", self.name),
        }
    }

    /// Whether `wanted` (a config `serial`) names this unit: its serial,
    /// hardware key, unit key, name or model, case-insensitively.
    #[must_use]
    pub fn matches(&self, wanted: &str) -> bool {
        let w = wanted.trim();
        if w.is_empty() {
            return true;
        }
        let eq = |s: &str| s.eq_ignore_ascii_case(w);
        self.serial.as_deref().is_some_and(eq)
            || self.hardware_key().as_deref().is_some_and(eq)
            || eq(&self.unit_key())
            || eq(&self.name)
            || eq(&self.model)
            || eq(&model_slug(&self.model))
    }

    /// `uaudio:<model>:<serial>`; without a hardware key, `fallback` (the
    /// config entry's name) stands in for the serial, as the Yamaha TF
    /// does.
    #[must_use]
    pub fn device_id(&self, fallback: &str) -> DeviceId {
        let serial = self.hardware_key().unwrap_or_else(|| fallback.to_owned());
        DeviceId::from_parts(VENDOR_ID, &model_slug(&self.model), &serial)
    }
}
