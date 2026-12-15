//! An in-process fake UA Mixer Engine on a loopback port, serving a tree
//! captured from a real engine (`tests/fixtures/apollo/*.json`): `get`
//! (with `?recursive=1`), `set …/value`, `subscribe`, `unsubscribe`, the
//! values an engine volunteers on connect, and a log of every command.
//! Shared by the tests (`mod common;`).
#![allow(
    dead_code,
    unreachable_pub,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::missing_panics_doc
)]

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, broadcast, mpsc};

/// UA's own Mixer Engine 11.8.1 (macOS): an Apollo x16D (online) and an
/// Apollo x4 Gen 2 (offline), plug-ins and presets trimmed.
pub const UA_X16D_X4: &str = include_str!("../fixtures/apollo/ua_engine_x16d_x4g2.json");
/// open-apollo's daemon with an Apollo Twin X.
pub const OA_TWINX: &str = include_str!("../fixtures/apollo/open_apollo_twinx.json");
/// open-apollo's daemon with an Apollo x16D.
pub const OA_X16D: &str = include_str!("../fixtures/apollo/open_apollo_x16d.json");

pub struct Conn {
    pub tx: mpsc::UnboundedSender<Vec<u8>>,
    pub subs: HashSet<String>,
}

pub struct FakeState {
    pub tree: Value,
    /// Every command received, in order.
    pub log: Vec<String>,
    pub connections: usize,
    pub conns: HashMap<usize, Conn>,
    /// Value paths whose `set` the engine ignores (it holds its value).
    pub hold: HashSet<String>,
}

fn frame(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec(v).unwrap();
    b.push(0);
    b
}

/// The node or property object at `path` (no `/value`), and whether it
/// is a property.
fn resolve<'a>(tree: &'a Value, path: &str) -> Option<(&'a Value, bool)> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut node = tree;
    for (i, seg) in segs.iter().enumerate() {
        if let Some(child) = node.get("children").and_then(|c| c.get(*seg)) {
            node = child;
        } else if i + 1 == segs.len()
            && let Some(p) = node.get("properties").and_then(|p| p.get(*seg))
        {
            return Some((p, true));
        } else {
            return None;
        }
    }
    Some((node, false))
}

fn resolve_mut<'a>(tree: &'a mut Value, property: &str) -> Option<&'a mut Value> {
    let segs: Vec<&str> = property.split('/').filter(|s| !s.is_empty()).collect();
    let (last, parents) = segs.split_last()?;
    let mut node = tree;
    for seg in parents {
        node = node.get_mut("children")?.get_mut(*seg)?;
    }
    node.get_mut("properties")?.get_mut(*last)
}

fn shallow(node: &Value) -> Value {
    let mut out = serde_json::Map::new();
    if let Some(p) = node.get("properties") {
        out.insert("properties".into(), p.clone());
    }
    if let Some(c) = node.get("children").and_then(Value::as_object) {
        let kids: serde_json::Map<String, Value> =
            c.keys().map(|k| (k.clone(), json!({}))).collect();
        out.insert("children".into(), Value::Object(kids));
    }
    Value::Object(out)
}

impl FakeState {
    pub fn value(&self, value_path: &str) -> Option<Value> {
        let prop = value_path.strip_suffix("/value").unwrap_or(value_path);
        resolve(&self.tree, prop).and_then(|(p, is_prop)| {
            is_prop.then(|| p.get("value").cloned().unwrap_or(Value::Null))
        })
    }

    /// Sets the engine received, as `(path, value text)`.
    pub fn sets(&self) -> Vec<String> {
        self.log
            .iter()
            .filter(|l| l.starts_with("set "))
            .cloned()
            .collect()
    }

    fn send(&self, conn: usize, v: &Value) {
        if let Some(c) = self.conns.get(&conn) {
            let _ = c.tx.send(frame(v));
        }
    }

    /// Change a value and tell every subscriber but `except`.
    pub fn change(&mut self, value_path: &str, v: &Value, except: Option<usize>) -> bool {
        let prop = value_path
            .strip_suffix("/value")
            .unwrap_or(value_path)
            .to_owned();
        let Some(p) = resolve_mut(&mut self.tree, &prop) else {
            return false;
        };
        p["value"] = v.clone();
        let vp = format!("{prop}/value");
        let msg = json!({"path": vp, "data": v});
        for (id, c) in &self.conns {
            if Some(*id) != except && (c.subs.contains(&vp) || c.subs.contains(&prop)) {
                let _ = c.tx.send(frame(&msg));
            }
        }
        true
    }

    fn handle(&mut self, conn: usize, text: &str) {
        self.log.push(text.to_owned());
        let (verb, rest) = text.split_once(' ').unwrap_or((text, ""));
        match verb {
            "get" => {
                let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
                let recursive = query.contains("recursive=1");
                let reply = if let Some(prop) = path.strip_suffix("/value") {
                    match resolve(&self.tree, prop) {
                        Some((p, true)) => Some(p.get("value").cloned().unwrap_or(Value::Null)),
                        _ => None,
                    }
                } else {
                    match resolve(&self.tree, path) {
                        Some((p, true)) => Some(p.clone()),
                        Some((n, false)) if recursive => Some(n.clone()),
                        Some((n, false)) => Some(shallow(n)),
                        None => None,
                    }
                };
                let msg = match reply {
                    Some(data) if recursive => {
                        json!({"path": path, "parameters": {"recursive": 1}, "data": data})
                    }
                    Some(data) => json!({"path": path, "data": data}),
                    None => json!({"path": path, "error": "Unable to resolve path for get."}),
                };
                self.send(conn, &msg);
            }
            "set" => {
                let (path, raw) = rest.split_once(' ').unwrap_or((rest, ""));
                let v: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
                let readonly = path
                    .strip_suffix("/value")
                    .and_then(|p| resolve(&self.tree, p))
                    .is_some_and(|(p, _)| p.get("readonly") == Some(&Value::Bool(true)));
                if self.hold.contains(path) || readonly {
                    return;
                }
                if !self.change(path, &v, Some(conn)) {
                    self.send(
                        conn,
                        &json!({"path": path, "error": "Unable to resolve path for set."}),
                    );
                }
            }
            "subscribe" => {
                let path = rest.split('?').next().unwrap_or(rest).to_owned();
                if let Some(c) = self.conns.get_mut(&conn) {
                    c.subs.insert(path.clone());
                }
                if let Some(v) = self.value(&path) {
                    let vp = if path.ends_with("/value") {
                        path
                    } else {
                        format!("{path}/value")
                    };
                    self.send(conn, &json!({"path": vp, "data": v}));
                }
            }
            "unsubscribe" => {
                if let Some(c) = self.conns.get_mut(&conn) {
                    c.subs.remove(rest);
                }
            }
            _ => {}
        }
    }
}

pub struct Fake {
    pub addr: SocketAddr,
    pub state: Arc<Mutex<FakeState>>,
    kick: broadcast::Sender<()>,
}

impl Fake {
    /// A fake engine serving `fixture` (a recursive `get /`'s `data`).
    pub async fn start(fixture: &str) -> Self {
        let tree: Value = serde_json::from_str(fixture).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(FakeState {
            tree,
            log: Vec::new(),
            connections: 0,
            conns: HashMap::new(),
            hold: HashSet::new(),
        }));
        let (kick, _) = broadcast::channel(4);
        let st = Arc::clone(&state);
        let kick2 = kick.clone();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
                let id = {
                    let mut s = st.lock().await;
                    s.connections += 1;
                    let id = s.connections;
                    s.conns.insert(
                        id,
                        Conn {
                            tx: tx.clone(),
                            subs: HashSet::new(),
                        },
                    );
                    id
                };
                // What an engine volunteers on connect.
                for (p, v) in [
                    ("/initialized/value", json!(true)),
                    ("/initialized_percent/value", json!(100.0)),
                    ("/devices/0/DeviceOnline/value", json!(true)),
                ] {
                    let _ = tx.send(frame(&json!({"path": p, "data": v})));
                }
                let st = Arc::clone(&st);
                let mut kicked = kick2.subscribe();
                tokio::spawn(async move {
                    let (mut rd, mut wr) = sock.into_split();
                    let writer = tokio::spawn(async move {
                        while let Some(b) = rx.recv().await {
                            if wr.write_all(&b).await.is_err() {
                                break;
                            }
                        }
                    });
                    let mut buf = Vec::new();
                    let mut chunk = vec![0u8; 8192];
                    loop {
                        tokio::select! {
                            _ = kicked.recv() => break,
                            n = rd.read(&mut chunk) => {
                                let Ok(n) = n else { break };
                                if n == 0 { break; }
                                buf.extend_from_slice(&chunk[..n]);
                                while let Some(end) = buf.iter().position(|b| *b == 0) {
                                    let msg: Vec<u8> = buf.drain(..=end).collect();
                                    let text = String::from_utf8_lossy(&msg[..msg.len() - 1]).to_string();
                                    st.lock().await.handle(id, &text);
                                }
                            }
                        }
                    }
                    st.lock().await.conns.remove(&id);
                    writer.abort();
                });
            }
        });
        Self { addr, state, kick }
    }

    /// Drop every connection.
    pub fn kick(&self) {
        let _ = self.kick.send(());
    }

    /// Another client changes `value_path`.
    pub async fn change(&self, value_path: &str, v: Value) {
        assert!(self.state.lock().await.change(value_path, &v, None));
    }
}
