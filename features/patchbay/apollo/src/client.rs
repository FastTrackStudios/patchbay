//! Async client: one TCP connection to a UA Mixer Engine.
//!
//! - **Reader task.** NUL framing ([`Decoder`]), then each message either
//!   answers the oldest pending request for its path or goes out on a
//!   broadcast ([`ClientEvent::Push`]): subscription pushes, the values
//!   an engine volunteers on connect (`/initialized`, `/ClockLocked`, …).
//! - **Correlation.** Messages carry no request id. A reply carries the
//!   path it answers, without the query string, and the engine answers
//!   in order, so pending requests are a FIFO per path. A request that
//!   timed out stays in its queue until a late reply takes it (skipped
//!   once its caller has gone), so later requests stay aligned. A push
//!   on a path with a `get` pending answers that `get` (it is as current
//!   as the reply, which then arrives as a push); the adapter waits for
//!   the values its `subscribe`s bring before it reads, so a flood of old
//!   values can't answer a read-back.
//! - **Order.** Every message gets a sequence number as it is read, so
//!   an owner applying pushes on another task can tell a stale push (one
//!   the engine sent before a reply it has already applied) from a fresh
//!   one ([`Client::request_seq`], [`ClientEvent::Push`]).
//! - **Writes are fire-and-forget.** A `set` without a `func_id` gets no
//!   reply from either engine; confirmation is a read-back, which is the
//!   adapter's job.
//! - **No reconnect here.** When the socket closes the client says
//!   [`ClientEvent::Closed`] and every request fails with
//!   [`ApolloError::Closed`]; the hub's supervisor drops the adapter and
//!   connects again through the family, which finds the unit afresh (an
//!   open-apollo daemon can move port after a driver reload).

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;

use crate::error::{ApolloError, Result};
use crate::protocol::command::{Command, value_path};
use crate::protocol::framing::Decoder;
use crate::protocol::message::{Body, Message};
use crate::protocol::tree::Node;

/// The engine's control port (the first unit's, on open-apollo).
pub const ENGINE_PORT: u16 = 4710;

/// open-apollo runs one daemon per Apollo: unit `n` listens on
/// `ENGINE_PORT + n * PORT_STRIDE` (4710, 4810, …).
pub const PORT_STRIDE: u16 = 100;

/// Connection tuning.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// How long a request waits for its reply.
    pub request_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(2),
            // A whole-tree read of UA's engine (with its plug-in
            // catalogue) is several MB.
            request_timeout: Duration::from_secs(5),
        }
    }
}

/// Something the engine said that no request was waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    /// A value: a subscription push, or a value the engine volunteers.
    Push {
        /// Its path (`…/FaderLevel/value`).
        path: String,
        /// The value.
        data: Value,
        /// Its place in the order the engine sent everything in.
        seq: u64,
    },
    /// The connection closed.
    Closed,
}

type Waiter = oneshot::Sender<Result<(Value, u64)>>;

struct Shared {
    pending: Mutex<HashMap<String, VecDeque<Waiter>>>,
    events: broadcast::Sender<ClientEvent>,
    closed: AtomicBool,
    seq: AtomicU64,
}

impl Shared {
    fn dispatch(&self, msg: Message) {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let waiter = {
            let mut pending = self.pending.lock();
            let mut found = None;
            if let Some(queue) = pending.get_mut(&msg.path) {
                while let Some(w) = queue.pop_front() {
                    if !w.is_closed() {
                        found = Some(w);
                        break;
                    }
                }
                if queue.is_empty() {
                    pending.remove(&msg.path);
                }
            }
            found
        };
        match (waiter, msg.body) {
            (Some(w), Body::Data(data)) => {
                let _ = w.send(Ok((data, seq)));
            }
            (Some(w), Body::Error(reason)) => {
                let _ = w.send(Err(ApolloError::Refused {
                    path: msg.path,
                    reason,
                }));
            }
            (None, Body::Data(data)) => {
                let _ = self.events.send(ClientEvent::Push {
                    path: msg.path,
                    data,
                    seq,
                });
            }
            (None, Body::Error(reason)) => {
                tracing::debug!(path = %msg.path, %reason, "apollo: engine error with no request waiting");
            }
        }
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        // Dropping the waiters fails their requests with `Closed`.
        self.pending.lock().clear();
        let _ = self.events.send(ClientEvent::Closed);
    }
}

struct Inner {
    addr: SocketAddr,
    opts: ClientOptions,
    shared: Arc<Shared>,
    writer: tokio::sync::Mutex<OwnedWriteHalf>,
    reader: JoinHandle<()>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// One connection to a UA Mixer Engine. Cheap to clone; the connection
/// closes when the last clone goes.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("addr", &self.inner.addr)
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

async fn read_loop(mut rd: OwnedReadHalf, shared: Arc<Shared>) {
    let mut decoder = Decoder::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match rd.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                tracing::debug!(error = %e, "apollo: read failed");
                break;
            }
        };
        let texts = match decoder.feed(buf.get(..n).unwrap_or_default()) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = %e, "apollo: undecodable stream; closing");
                break;
            }
        };
        for text in texts {
            match Message::parse(&text) {
                Ok(msgs) => msgs.into_iter().for_each(|m| shared.dispatch(m)),
                Err(e) => tracing::debug!(error = %e, "apollo: unparseable message skipped"),
            }
        }
    }
    shared.close();
}

impl Client {
    /// Connect with default options.
    ///
    /// # Errors
    /// The connect failed or timed out.
    pub async fn connect(addr: SocketAddr) -> Result<Self> {
        Self::connect_with(addr, ClientOptions::default()).await
    }

    /// Connect. Sends nothing: the engine speaks first (a few values on
    /// connect), and every command after is the caller's.
    ///
    /// # Errors
    /// The connect failed or timed out.
    pub async fn connect_with(addr: SocketAddr, opts: ClientOptions) -> Result<Self> {
        let stream = tokio::time::timeout(opts.connect_timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| ApolloError::Timeout {
                command: format!("connect {addr}"),
            })??;
        let _ = stream.set_nodelay(true);
        let (rd, wr) = stream.into_split();
        let (events, _) = broadcast::channel(16_384);
        let shared = Arc::new(Shared {
            pending: Mutex::new(HashMap::new()),
            events,
            closed: AtomicBool::new(false),
            seq: AtomicU64::new(1),
        });
        let reader = tokio::spawn(read_loop(rd, Arc::clone(&shared)));
        Ok(Self {
            inner: Arc::new(Inner {
                addr,
                opts,
                shared,
                writer: tokio::sync::Mutex::new(wr),
                reader,
            }),
        })
    }

    /// The engine's address.
    #[must_use]
    pub fn addr(&self) -> SocketAddr {
        self.inner.addr
    }

    /// Whether the connection has closed.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.shared.closed.load(Ordering::SeqCst)
    }

    /// Pushes and the close, from now on.
    #[must_use]
    pub fn subscribe_events(&self) -> broadcast::Receiver<ClientEvent> {
        self.inner.shared.events.subscribe()
    }

    async fn write(&self, cmd: &Command, waiter: Option<Waiter>) -> Result<()> {
        let bytes = cmd.encode()?;
        if self.is_closed() {
            return Err(ApolloError::Closed);
        }
        let mut wr = self.inner.writer.lock().await;
        // Queue the waiter under the writer lock, so waiters for one path
        // are queued in the order their commands go out.
        if let Some(w) = waiter {
            self.inner
                .shared
                .pending
                .lock()
                .entry(cmd.reply_path().to_owned())
                .or_default()
                .push_back(w);
        }
        if let Err(e) = wr.write_all(&bytes).await {
            drop(wr);
            self.inner.shared.close();
            return Err(e.into());
        }
        Ok(())
    }

    /// Send a command that gets no reply (`set`, `subscribe`,
    /// `unsubscribe`).
    ///
    /// # Errors
    /// An invalid command, or the connection is down.
    pub async fn send(&self, cmd: &Command) -> Result<()> {
        self.write(cmd, None).await
    }

    /// Send a `get` and wait for its reply's `data`.
    ///
    /// # Errors
    /// [`ApolloError::Refused`] when the engine can't resolve the path,
    /// [`ApolloError::Timeout`], [`ApolloError::Closed`].
    pub async fn request(&self, cmd: &Command) -> Result<Value> {
        self.request_seq(cmd).await.map(|(v, _)| v)
    }

    /// [`Client::request`], with the reply's sequence number.
    ///
    /// # Errors
    /// As [`Client::request`].
    pub async fn request_seq(&self, cmd: &Command) -> Result<(Value, u64)> {
        let (tx, rx) = oneshot::channel();
        self.write(cmd, Some(tx)).await?;
        match tokio::time::timeout(self.inner.opts.request_timeout, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err(ApolloError::Closed),
            Err(_) => Err(ApolloError::Timeout {
                command: cmd.text().unwrap_or_default(),
            }),
        }
    }

    /// `get <property>/value`: one property's value.
    ///
    /// # Errors
    /// As [`Client::request`].
    pub async fn get_value(&self, property: &str) -> Result<Value> {
        self.request(&Command::get(value_path(property))).await
    }

    /// [`Client::get_value`], with the reply's sequence number.
    ///
    /// # Errors
    /// As [`Client::request`].
    pub async fn get_value_seq(&self, property: &str) -> Result<(Value, u64)> {
        self.request_seq(&Command::get(value_path(property))).await
    }

    /// `get <path>`: a node's own properties (children named, not
    /// filled in).
    ///
    /// # Errors
    /// As [`Client::request`].
    pub async fn get_node(&self, path: &str) -> Result<Node> {
        Ok(self.get_node_seq(path).await?.0)
    }

    /// [`Client::get_node`], with the reply's sequence number.
    ///
    /// # Errors
    /// As [`Client::request`].
    pub async fn get_node_seq(&self, path: &str) -> Result<(Node, u64)> {
        let (v, seq) = self.request_seq(&Command::get(path)).await?;
        Ok((Node::from_json(&v), seq))
    }

    /// `get <path>?recursive=1`: a whole subtree.
    ///
    /// # Errors
    /// As [`Client::request`].
    pub async fn get_tree(&self, path: &str) -> Result<Node> {
        Ok(self.get_tree_seq(path).await?.0)
    }

    /// [`Client::get_tree`], with the reply's sequence number.
    ///
    /// # Errors
    /// As [`Client::request`].
    pub async fn get_tree_seq(&self, path: &str) -> Result<(Node, u64)> {
        let (v, seq) = self.request_seq(&Command::get_recursive(path)).await?;
        Ok((Node::from_json(&v), seq))
    }

    /// `set <property>/value <value>`. No reply; read it back.
    ///
    /// # Errors
    /// An invalid command, or the connection is down.
    pub async fn set(&self, property: &str, value: Value) -> Result<()> {
        self.send(&Command::set(property, value)).await
    }

    /// `subscribe <path>`: the engine sends its current value now and
    /// every change after, as [`ClientEvent::Push`].
    ///
    /// # Errors
    /// An invalid path, or the connection is down.
    pub async fn subscribe(&self, path: &str) -> Result<()> {
        self.send(&Command::Subscribe {
            path: path.to_owned(),
        })
        .await
    }

    /// `unsubscribe <path>`.
    ///
    /// # Errors
    /// An invalid path, or the connection is down.
    pub async fn unsubscribe(&self, path: &str) -> Result<()> {
        self.send(&Command::Unsubscribe {
            path: path.to_owned(),
        })
        .await
    }
}
