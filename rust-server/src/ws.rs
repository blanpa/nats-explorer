//! The browser tabs: one WebSocket each, JSON or MessagePack. A tab that does
//! not keep up loses events rather than holding everyone else up.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use parking_lot::RwLock;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};

const WRITE_WAIT: Duration = Duration::from_secs(10);
const PONG_WAIT: Duration = Duration::from_secs(60);
const PING_PERIOD: Duration = Duration::from_secs(54);
pub const MAX_MESSAGE: usize = 64 * 1024;
const SEND_BUFFER: usize = 512;

/// Whether a tab may see a connection; None sees all.
pub type Allow = Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>;

/// What the caller's identity gives a tab.
pub struct Rights {
    pub allow: Allow,
    /// See `Identity::runs_server`.
    pub runs_server: bool,
}

pub struct Client {
    pub id: u64,
    pub binary: bool,
    pub rights: Rights,
    send: mpsc::Sender<Message>,
}

impl Client {
    pub fn may_see(&self, conn: &str) -> bool {
        self.rights.allow.as_ref().is_none_or(|f| f(conn))
    }

    fn push(&self, m: Message) {
        // Full or gone: dropped for this tab.
        let _ = self.send.try_send(m);
    }
}

fn encode(event: &impl Serialize, binary: bool) -> Option<Message> {
    if binary {
        let data = rmp_serde::to_vec_named(event).ok()?;
        Some(Message::Binary(Bytes::from(data)))
    } else {
        Some(Message::Text(serde_json::to_string(event).ok()?.into()))
    }
}

type OnMessage = Box<dyn Fn(&Arc<Client>, &str) + Send + Sync>;
type OnDisconnect = Box<dyn Fn(&Client) + Send + Sync>;

#[derive(Default)]
pub struct Hub {
    clients: RwLock<HashMap<u64, Arc<Client>>>,
    next_id: AtomicU64,
    pub on_message: OnceLock<OnMessage>,
    pub on_disconnect: OnceLock<OnDisconnect>,
}

impl Hub {
    /// Serves one tab until it goes away. `hello` runs once it is registered.
    pub async fn serve(
        &self,
        socket: WebSocket,
        binary: bool,
        rights: Rights,
        hello: impl FnOnce(&Arc<Client>),
    ) {
        let (tx, mut rx) = mpsc::channel(SEND_BUFFER);
        let client = Arc::new(Client {
            id: self.next_id.fetch_add(1, Relaxed) + 1,
            binary,
            rights,
            send: tx,
        });
        self.clients.write().insert(client.id, client.clone());
        hello(&client);

        let (mut sink, mut stream) = socket.split();
        let write = async {
            let mut ping = tokio::time::interval_at(Instant::now() + PING_PERIOD, PING_PERIOD);
            loop {
                let msg = tokio::select! {
                    Some(m) = rx.recv() => m,
                    _ = ping.tick() => Message::Ping(Bytes::new()),
                };
                if !matches!(timeout(WRITE_WAIT, sink.send(msg)).await, Ok(Ok(()))) {
                    return;
                }
            }
        };
        let read = async {
            // Anything counts as a sign of life; a silent tab answers pings.
            while let Ok(Some(Ok(msg))) = timeout(PONG_WAIT, stream.next()).await {
                match msg {
                    Message::Text(text) => {
                        if let Some(f) = self.on_message.get() {
                            f(&client, &text);
                        }
                    }
                    Message::Close(_) => return,
                    _ => {}
                }
            }
        };
        tokio::select! {
            _ = write => {}
            _ = read => {}
        }
        self.clients.write().remove(&client.id);
        if let Some(f) = self.on_disconnect.get() {
            f(&client);
        }
    }

    pub fn send(&self, client: &Client, event: &impl Serialize) {
        if let Some(m) = encode(event, client.binary) {
            client.push(m);
        }
    }

    /// Sends an event about one connection to one tab.
    pub fn send_to(&self, id: u64, conn: &str, event: &impl Serialize) {
        let client = self.clients.read().get(&id).cloned();
        if let Some(c) = client.filter(|c| c.may_see(conn)) {
            self.send(&c, event);
        }
    }

    /// Sends an event to every tab, or to those that may see `conn`, encoding
    /// it once per format.
    pub fn broadcast(&self, conn: Option<&str>, event: &impl Serialize) {
        let mut encoded = [None, None];
        for c in self.clients.read().values() {
            if conn.is_some_and(|id| !c.may_see(id)) {
                continue;
            }
            let slot = &mut encoded[usize::from(c.binary)];
            if slot.is_none() {
                *slot = encode(event, c.binary);
            }
            if let Some(m) = slot {
                c.push(m.clone());
            }
        }
    }

    /// Sends each tab an event of its own making, for lists of connections.
    pub fn broadcast_each<E: Serialize>(&self, make: impl Fn(&Client) -> Option<E>) {
        let clients: Vec<_> = self.clients.read().values().cloned().collect();
        for c in clients {
            if let Some(e) = make(&c) {
                self.send(&c, &e);
            }
        }
    }

    pub fn count(&self) -> usize {
        self.clients.read().len()
    }
}
