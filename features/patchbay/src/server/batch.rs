//! The batch document `patchbay apply` reads: a list of [`ChangeOp`]s
//! and an optional label, written as JSON or styx.
//!
//! JSON, either a bare list of ops or an object:
//!
//! ```json
//! { "label": "soundcheck",
//!   "ops": [
//!     {"op": "connect", "link": {"output_node": "REAPER", "output_port": "out1",
//!                                "input_node": "TF", "input_port": "in1"}},
//!     {"op": "set_device_param", "device": "galaxy32", "path": "mixer/1/level",
//!      "value": {"type": "text", "value": "-6 dB"}}
//!   ] }
//! ```
//!
//! A device param value may be written as text in the form `patchbay
//! device set` takes (`-6 dB`, `on`, `L`); the planner reads it as the
//! param's kind.
//!
//! styx, the same document in the config's language (ops are tagged
//! by their Rust variant name, and a key needs a space before its
//! `{`):
//!
//! ```styx
//! label soundcheck
//! ops (
//!   @Connect{link {output_node REAPER, output_port out1, input_node TF, input_port in1}}
//!   @ForceQuantum{frames 128}
//! )
//! ```

use facet::Facet;

use crate::proto::{ChangeOp, ChangeRequest};

/// The styx form of a batch document.
#[derive(Debug, Facet)]
struct Doc {
    #[facet(default)]
    label: String,
    ops: Vec<ChangeOp>,
}

/// The JSON object form.
#[derive(serde::Deserialize)]
struct JsonDoc {
    #[serde(default)]
    label: String,
    ops: Vec<ChangeOp>,
}

/// Parse a batch document (JSON when it starts with `{` or `[`, styx
/// otherwise) into a request with no origin set.
///
/// # Errors
///
/// The parser's message, saying which form it was read as.
pub fn parse_batch(text: &str) -> Result<ChangeRequest, String> {
    let trimmed = text.trim_start();
    let (label, ops) = if trimmed.starts_with('[') {
        let ops: Vec<ChangeOp> =
            serde_json::from_str(text).map_err(|e| format!("batch (JSON list): {e}"))?;
        (String::new(), ops)
    } else if trimmed.starts_with('{') {
        let doc: JsonDoc = serde_json::from_str(text).map_err(|e| format!("batch (JSON): {e}"))?;
        (doc.label, doc.ops)
    } else {
        let doc: Doc = facet_styx::from_str(text).map_err(|e| format!("batch (styx): {e:?}"))?;
        (doc.label, doc.ops)
    };
    if ops.is_empty() {
        return Err("the batch has no ops".to_owned());
    }
    Ok(ChangeRequest {
        ops,
        label,
        ..ChangeRequest::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{DeviceParamValue, PresetLink};

    fn link() -> PresetLink {
        PresetLink {
            output_node: "REAPER".into(),
            output_port: "out1".into(),
            input_node: "TF".into(),
            input_port: "in1".into(),
        }
    }

    #[test]
    fn reads_a_json_object_and_a_bare_list() {
        let obj = parse_batch(
            r#"{"label":"soundcheck","ops":[
                {"op":"connect","link":{"output_node":"REAPER","output_port":"out1","input_node":"TF","input_port":"in1"}},
                {"op":"set_device_param","device":"galaxy32","path":"mixer/1/level","value":{"type":"text","value":"-6 dB"}}
            ]}"#,
        )
        .expect("valid");
        assert_eq!(obj.label, "soundcheck");
        assert_eq!(obj.ops[0], ChangeOp::Connect { link: link() });
        assert_eq!(
            obj.ops[1],
            ChangeOp::SetDeviceParam {
                device: "galaxy32".into(),
                path: "mixer/1/level".into(),
                value: DeviceParamValue::Text("-6 dB".into()),
            }
        );
        let list = parse_batch(r#"[{"op":"force_quantum","frames":128}]"#).expect("valid");
        assert_eq!(list.ops, vec![ChangeOp::ForceQuantum { frames: 128 }]);
    }

    #[test]
    fn reads_styx() {
        let req = parse_batch(
            "label soundcheck\nops (\n  @Connect{link {output_node REAPER, output_port out1, input_node TF, input_port in1}}\n  @ForceQuantum{frames 128}\n)\n",
        )
        .expect("valid styx");
        assert_eq!(req.label, "soundcheck");
        assert_eq!(
            req.ops,
            vec![
                ChangeOp::Connect { link: link() },
                ChangeOp::ForceQuantum { frames: 128 }
            ]
        );
    }

    #[test]
    fn an_empty_or_broken_batch_says_why() {
        assert_eq!(parse_batch("[]").unwrap_err(), "the batch has no ops");
        assert!(
            parse_batch("{\"ops\": [{\"op\": \"nope\"}]}")
                .unwrap_err()
                .starts_with("batch (JSON):")
        );
    }
}
