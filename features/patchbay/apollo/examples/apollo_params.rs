//! Every param of one Apollo unit, through the same adapter the engine
//! uses, without an engine: list them, read one, write one.
//!
//! ```bash
//! cargo run -p patchbay-apollo --features server --example apollo_params -- 127.0.0.1:4810 list [prefix]
//! cargo run -p patchbay-apollo --features server --example apollo_params -- 127.0.0.1:4810 ua [prefix]   # path → UA property
//! cargo run -p patchbay-apollo --features server --example apollo_params -- 127.0.0.1:4710 get input/1/preamp/gain
//! cargo run -p patchbay-apollo --features server --example apollo_params -- 127.0.0.1:4710 set input/22/pan 0.5
//! ```
//!
//! `list` and `get` send only `get` and `subscribe`. `set` writes one
//! non-disruptive param and prints what the engine read back; it refuses
//! preamp gain, pad and +48V outright (a jump in gain is loud, phantom
//! can harm a ribbon mic): try those in person, at the desk.
#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::net::SocketAddr;

use patchbay::device::{DeviceAdapter, Param, ParamKind, ParamValue};
use patchbay_apollo::ApolloAdapter;

/// Preamp controls this tool never writes.
const HANDS_OFF: &[&str] = &["/preamp/gain", "/preamp/pad", "/preamp/phantom"];

fn line(p: &Param) -> String {
    let flags = match (p.writable, p.disruptive) {
        (false, _) => "ro",
        (true, true) => "rw DISRUPTIVE",
        (true, false) => "rw",
    };
    format!(
        "{:<48} {:<24} {:<6} {flags:<13} {}",
        p.path,
        shown(&p.value, &p.kind),
        kind_name(&p.kind),
        p.label
    )
}

const fn kind_name(k: &ParamKind) -> &'static str {
    match k {
        ParamKind::Level { .. } => "level",
        ParamKind::Pan => "pan",
        ParamKind::Toggle => "toggle",
        ParamKind::Enum { .. } => "enum",
        ParamKind::Int { .. } => "int",
        ParamKind::Text => "text",
    }
}

fn shown(v: &ParamValue, k: &ParamKind) -> String {
    match (v, k) {
        (ParamValue::Level(db), _) => format!("{db:.1} dB"),
        (ParamValue::Pan(x), _) => format!("{x:+.2}"),
        (ParamValue::Toggle(b), _) => if *b { "on" } else { "off" }.to_owned(),
        (ParamValue::Enum(i), ParamKind::Enum { options }) => usize::try_from(*i)
            .ok()
            .and_then(|i| options.get(i))
            .map_or_else(|| format!("#{i}"), |o| format!("{o} (#{i})")),
        (ParamValue::Int(n), _) => n.to_string(),
        (ParamValue::Text(t), _) => {
            let t: String = t.chars().take(22).collect();
            format!("{t:?}")
        }
        (v, _) => format!("{v:?}"),
    }
}

/// A value typed for `kind`, as `patchbay device set` reads it.
fn parse(kind: &ParamKind, s: &str) -> Result<ParamValue, String> {
    let number = || s.parse::<f64>().map_err(|e| format!("{s:?}: {e}"));
    Ok(match kind {
        ParamKind::Level { .. } => ParamValue::Level(number()?),
        ParamKind::Pan => ParamValue::Pan(number()?),
        ParamKind::Toggle => ParamValue::Toggle(matches!(s, "on" | "true" | "1")),
        ParamKind::Enum { options } => {
            let i = options
                .iter()
                .position(|o| o.eq_ignore_ascii_case(s))
                .ok_or_else(|| format!("{s:?} is not one of {options:?}"))?;
            ParamValue::Enum(u32::try_from(i).map_err(|e| e.to_string())?)
        }
        ParamKind::Int { .. } => ParamValue::Int(s.parse().map_err(|e| format!("{s:?}: {e}"))?),
        ParamKind::Text => ParamValue::Text(s.to_owned()),
    })
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(addr), Some(verb)) = (
        args.first().and_then(|a| a.parse::<SocketAddr>().ok()),
        args.get(1),
    ) else {
        eprintln!(
            "usage: apollo_params <addr> list [prefix] | ua [prefix] | get <path> | set <path> <value>"
        );
        std::process::exit(2);
    };
    let adapter = match ApolloAdapter::connect(addr).await {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{addr}: {e}");
            std::process::exit(1);
        }
    };
    let snap = adapter.cached_snapshot();
    let find = |path: &str| snap.params.iter().find(|p| p.path == path).cloned();
    match (verb.as_str(), args.get(2), args.get(3)) {
        ("list", prefix, _) => {
            let prefix = prefix.map_or("", String::as_str);
            let shown: Vec<&Param> = snap
                .params
                .iter()
                .filter(|p| p.path.starts_with(prefix))
                .collect();
            for p in &shown {
                println!("{}", line(p));
            }
            println!("({} param(s))", shown.len());
        }
        ("ua", prefix, _) => {
            let prefix = prefix.map_or("", String::as_str);
            for p in snap.params.iter().filter(|p| p.path.starts_with(prefix)) {
                let ua = adapter.ua_path(&p.path).unwrap_or_default();
                println!("{:<48} {ua}", p.path);
            }
        }
        ("get", Some(path), _) => match find(path) {
            Some(p) => println!("{}", line(&p)),
            None => eprintln!("no param {path}"),
        },
        ("set", Some(path), Some(value)) => {
            if HANDS_OFF.iter().any(|h| path.ends_with(h)) {
                eprintln!(
                    "{path}: not written from here (preamp gain, pad and +48V are tested in person)"
                );
                std::process::exit(2);
            }
            let Some(before) = find(path) else {
                eprintln!("no param {path}");
                std::process::exit(1);
            };
            let v = match parse(&before.kind, value) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{path}: {e}");
                    std::process::exit(2);
                }
            };
            let result = adapter.set_param(path, v).await;
            let after = adapter.cached_snapshot();
            let now = after.params.iter().find(|p| p.path == *path);
            println!(
                "{path}: {} -> {} ({})",
                shown(&before.value, &before.kind),
                now.map_or_else(|| "?".to_owned(), |p| shown(&p.value, &p.kind)),
                result.map_or_else(|e| format!("error: {e}"), |()| "read back".to_owned())
            );
        }
        _ => {
            eprintln!(
                "usage: apollo_params <addr> list [prefix] | ua [prefix] | get <path> | set <path> <value>"
            );
            std::process::exit(2);
        }
    }
}
