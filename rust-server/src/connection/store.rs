//! Opening, watching and closing connections.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use async_nats::connection::State;
use async_nats::{
    Client, ConnectErrorKind, ConnectOptions, ReconnectToServer, ServerAddr, ServerInfo,
};
use futures_util::StreamExt;
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use tokio_util::sync::CancellationToken;

use super::drop::{Drop, closed_reason};
use super::log::{Event, EventLog, fmt_bytes, fmt_duration, redact_url, scrub};
use super::policy::{FLAP_WINDOW, Policy, pause};
use super::ssh::Tunnel;
use super::{Config, LinkStatus, Status, tls};
use crate::message::now_ms;

/// The colours a connection is told apart by, handed out in turn.
const COLORS: [&str; 8] = [
    "#2ec4a5", "#8a97ff", "#e8a06b", "#a7d68b", "#eb99ff", "#f5b53f", "#7fd3e6", "#f28fb1",
];
const BUNDLE_COLOR: &str = "#8b8fa3";
/// Every attempt from a form without an id gets a new log.
const MAX_LOGS: usize = 100;
/// How far back the rate at a drop looks, in one-second samples.
const RATE_SAMPLES: usize = 5;

#[derive(Debug)]
pub struct ConnectError {
    pub message: String,
    /// For want of a server, rather than because one turned it down.
    pub unreachable: bool,
}

impl ConnectError {
    fn new(message: impl Into<String>) -> Self {
        ConnectError {
            message: message.into(),
            unreachable: false,
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConnectError {}

impl From<async_nats::ConnectError> for ConnectError {
    fn from(e: async_nats::ConnectError) -> Self {
        let unreachable = matches!(
            e.kind(),
            ConnectErrorKind::Io | ConnectErrorKind::Dns | ConnectErrorKind::TimedOut
        );
        let message = match e.kind() {
            ConnectErrorKind::AuthorizationViolation => "nats: Authorization Violation".into(),
            ConnectErrorKind::TimedOut => "nats: timeout".into(),
            ConnectErrorKind::Io | ConnectErrorKind::Dns => {
                format!("nats: no servers available for connection ({e})")
            }
            _ => format!("nats: {e}"),
        };
        ConnectError {
            message,
            unreachable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LinkName {
    Api,
    Live,
    System,
}

impl LinkName {
    fn as_str(self) -> &'static str {
        match self {
            LinkName::Api => "api",
            LinkName::Live => "live",
            LinkName::System => "system",
        }
    }
}

/// The counters of a client at some moment.
#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    msgs: u64,
    bytes: u64,
}

impl Sample {
    fn of(c: &Client) -> Self {
        let s = c.statistics();
        Sample {
            at: Instant::now(),
            msgs: s.in_messages.load(Relaxed),
            bytes: s.in_bytes.load(Relaxed),
        }
    }
}

/// What a link had when it was lost, until its server has been asked why.
struct Lost {
    server_id: String,
    url: String,
    cid: u64,
    received: u64,
    at: i64,
}

#[derive(Default)]
struct LinkState {
    client: Option<Client>,
    /// The server the attempt underway goes to, as configured.
    dialing: String,
    url: String,
    server_id: String,
    cid: u64,
    since_ms: i64,
    /// The counters when it connected, and the last seconds of them.
    base: Option<Sample>,
    samples: VecDeque<Sample>,
    ever_connected: bool,
    down_at: Option<Instant>,
    attempts: u32,
    retry_error: String,
    /// What the server said last; the reason of the drop that follows it.
    server_said: Option<(Instant, String)>,
    lost: Option<Lost>,
    close_note: String,
    slow: Option<(Instant, u64)>,
}

/// One NATS connection of a [`Managed`]. A link is dialled at most once; a
/// live connection that is opened again gets a new one.
struct Link {
    name: LinkName,
    state: Mutex<LinkState>,
    policy: Mutex<Policy>,
    closed: AtomicBool,
}

impl Link {
    fn new(name: LinkName) -> Arc<Self> {
        Arc::new(Link {
            name,
            state: Default::default(),
            policy: Mutex::new(Policy::new(name == LinkName::Live)),
            closed: AtomicBool::new(false),
        })
    }

    fn client(&self) -> Option<Client> {
        if self.closed.load(Relaxed) {
            return None;
        }
        self.state.lock().client.clone()
    }

    fn connected(&self) -> Option<Client> {
        self.client().filter(is_connected)
    }

    fn status(&self) -> Option<LinkStatus> {
        let client = self.client()?;
        let st = self.state.lock();
        let connected = is_connected(&client);
        Some(LinkStatus {
            name: self.name.as_str().into(),
            connected,
            reconnecting: !connected,
            server: if connected {
                st.url.clone()
            } else {
                String::new()
            },
            cid: if connected { st.cid } else { 0 },
            since: if connected { st.since_ms } else { 0 },
            reconnects: reconnects(&client),
        })
    }

    fn close(&self, why: &str) {
        if self.closed.swap(true, Relaxed) {
            return;
        }
        let client = {
            let mut st = self.state.lock();
            st.close_note = why.to_string();
            st.client.take()
        };
        // The client closes by draining; one that is reconnecting gives up at
        // its next question for a server (see `next_server`).
        if let Some(c) = client {
            tokio::spawn(async move { c.drain().await });
        }
    }
}

pub fn is_connected(c: &Client) -> bool {
    c.connection_state() == State::Connected
}

/// Reconnects only: the client counts the first connect as well.
pub fn reconnects(c: &Client) -> u64 {
    c.statistics().connects.load(Relaxed).saturating_sub(1)
}

/// The round trip to the server, measured with a message to an inbox of our
/// own; the client has no ping of its own to offer.
pub async fn round_trip(c: &Client) -> Option<Duration> {
    let inbox = c.new_inbox();
    let mut sub = c.subscribe(inbox.clone()).await.ok()?;
    let started = Instant::now();
    c.publish(inbox, Default::default()).await.ok()?;
    tokio::time::timeout(Duration::from_secs(2), sub.next())
        .await
        .ok()??;
    Some(started.elapsed())
}

#[derive(Default)]
struct ManagedState {
    last_error: Option<(LinkName, String)>,
    last_drop: Option<Drop>,
    slow_consumer_drops: u64,
    connected_at: i64,
    sys_error: String,
    live_error: String,
}

pub struct Managed {
    pub id: String,
    config: RwLock<Config>,
    color: OnceLock<&'static str>,
    /// Every reply the explorer waits for arrives under this prefix, so a `>`
    /// subscription can tell its own traffic from the network's.
    inbox: String,
    /// The addresses to dial, and the configured URL each stands for.
    targets: Vec<(ServerAddr, String)>,
    tls_name: Option<String>,
    tunnel: Option<Arc<Tunnel>>,
    api: Arc<Link>,
    system: Arc<Link>,
    /// The subscriptions' own connection, so a server that drops it as a slow
    /// consumer leaves the API standing. None while nothing is subscribed or
    /// when the server would not take a second one; `live_error` says why.
    live: Mutex<Option<Arc<Link>>>,
    /// One dial of the live connection at a time.
    live_dial: tokio::sync::Mutex<bool>,
    state: Mutex<ManagedState>,
    log: Arc<EventLog>,
    store: Weak<Store>,
    stop: CancellationToken,
}

impl Managed {
    pub fn config(&self) -> Config {
        self.config.read().clone()
    }

    pub fn inbox_prefix(&self) -> &str {
        &self.inbox
    }

    /// The API connection, when it is up.
    pub fn client(&self) -> Option<Client> {
        self.api.connected()
    }

    /// The system account's connection, when there is one and it is up.
    pub fn system_client(&self) -> Option<Client> {
        self.system.connected()
    }

    /// The URL the API connection is connected to, without its password.
    /// Why there is no system account, if one was asked for.
    pub fn system_error(&self) -> Option<String> {
        Some(self.state.lock().sys_error.clone()).filter(|e| !e.is_empty())
    }

    pub fn connected_url(&self) -> String {
        self.api.state.lock().url.clone()
    }

    fn live(&self) -> Option<Arc<Link>> {
        self.live.lock().clone()
    }

    fn notify(&self) {
        if let Some(s) = self.store.upgrade() {
            s.notify();
        }
    }

    /// Sets the error the UI shows, or clears it: the API's coming back clears
    /// everything, the others only their own.
    fn set_error(&self, link: LinkName, err: Option<String>) {
        let mut st = self.state.lock();
        match err {
            Some(e) => st.last_error = Some((link, e)),
            None if link == LinkName::Api
                || matches!(&st.last_error, Some((l, _)) if *l == link) =>
            {
                st.last_error = None;
            }
            None => {}
        }
    }

    fn event(&self, link: &Link, kind: &'static str, detail: &str, at: i64) {
        let cfg = self.config.read();
        let (server, cid) = {
            let st = link.state.lock();
            (st.url.clone(), st.cid)
        };
        let detail = scrub(detail, &cfg.servers);
        self.log.record(
            &cfg.name,
            Event {
                at,
                link: link.name.as_str(),
                kind,
                server,
                cid,
                detail,
            },
        );
    }

    // ------------------------------------------------------------ dialling

    fn options(self: &Arc<Self>, link: &Arc<Link>, retry: bool) -> Result<ConnectOptions, String> {
        let cfg = self.config.read();
        let (name, auth) = match link.name {
            LinkName::Api => ("nats-explorer", Credentials::api(&cfg)),
            LinkName::Live => ("nats-explorer (live)", Credentials::api(&cfg)),
            LinkName::System => ("nats-explorer (system)", Credentials::system(&cfg)),
        };
        // As with the Go client, a login in the URL comes first.
        let in_url = match link.name {
            LinkName::System => None,
            _ => url_login(&cfg.servers),
        };
        let mut o = match in_url {
            Some((user, Some(pass))) => ConnectOptions::with_user_and_password(user, pass),
            Some((token, None)) => ConnectOptions::with_token(token),
            None => auth.options()?,
        };
        o = o
            .name(name)
            .connection_timeout(Duration::from_secs(5))
            // A connection that died without a word is noticed after about a
            // minute.
            .ping_interval(Duration::from_secs(20))
            .custom_inbox_prefix(&self.inbox)
            .request_timeout(Some(Duration::from_secs(10)))
            .retain_servers_order()
            .max_reconnects(None);
        if retry {
            o = o.retry_on_initial_connect();
        }
        if tls::wanted(&cfg) {
            o = o
                .require_tls(true)
                .tls_client_config(tls::client_config(&cfg)?);
            if cfg.tls_first {
                o = o.tls_first();
            }
        } else {
            // The server name below would otherwise ask for TLS by itself.
            o = o.tls_optional();
        }
        if let Some(name) = &self.tls_name {
            o = o.tls_server_name(name);
        }
        if self.tunnel.is_some() {
            // What the cluster gossips is not reachable from here.
            o = o.ignore_discovered_servers();
        }
        let (me, l) = (Arc::downgrade(self), link.clone());
        o = o.reconnect_to_server_callback(move |servers, _| {
            let (me, l) = (me.clone(), l.clone());
            async move {
                match me.upgrade() {
                    Some(m) if !l.closed.load(Relaxed) => m.next_server(&l, servers),
                    // Closed while it was reconnecting. The client has no way
                    // to be told, so its task is parked here for good.
                    _ => std::future::pending().await,
                }
            }
        });
        let (me, l) = (Arc::downgrade(self), link.clone());
        Ok(o.event_callback(move |event| {
            let (me, l) = (me.clone(), l.clone());
            async move {
                if let Some(m) = me.upgrade() {
                    m.on_event(&l, event);
                }
            }
        }))
    }

    fn next_server(
        self: &Arc<Self>,
        link: &Link,
        servers: Vec<async_nats::Server>,
    ) -> Option<ReconnectToServer> {
        let urls: Vec<String> = servers
            .iter()
            .map(|s| s.addr.as_url_str().to_string())
            .collect();
        let api_up = self.api.connected().is_some();
        let next = link.policy.lock().next(&urls, api_up, Instant::now())?;
        if let Some(failed) = next.give_up_after {
            let m = self.clone();
            tokio::spawn(async move {
                m.move_live(&format!(
                    "the server did not take it back in {failed} attempts while the API's connection stands"
                ));
            });
        }
        let addr = servers[next.index].addr.clone();
        // Behind a tunnel the address is a local port; show what it stands for.
        let shown = self
            .targets
            .iter()
            .find(|(a, _)| *a == addr)
            .map_or_else(|| urls[next.index].clone(), |(_, url)| url.clone());
        link.state.lock().dialing = redact_url(&shown);
        Some(ReconnectToServer {
            addr,
            delay: Some(next.wait),
        })
    }

    async fn dial(self: &Arc<Self>, link: &Arc<Link>, retry: bool) -> Result<Client, ConnectError> {
        let addrs: Vec<ServerAddr> = self.targets.iter().map(|(a, _)| a.clone()).collect();
        let mut last = None;
        // Each call tries the one server the policy names.
        for _ in 0..addrs.len() {
            let options = self.options(link, retry).map_err(ConnectError::new)?;
            match options.connect(addrs.clone()).await {
                Ok(client) => {
                    link.state.lock().client = Some(client.clone());
                    if is_connected(&client) {
                        self.up(link, &client).await;
                    }
                    return Ok(client);
                }
                Err(e) => {
                    let mut e = ConnectError::from(e);
                    if let Some(why) = self.tunnel.as_ref().and_then(|t| t.take_error()) {
                        e = ConnectError::new(why);
                    }
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| ConnectError::new("nats: no servers available for connection")))
    }

    // ------------------------------------------------------------ events

    fn on_event(self: &Arc<Self>, link: &Arc<Link>, event: async_nats::Event) {
        use async_nats::{ClientError, Event as E, ServerError};
        match event {
            E::Connected => {
                // The first connect of a dial that waits for it is announced
                // there; here it is a reconnect, or one that kept trying.
                let Some(client) = link.client() else { return };
                let (me, link) = (self.clone(), link.clone());
                tokio::spawn(async move { me.up(&link, &client).await });
            }
            E::Disconnected => self.down(link),
            E::LameDuckMode => {
                link.policy.lock().lame_duck();
                self.event(
                    link,
                    "lameduck",
                    "the server is shutting down and asks its clients to move to another server",
                    0,
                );
            }
            E::Closed => {
                let note = std::mem::take(&mut link.state.lock().close_note);
                self.event(link, "closed", &note, 0);
                self.notify();
            }
            E::Draining => {}
            E::SlowConsumer(_) => {
                // Once per lost message; a line every ten seconds will do.
                let mut st = link.state.lock();
                let (at, n) = st
                    .slow
                    .get_or_insert((Instant::now() - Duration::from_secs(60), 0));
                *n += 1;
                if at.elapsed() < Duration::from_secs(10) {
                    return;
                }
                let lost = std::mem::take(n);
                *at = Instant::now();
                std::mem::drop(st);
                self.event(
                    link,
                    "error",
                    &format!("the explorer is behind on a subscription and drops messages ({lost} so far)"),
                    0,
                );
            }
            E::ServerError(e) => {
                let text = match e {
                    ServerError::AuthorizationViolation => {
                        "nats: Authorization Violation".to_string()
                    }
                    ServerError::SlowConsumer(_) => "Slow Consumer".to_string(),
                    ServerError::Other(t) => format!("nats: {t}"),
                };
                link.state.lock().server_said = Some((Instant::now(), text.clone()));
                if link.name != LinkName::System {
                    self.set_error(link.name, Some(text.clone()));
                }
                self.event(link, "error", &text, 0);
                self.notify();
            }
            E::ClientError(ClientError::Other(text)) => {
                let text = self
                    .tunnel
                    .as_ref()
                    .and_then(|t| t.take_error())
                    .unwrap_or(text);
                let mut st = link.state.lock();
                st.attempts += 1;
                let n = st.attempts;
                // The first, one whose error is new, and every 30th, so an
                // outage does not push everything else out of the log.
                let worth = n == 1 || st.retry_error != text || n.is_multiple_of(30);
                st.retry_error = text.clone();
                std::mem::drop(st);
                if worth {
                    self.event(link, "retrying", &format!("attempt {n} failed: {text}"), 0);
                }
            }
            E::ClientError(e) => self.event(link, "error", &e.to_string(), 0),
        }
    }

    /// A link is up: remember where, and write it down.
    async fn up(self: &Arc<Self>, link: &Arc<Link>, client: &Client) {
        let at = now_ms();
        let Some(info) = self.fresh_info(link, client).await else {
            return;
        };
        let outage = {
            let mut st = link.state.lock();
            if st.cid == info.client_id && st.server_id == info.server_id {
                return; // announced by whoever came first
            }
            let first = !std::mem::replace(&mut st.ever_connected, true);
            let outage = st.down_at.take().map(|t| t.elapsed());
            st.url = st.dialing.clone();
            st.server_id = info.server_id.clone();
            st.cid = info.client_id;
            st.since_ms = at;
            st.base = Some(Sample::of(client));
            st.samples.clear();
            let attempts = std::mem::take(&mut st.attempts);
            let why = std::mem::take(&mut st.retry_error);
            (!first).then(|| {
                let mut d = format!("after {}", fmt_duration(outage.unwrap_or_default()));
                if attempts > 0 {
                    d += &format!(", {attempts} failed attempts before (the last: {why})");
                }
                d
            })
        };
        link.policy.lock().connected(Instant::now());
        if link.name != LinkName::System {
            self.set_error(link.name, None);
        }
        if link.name == LinkName::Api && outage.is_none() {
            self.state.lock().connected_at = at;
        }
        self.notify();

        let detail = self.describe(link, client, &info).await;
        match outage {
            None => self.event(link, "connected", &detail, at),
            Some(outage) => {
                self.event(link, "reconnected", &format!("{outage} · {detail}"), at);
                // The client saw a closed socket; the server knows why.
                if link.name != LinkName::System {
                    let (me, link) = (self.clone(), link.clone());
                    tokio::spawn(async move { me.explain_drop(&link).await });
                }
            }
        }
    }

    /// The server's INFO of this connection. The client reports the connect a
    /// moment before it publishes the INFO, so the old one may still stand.
    async fn fresh_info(&self, link: &Link, client: &Client) -> Option<ServerInfo> {
        let (server_id, cid) = {
            let st = link.state.lock();
            (st.server_id.clone(), st.cid)
        };
        for _ in 0..100 {
            if let Some(i) = client.try_server_info()
                && (i.client_id != cid || i.server_id != server_id)
            {
                return Some(i);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        client.try_server_info()
    }

    async fn describe(&self, link: &Link, client: &Client, info: &ServerInfo) -> String {
        let mut parts = Vec::new();
        if !info.server_name.is_empty() {
            parts.push(format!("server {}", info.server_name));
        }
        if !info.version.is_empty() {
            parts.push(format!("v{}", info.version));
        }
        if let Some(c) = info.cluster.as_deref().filter(|c| !c.is_empty()) {
            parts.push(format!("cluster {c}"));
        }
        {
            let cfg = self.config.read();
            if tls::wanted(&cfg) || info.tls_required {
                parts.push("TLS".into());
            }
            let auth = match link.name {
                LinkName::System => &cfg.sys_auth_method,
                _ => &cfg.auth_method,
            };
            if !auth.is_empty() && auth != "none" {
                parts.push(format!("auth {auth}"));
            }
        }
        if let Some(t) = &self.tunnel {
            parts.push(format!("via SSH {}", t.host()));
        }
        // Behind whatever the server is still sending, so on a busy live
        // connection it is also a measure of the backlog.
        if let Some(rtt) = round_trip(client).await {
            parts.push(format!("rtt {}", fmt_duration(rtt)));
        }
        parts.join(" · ")
    }

    /// A link was lost: describe the connection that ended, and keep what is
    /// needed to ask its server about it.
    fn down(self: &Arc<Self>, link: &Arc<Link>) {
        if link.closed.load(Relaxed) {
            return;
        }
        let (now, at) = (Instant::now(), now_ms());
        let mut parts = Vec::new();
        let reason;
        {
            let mut st = link.state.lock();
            reason = st
                .server_said
                .take()
                .filter(|(t, _)| t.elapsed() < Duration::from_secs(2))
                .map_or_else(|| "the connection was closed".to_string(), |(_, said)| said);
            parts.push(reason.clone());
            st.down_at = Some(now);
            st.attempts = 0;
            st.retry_error.clear();
            let mut received = 0;
            if let (Some(client), Some(base)) = (&st.client, st.base) {
                let end = Sample::of(client);
                received = end.msgs - base.msgs;
                parts.push(format!("up {}", fmt_duration(now - base.at)));
                if received == 0 {
                    parts.push("received nothing".into());
                } else {
                    parts.push(format!(
                        "received {received} msgs, {}",
                        fmt_bytes(end.bytes - base.bytes)
                    ));
                    if let Some(first) = st.samples.front() {
                        let secs = (now - first.at).as_secs_f64();
                        if secs >= 1.0 && end.msgs > first.msgs {
                            parts.push(format!(
                                "{}/s, {:.0} msg/s in the last {secs:.0} s",
                                fmt_bytes(((end.bytes - first.bytes) as f64 / secs) as u64),
                                (end.msgs - first.msgs) as f64 / secs
                            ));
                        }
                    }
                }
            }
            if link.name != LinkName::System {
                st.lost = Some(Lost {
                    server_id: st.server_id.clone(),
                    url: st.url.clone(),
                    cid: st.cid,
                    received,
                    at,
                });
            }
        }
        if link.name == LinkName::Live {
            let mut p = link.policy.lock();
            p.note_drop(now);
            if !pause(p.flaps).is_zero() {
                parts.push(format!(
                    "next attempt in {}: dropped within {} s of connecting, {}× in a row",
                    fmt_duration(pause(p.flaps)),
                    FLAP_WINDOW.as_secs(),
                    p.flaps
                ));
            }
        }
        self.event(link, "disconnected", &parts.join(" · "), 0);
        if link.name == LinkName::Api {
            self.set_error(link.name, Some(reason.clone()));
        }
        if link.name != LinkName::System {
            self.state.lock().last_drop = Some(Drop {
                at,
                reason,
                slow_consumer: false,
                live: link.name == LinkName::Live,
            });
        }
        self.notify();
    }

    /// Asks the server why it closed the connection it had, and puts the
    /// answer on that drop.
    async fn explain_drop(&self, link: &Link) {
        let Some(lost) = link.state.lock().lost.take() else {
            return;
        };
        if lost.server_id.is_empty() || lost.cid == 0 {
            return;
        }
        let cfg = self.config();
        let Some(closed) =
            closed_reason(self.system_client(), &cfg, &lost.server_id, lost.cid).await
        else {
            return;
        };
        self.log.record(
            &cfg.name,
            Event {
                at: 0,
                link: link.name.as_str(),
                kind: "reason",
                server: lost.url,
                cid: lost.cid,
                detail: closed.describe(lost.received),
            },
        );
        // Only the explorer's load makes a flap; a restart does not.
        let slow = closed.reason.starts_with("Slow Consumer");
        if link.name == LinkName::Live && !slow {
            link.policy.lock().not_a_flap();
        }
        {
            let mut st = self.state.lock();
            st.slow_consumer_drops += u64::from(slow);
            if let Some(d) = st.last_drop.as_mut().filter(|d| d.at == lost.at) {
                d.reason = closed.reason;
                d.slow_consumer = slow;
            }
        }
        self.notify();
    }

    // ------------------------------------------------------------ live

    /// The subscriptions' connection, dialled unless it is open or the server
    /// refused it. A refusal is not fatal: they share the API's then.
    async fn open_live(self: &Arc<Self>) -> Option<Client> {
        let mut opened = self.live_dial.lock().await;
        if let Some(c) = self.live().and_then(|l| l.client()) {
            return Some(c);
        }
        if self.stop.is_cancelled() || !self.state.lock().live_error.is_empty() {
            return None;
        }
        // Opened again later it keeps trying a server that is away at that
        // moment: the subscriptions wait on it.
        let retry = std::mem::replace(&mut *opened, true) || self.config.read().retry;
        let link = Link::new(LinkName::Live);
        match self.dial(&link, retry).await {
            Ok(client) => {
                *self.live.lock() = Some(link);
                Some(client)
            }
            Err(e) => {
                self.state.lock().live_error = e.message.clone();
                self.event(
                    &link,
                    "failed",
                    &format!("no connection of its own, the subscriptions share the API's: {e}"),
                    0,
                );
                None
            }
        }
    }

    fn close_live(&self, why: &str) {
        if let Some(l) = self.live.lock().take() {
            l.close(why);
        }
    }

    /// Gives up the subscriptions' own connection when the server will not
    /// take it back; the subscriptions move to the API's.
    fn move_live(&self, why: &str) {
        self.state.lock().live_error = why.to_string();
        self.close_live(&format!(
            "{why}; the subscriptions move to the API's connection"
        ));
        if let Some(s) = self.store.upgrade() {
            if let Some(f) = s.on_live_moved.get() {
                f(&self.id);
            }
            s.notify();
        }
    }

    // ------------------------------------------------------------ status

    /// Reads the counters once a second, so a drop can say what was arriving
    /// just before it.
    async fn sample_rates(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tokio::select! {
                _ = self.stop.cancelled() => return,
                _ = tick.tick() => {}
            }
            for link in [Some(self.api.clone()), self.live()].into_iter().flatten() {
                if let Some(c) = link.connected() {
                    let mut st = link.state.lock();
                    if st.samples.len() == RATE_SAMPLES {
                        st.samples.pop_front();
                    }
                    st.samples.push_back(Sample::of(&c));
                }
            }
        }
    }

    pub fn status(&self) -> Status {
        let cfg = self.config.read();
        let live = self.live();
        let api = self.api.status().unwrap_or_default();
        let live_status = live.as_ref().and_then(|l| l.status());
        let (flaps, pause) = live.as_ref().map_or((0, Duration::ZERO), |l| {
            let p = l.policy.lock();
            (p.flaps, p.pause_left(Instant::now()))
        });
        let st = self.state.lock();
        Status {
            id: self.id.clone(),
            name: cfg.name.clone(),
            connected: api.connected,
            reconnecting: api.reconnecting,
            server: api.server.clone(),
            color: self.color.get().copied().unwrap_or(COLORS[0]).into(),
            servers: cfg.servers.iter().map(|s| redact_url(s)).collect(),
            subscriptions: cfg.subscriptions.clone(),
            js_domain: cfg.js_domain.clone(),
            js_api_prefix: cfg.js_api_prefix.clone(),
            sys_account: self.system.connected().is_some(),
            sys_error: st.sys_error.clone(),
            last_error: st
                .last_error
                .as_ref()
                .map_or(String::new(), |(_, e)| e.clone()),
            reconnects: api.reconnects,
            last_drop: st.last_drop.clone(),
            slow_consumer_drops: st.slow_consumer_drops,
            live_reconnecting: live_status.as_ref().is_some_and(|l| l.reconnecting),
            live_reconnects: live_status.as_ref().map_or(0, |l| l.reconnects),
            live_error: st.live_error.clone(),
            live_pause_ms: if pause.is_zero() {
                0
            } else {
                pause.as_millis().max(1) as u64
            },
            live_flaps: if pause.is_zero() { 0 } else { flaps.into() },
            connected_at: if api.connected { st.connected_at } else { 0 },
            ssh: self.tunnel.is_some(),
            ssh_host_key: self
                .tunnel
                .as_ref()
                .map_or(String::new(), |t| t.host_key_seen()),
            links: [
                Some(api).filter(|l| !l.name.is_empty()),
                self.system.status(),
                live_status,
            ]
            .into_iter()
            .flatten()
            .collect(),
            bundle: false,
        }
    }
}

struct Credentials<'a> {
    method: &'a str,
    token: &'a str,
    user: &'a str,
    pass: &'a str,
    seed: &'a str,
    creds: &'a str,
}

impl<'a> Credentials<'a> {
    fn api(c: &'a Config) -> Self {
        Credentials {
            method: &c.auth_method,
            token: &c.token,
            user: &c.user,
            pass: &c.pass,
            seed: &c.nkey_seed,
            creds: &c.creds,
        }
    }

    fn system(c: &'a Config) -> Self {
        Credentials {
            method: &c.sys_auth_method,
            token: &c.sys_token,
            user: &c.sys_user,
            pass: &c.sys_pass,
            seed: &c.sys_nkey_seed,
            creds: &c.sys_creds,
        }
    }

    fn options(&self) -> Result<ConnectOptions, String> {
        let o = ConnectOptions::new();
        Ok(match self.method {
            "token" => o.token(self.token.into()),
            "userpass" => o.user_and_password(self.user.into(), self.pass.into()),
            "nkey" => {
                let seed = self.seed.trim();
                if seed.is_empty() {
                    return Err("nkey seed required".into());
                }
                nkeys::KeyPair::from_seed(seed).map_err(|e| format!("invalid nkey seed: {e}"))?;
                o.nkey(seed.into())
            }
            "jwt" => {
                if self.creds.trim().is_empty() {
                    return Err("credentials required".into());
                }
                o.credentials(self.creds)
                    .map_err(|e| format!("invalid credentials: {e}"))?
            }
            _ => o,
        })
    }
}

/// The first login written into a server URL: user and password, or a token
/// alone. The library leaves it to its caller, and takes one for all servers.
fn url_login(servers: &[String]) -> Option<(String, Option<String>)> {
    let url = servers
        .iter()
        .filter_map(|s| url::Url::parse(s).ok())
        .find(|u| !u.username().is_empty())?;
    let plain = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .into_owned()
    };
    Some((plain(url.username()), url.password().map(plain)))
}

type OnChange = Box<dyn Fn() + Send + Sync>;
type OnLiveMoved = Box<dyn Fn(&str) + Send + Sync>;

#[derive(Default)]
struct Entries {
    connections: IndexMap<String, Arc<Managed>>,
    /// Imported bundles, which have no NATS connection.
    virtuals: IndexMap<String, Status>,
    logs: HashMap<String, Arc<EventLog>>,
    next_color: usize,
}

#[derive(Default)]
pub struct Store {
    entries: RwLock<Entries>,
    /// Fired whenever a connection is added, removed or changes its state.
    pub on_change: OnceLock<OnChange>,
    /// Moves a connection's subscriptions to its API connection.
    pub on_live_moved: OnceLock<OnLiveMoved>,
    generation: AtomicU64,
}

pub fn normalize_servers(servers: &[String]) -> Vec<String> {
    servers
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| match s.contains("://") {
            true => s.to_string(),
            false => format!("nats://{s}"),
        })
        .collect()
}

impl Store {
    pub fn new() -> Arc<Self> {
        Arc::new(Store::default())
    }

    fn notify(&self) {
        self.generation.fetch_add(1, Relaxed);
        if let Some(f) = self.on_change.get() {
            f();
        }
    }

    fn log_for(&self, id: &str) -> Arc<EventLog> {
        let mut e = self.entries.write();
        if !e.logs.contains_key(id) && e.logs.len() >= MAX_LOGS {
            // The log of a closed connection that was quiet longest goes.
            let quietest = e
                .logs
                .iter()
                .filter(|(id, _)| !e.connections.contains_key(*id))
                .min_by_key(|(_, l)| l.last_at())
                .map(|(id, _)| id.clone());
            if let Some(id) = quietest {
                e.logs.remove(&id);
            }
        }
        e.logs.entry(id.to_string()).or_default().clone()
    }

    pub fn log(&self, id: &str) -> Vec<Event> {
        self.entries
            .read()
            .logs
            .get(id)
            .map_or(Vec::new(), |l| l.list())
    }

    /// Dials NATS and registers the connection, replacing one with the same id.
    pub async fn connect(self: &Arc<Self>, mut cfg: Config) -> Result<Arc<Managed>, ConnectError> {
        cfg.servers = normalize_servers(&cfg.servers);
        if cfg.servers.is_empty() {
            return Err(ConnectError::new("at least one server URL is required"));
        }
        self.disconnect(&cfg.id);

        let log = self.log_for(&cfg.id);
        // A connect that fails is logged too: it is the first line of most
        // "it does not connect" reports.
        let failed = |e: ConnectError| {
            let shown: Vec<_> = cfg.servers.iter().map(|s| redact_url(s)).collect();
            let detail = scrub(&format!("{}: {e}", shown.join(", ")), &cfg.servers);
            log.record(
                &cfg.name,
                Event {
                    link: "api",
                    kind: "failed",
                    detail,
                    ..Default::default()
                },
            );
            e
        };
        let (targets, tunnel, tls_name) = targets(&cfg)
            .await
            .map_err(|e| failed(ConnectError::new(e)))?;
        let m = Arc::new(Managed {
            id: cfg.id.clone(),
            config: RwLock::new(cfg.clone()),
            color: OnceLock::new(),
            // Still under _INBOX, which permissions allow.
            inbox: format!("_INBOX.{}", hex::encode(rand::random::<[u8; 11]>())),
            targets,
            tls_name,
            tunnel,
            api: Link::new(LinkName::Api),
            system: Link::new(LinkName::System),
            live: Default::default(),
            live_dial: Default::default(),
            state: Default::default(),
            log: log.clone(),
            store: Arc::downgrade(self),
            stop: CancellationToken::new(),
        });
        if let Err(e) = m.dial(&m.api, cfg.retry).await {
            if let Some(t) = &m.tunnel {
                t.close();
            }
            return Err(failed(e));
        }
        // The other two need only the API's to be up; side by side.
        let system = async {
            if matches!(cfg.sys_auth_method.as_str(), "" | "none") {
                return;
            }
            if let Err(e) = m.dial(&m.system, cfg.retry).await {
                m.event(&m.system, "failed", &e.message, 0);
                m.state.lock().sys_error = e.message;
            }
        };
        tokio::join!(system, m.open_live());
        tokio::spawn(m.clone().sample_rates());

        let previous = {
            let mut e = self.entries.write();
            let _ = m.color.set(COLORS[e.next_color % COLORS.len()]);
            e.next_color += 1;
            e.connections.insert(cfg.id.clone(), m.clone())
        };
        // Two connects with one id at the same time: the later one wins.
        if let Some(old) = previous {
            close(&old);
        }
        self.notify();
        Ok(m)
    }

    /// Closes a connection; false when there is none with that id.
    pub fn disconnect(&self, id: &str) -> bool {
        let Some(m) = self.entries.write().connections.shift_remove(id) else {
            return false;
        };
        close(&m);
        self.notify();
        true
    }

    pub fn disconnect_all(&self) {
        for m in self.all() {
            self.disconnect(&m.id);
        }
    }

    /// Records the patterns; the caller changes the subscriptions.
    pub fn set_subscriptions(&self, id: &str, subs: Vec<String>) -> Option<Config> {
        let m = self.get(id)?;
        m.config.write().subscriptions = subs;
        self.notify();
        Some(m.config())
    }

    pub fn get(&self, id: &str) -> Option<Arc<Managed>> {
        self.entries.read().connections.get(id).cloned()
    }

    pub fn all(&self) -> Vec<Arc<Managed>> {
        self.entries.read().connections.values().cloned().collect()
    }

    /// The API connection of `id`, or why it cannot be used.
    pub fn client(&self, id: &str) -> Result<Client, String> {
        if self.is_virtual(id) {
            return Err(format!(
                "{id:?} is an imported bundle: it holds recorded messages and cannot be published to"
            ));
        }
        let m = self.get(id).ok_or("connection not found")?;
        m.client().ok_or_else(|| "not connected".into())
    }

    /// The connection the subscriptions run on: their own, also while it
    /// reconnects, or the API's when the server refused one.
    pub async fn live_client(&self, id: &str) -> Result<Client, String> {
        if let Some(m) = self.get(id) {
            if let Some(c) = m.open_live().await {
                return Ok(c);
            }
            // The API's may still be on its first attempt.
            if let Some(c) = m.api.client() {
                return Ok(c);
            }
        }
        self.client(id)
    }

    /// Closes the subscriptions' connection of a connection that subscribes to
    /// nothing, so it holds no slot of a connection limit.
    pub fn release_live(&self, id: &str) {
        if let Some(m) = self.get(id) {
            m.close_live("no subscriptions left; it opens again with the next one");
            self.notify();
        }
    }

    pub fn status(&self, id: &str) -> Status {
        if let Some(m) = self.get(id) {
            return m.status();
        }
        let entries = self.entries.read();
        entries.virtuals.get(id).cloned().unwrap_or_else(|| Status {
            id: id.to_string(),
            ..Default::default()
        })
    }

    pub fn statuses(&self) -> Vec<Status> {
        let mut out: Vec<_> = self.all().iter().map(|m| m.status()).collect();
        out.extend(self.entries.read().virtuals.values().cloned());
        out
    }

    /// Registers a connection that has no NATS server behind it.
    pub fn add_virtual(&self, mut st: Status) {
        st.connected = false;
        st.bundle = true;
        if st.color.is_empty() {
            st.color = BUNDLE_COLOR.into();
        }
        self.entries.write().virtuals.insert(st.id.clone(), st);
        self.notify();
    }

    pub fn remove_virtual(&self, id: &str) -> bool {
        let gone = self.entries.write().virtuals.shift_remove(id).is_some();
        if gone {
            self.notify();
        }
        gone
    }

    pub fn is_virtual(&self, id: &str) -> bool {
        self.entries.read().virtuals.contains_key(id)
    }
}

fn close(m: &Managed) {
    const WHY: &str = "closed in the explorer";
    m.stop.cancel();
    m.close_live(WHY);
    m.api.close(WHY);
    m.system.close(WHY);
    if let Some(t) = m.tunnel.clone() {
        // After the NATS connections over it had a moment to say goodbye.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            t.close();
        });
    }
}

type Targets = (
    Vec<(ServerAddr, String)>,
    Option<Arc<Tunnel>>,
    Option<String>,
);

/// The addresses to dial. Through a bastion these are forwarded local ports,
/// and TLS has to be told the name the certificate is for.
async fn targets(cfg: &Config) -> Result<Targets, String> {
    let parse = |url: &str| {
        url.parse::<ServerAddr>()
            .map_err(|e| format!("cannot parse the server URL {}: {e}", redact_url(url)))
    };
    let Some(ssh) = cfg.ssh.clone().filter(|s| !s.host.trim().is_empty()) else {
        let addrs = cfg.servers.iter().map(|s| Ok((parse(s)?, s.clone())));
        return Ok((addrs.collect::<Result<_, String>>()?, None, None));
    };
    let tunnel = Tunnel::new(ssh)?;
    // Up front, so a refused password is said here and not guessed from a
    // socket that closed.
    tunnel.session().await?;
    let mut out = Vec::new();
    let mut name = None;
    for s in &cfg.servers {
        let addr = parse(s)?;
        let host = addr.host().to_string();
        let port = tunnel.forward(host.clone(), addr.port()).await?;
        name.get_or_insert(host);
        let mut url = addr.into_inner();
        url.set_host(Some("127.0.0.1")).map_err(|e| e.to_string())?;
        url.set_port(Some(port))
            .map_err(|_| "cannot set the port")?;
        out.push((
            ServerAddr::from_url(url).map_err(|e| e.to_string())?,
            s.clone(),
        ));
    }
    Ok((out, Some(tunnel), name))
}
