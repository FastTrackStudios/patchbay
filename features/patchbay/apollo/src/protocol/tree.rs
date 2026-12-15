//! The engine's control tree, as `get <path>?recursive=1` returns it.
//!
//! A node is `{"properties": {Name: Prop, …}, "children": {key: node,
//! …}}`. A property describes itself: `type` (`string`, `int`, `int64`,
//! `float`, `bool`), `value`, and optionally `values` (the choices),
//! `min`/`max`, `default`, `readonly` and `enabled` (a control the
//! hardware doesn't offer right now, e.g. +48V on a Dante input).

use std::collections::BTreeMap;

use serde_json::Value;

/// One choice of an enumerated property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What goes on the wire (`"Dante"`, `48000`).
    pub value: Value,
    /// What a panel shows (`"48 kHz"`; the value itself when the engine
    /// gives no label).
    pub label: String,
    /// Whether the engine offers it right now.
    pub enabled: bool,
}

/// One property of a node.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Prop {
    /// `type`: `string`, `int`, `int64`, `float`, `bool`.
    pub ty: String,
    /// `value`, when it has one.
    pub value: Option<Value>,
    /// `values`: the choices of an enumerated property.
    pub choices: Option<Vec<Choice>>,
    /// `min`.
    pub min: Option<f64>,
    /// `max`.
    pub max: Option<f64>,
    /// `readonly: true`.
    pub readonly: bool,
    /// `enabled`, when given.
    pub enabled: Option<bool>,
}

/// One node.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Node {
    /// Its properties, by name.
    pub properties: BTreeMap<String, Prop>,
    /// Its children, in order (numeric keys numerically).
    pub children: Vec<(String, Self)>,
}

fn label_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn choice(item: &Value) -> Option<Choice> {
    match item {
        Value::Object(o) => {
            // File/folder lists (sessions, presets) and undo entries
            // are not choices.
            if o.contains_key("type") {
                return None;
            }
            let value = o.get("value")?.clone();
            let label = o
                .get("string")
                .and_then(Value::as_str)
                .map_or_else(|| label_of(&value), str::to_owned);
            Some(Choice {
                value,
                label,
                enabled: o.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            })
        }
        Value::Null => None,
        scalar => Some(Choice {
            value: scalar.clone(),
            label: label_of(scalar),
            enabled: true,
        }),
    }
}

impl Prop {
    /// Parse a property description; `None` when it isn't an object.
    #[must_use]
    pub fn from_json(v: &Value) -> Option<Self> {
        let o = v.as_object()?;
        let choices = o.get("values").and_then(Value::as_array).and_then(|items| {
            let parsed: Option<Vec<Choice>> = items.iter().map(choice).collect();
            parsed.filter(|c| !c.is_empty())
        });
        Some(Self {
            ty: o
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            value: o.get("value").cloned(),
            choices,
            min: o.get("min").and_then(Value::as_f64),
            max: o.get("max").and_then(Value::as_f64),
            readonly: o.get("readonly").and_then(Value::as_bool).unwrap_or(false),
            enabled: o.get("enabled").and_then(Value::as_bool),
        })
    }

    /// The value as text.
    #[must_use]
    pub fn str(&self) -> Option<&str> {
        self.value.as_ref().and_then(Value::as_str)
    }

    /// The value as a boolean.
    #[must_use]
    pub fn bool(&self) -> Option<bool> {
        self.value.as_ref().and_then(Value::as_bool)
    }

    /// The value as a number.
    #[must_use]
    pub fn f64(&self) -> Option<f64> {
        self.value.as_ref().and_then(Value::as_f64)
    }

    /// The value as an integer.
    #[must_use]
    pub fn i64(&self) -> Option<i64> {
        self.value.as_ref().and_then(Value::as_i64)
    }
}

impl Node {
    /// Parse a node (`{"properties":…,"children":…}`); anything that
    /// isn't an object is an empty node.
    #[must_use]
    pub fn from_json(v: &Value) -> Self {
        let properties = v
            .get("properties")
            .and_then(Value::as_object)
            .map(|props| {
                props
                    .iter()
                    .filter_map(|(k, p)| Prop::from_json(p).map(|p| (k.clone(), p)))
                    .collect()
            })
            .unwrap_or_default();
        let mut children: Vec<(String, Self)> = v
            .get("children")
            .and_then(Value::as_object)
            .map(|kids| {
                kids.iter()
                    .map(|(k, n)| (k.clone(), Self::from_json(n)))
                    .collect()
            })
            .unwrap_or_default();
        children.sort_by(
            |(a, _), (b, _)| match (a.parse::<u64>(), b.parse::<u64>()) {
                (Ok(x), Ok(y)) => x.cmp(&y),
                _ => a.cmp(b),
            },
        );
        Self {
            properties,
            children,
        }
    }

    /// A property by name.
    #[must_use]
    pub fn prop(&self, name: &str) -> Option<&Prop> {
        self.properties.get(name)
    }

    /// A child by key.
    #[must_use]
    pub fn child(&self, key: &str) -> Option<&Self> {
        self.children.iter().find(|(k, _)| k == key).map(|(_, n)| n)
    }

    /// The node at a relative slash path (`devices/0/inputs`).
    #[must_use]
    pub fn at(&self, path: &str) -> Option<&Self> {
        path.split('/')
            .filter(|s| !s.is_empty())
            .try_fold(self, |n, seg| n.child(seg))
    }

    /// The numbered children (`0`, `1`, …) with their index.
    pub fn indexed(&self) -> impl Iterator<Item = (u32, &Self)> {
        self.children
            .iter()
            .filter_map(|(k, n)| k.parse::<u32>().ok().map(|i| (i, n)))
    }

    /// The child keys.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.children.iter().map(|(k, _)| k.as_str())
    }
}
