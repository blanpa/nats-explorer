//! What one connection receives: counted per subject, kept in the history,
//! shown as a tree, and fed to the tabs that look at it.
//!
//! One task per pattern takes messages off the NATS client and hands them to
//! the worker owning the subject's shard. A full queue holds that task up
//! rather than losing messages, so pressure lands in the client's own buffer.

mod rate;
mod tree;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use bytes::Bytes;
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::history::{self, History};
use crate::message::{self, NatsMessage, Record, now_ms};
use crate::subject::{is_below, matches};
use crate::{filter, log};
use rate::RateBuckets;
use tree::{ClientView, Tree};
pub use tree::{TreeUpdate, View};

/// The live feed per subject and tab. The history keeps every message; the
/// feed only carries what the browser renders as it arrives.
const MAX_PER_SUBJECT: usize = 50;
/// One tab's feed over all subjects it looks at. The first message of a
/// subject per second has priority over repeats, so a wide branch keeps every
/// subject fresh instead of a few hot ones.
const MAX_PER_CLIENT: usize = 2000;
/// The same feed in payload bytes. The first message of a second always fits.
const MAX_BYTES_PER_CLIENT: usize = 2 << 20;
const BATCH_INTERVAL: Duration = Duration::from_millis(100);
const TREE_INTERVAL: Duration = Duration::from_millis(500);
const STATS_INTERVAL: Duration = Duration::from_secs(1);
/// How often idle inboxes leave the tree, and how long one has to be silent
/// for that.
const INBOX_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
const INBOX_IDLE: Duration = Duration::from_secs(600);
/// How many one-second counts the reported rate averages.
const RATE_SAMPLES: usize = 3;
const SHARD_QUEUE: usize = 8192;
/// What a restart brings back at most, so a namespace of hundreds of
/// thousands of subjects cannot stall a connect.
const MAX_RESTORED: usize = 50_000;

/// The counters, sent to the browser once a second.
#[derive(Debug, Default, Clone, Serialize)]
pub struct Stats {
    pub received: u64,
    /// Messages of a watched subject that did not fit a tab's budget. They
    /// are still counted and kept in the history.
    pub throttled: u64,
    pub subjects: usize,
    pub rate: f64,
    pub history: history::Stats,
    pub patterns: Vec<PatternStats>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct PatternStats {
    pub pattern: String,
    pub received: u64,
    /// Subjects seen that match; one matching several patterns counts for each.
    pub subjects: usize,
    pub rate: f64,
}

/// What a manager reports. `client` is the tab's id.
pub enum Event<'a> {
    Batch {
        client: u64,
        messages: Vec<NatsMessage>,
    },
    Tree {
        client: u64,
        update: TreeUpdate,
    },
    Stats(Stats),
    /// Every received message, on the hot path.
    Record(&'a Arc<Record>),
}

pub type OnEvent = Arc<dyn Fn(&Arc<str>, Event) + Send + Sync>;

/// Counts per second over the last few seconds.
#[derive(Default)]
struct Meter {
    last: u64,
    ring: [u64; RATE_SAMPLES],
    ticks: usize,
}

impl Meter {
    fn tick(&mut self, total: u64) {
        self.ring[self.ticks % RATE_SAMPLES] = total.saturating_sub(self.last);
        self.last = total;
        self.ticks += 1;
    }

    fn rate(&self) -> f64 {
        match self.ticks.min(RATE_SAMPLES) {
            0 => 0.0,
            n => self.ring[..n].iter().sum::<u64>() as f64 / n as f64,
        }
    }
}

struct Pattern {
    pattern: String,
    received: AtomicU64,
    subjects: AtomicUsize,
    meter: Mutex<Meter>,
}

impl Pattern {
    fn new(pattern: &str) -> Arc<Self> {
        Arc::new(Pattern {
            pattern: pattern.to_string(),
            received: AtomicU64::new(0),
            subjects: AtomicUsize::new(0),
            meter: Default::default(),
        })
    }
}

/// The feed of one tab, with its own lock to stay off the manager's.
#[derive(Default)]
struct Feed(Mutex<FeedState>);

#[derive(Default)]
struct FeedState {
    focus: Vec<String>,
    batch: Vec<Arc<Record>>,
    sent: usize,
    sent_bytes: usize,
    per_subject: HashMap<Arc<str>, usize, ahash::RandomState>,
}

impl FeedState {
    fn wants(&self, subject: &str) -> bool {
        self.focus
            .iter()
            .any(|f| subject == f || is_below(subject, f))
    }

    /// Decides whether a message joins the feed, and charges its budgets.
    fn admit(&mut self, subject: &Arc<str>, size: usize) -> bool {
        let n = self.per_subject.get(subject).copied().unwrap_or(0);
        if n >= MAX_PER_SUBJECT
            || self.sent >= MAX_PER_CLIENT
            || (self.sent > 0 && self.sent_bytes + size > MAX_BYTES_PER_CLIENT)
            || (n > 0
                && (self.sent >= MAX_PER_CLIENT / 2 || self.sent_bytes >= MAX_BYTES_PER_CLIENT / 2))
        {
            return false;
        }
        self.per_subject.insert(subject.clone(), n + 1);
        self.sent += 1;
        self.sent_bytes += size;
        true
    }

    fn reset_second(&mut self) {
        self.sent = 0;
        self.sent_bytes = 0;
        self.per_subject.clear();
    }

    fn reset(&mut self) {
        self.batch.clear();
        self.reset_second();
    }
}

#[derive(Default)]
struct Tab {
    feed: Arc<Feed>,
    view: ClientView,
}

#[derive(Default)]
struct SubjectStats {
    count: usize,
    last: Option<Arc<Record>>,
    rate: RateBuckets,
    /// New messages since the tree was last brought up to date.
    dirty: bool,
    /// Listed in [`Shard::active`].
    active: bool,
}

/// The subjects whose hash lands on it. The tree learns about changes at tick
/// time, so the hot path never takes the manager's lock.
#[derive(Default)]
struct Shard {
    subjects: HashMap<Arc<str>, SubjectStats, ahash::RandomState>,
    /// Subjects with news or a rate that still decays.
    active: Vec<Arc<str>>,
}

struct Delivery {
    record: Record,
    pattern: Arc<Pattern>,
}

struct Running {
    stop: CancellationToken,
    queues: Vec<mpsc::Sender<Delivery>>,
    workers: Vec<JoinHandle<()>>,
}

#[derive(Default)]
struct Control {
    tree: Tree,
    tabs: HashMap<u64, Tab>,
    running: Option<Running>,
    /// One per pattern; aborting it drops the subscription.
    subs: Vec<JoinHandle<()>>,
    meter: Meter,
}

pub struct Manager {
    pub conn_id: Arc<str>,
    history: Arc<History>,
    on_event: OnEvent,
    shards: Vec<Mutex<Shard>>,
    received: AtomicU64,
    throttled: AtomicU64,
    subject_count: AtomicUsize,
    /// The tabs with a focus. Replaced, never edited, like the patterns.
    focused: RwLock<Arc<Vec<Arc<Feed>>>>,
    patterns: RwLock<Arc<Vec<Arc<Pattern>>>>,
    control: Mutex<Control>,
    /// Serialises start, stop and changes of the subscriptions.
    lifecycle: tokio::sync::Mutex<()>,
}

impl Manager {
    pub fn new(conn_id: &str, history: Arc<History>, on_event: OnEvent) -> Arc<Self> {
        let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
        Arc::new(Manager {
            conn_id: conn_id.into(),
            history,
            on_event,
            shards: (0..cpus.clamp(2, 16)).map(|_| Default::default()).collect(),
            received: AtomicU64::new(0),
            throttled: AtomicU64::new(0),
            subject_count: AtomicUsize::new(0),
            focused: Default::default(),
            patterns: Default::default(),
            control: Default::default(),
            lifecycle: Default::default(),
        })
    }

    fn emit(&self, e: Event) {
        (self.on_event)(&self.conn_id, e);
    }

    fn shard_index(&self, subject: &str) -> usize {
        message::subject_hash(subject) as usize % self.shards.len()
    }

    pub fn is_running(&self) -> bool {
        self.control.lock().running.is_some()
    }

    // ------------------------------------------------------------ tabs

    fn refresh_focused(&self, c: &Control) {
        let list = c
            .tabs
            .values()
            .filter(|t| !t.feed.0.lock().focus.is_empty())
            .map(|t| t.feed.clone())
            .collect();
        *self.focused.write() = Arc::new(list);
    }

    /// Feeds a tab the messages of the given subjects or branches; an empty
    /// list stops the feed.
    pub fn set_focus(&self, client: u64, subjects: Vec<String>) {
        let mut c = self.control.lock();
        {
            let tab = c.tabs.entry(client).or_default();
            let mut feed = tab.feed.0.lock();
            if feed.focus != subjects {
                feed.focus = subjects;
                feed.reset();
            }
        }
        self.refresh_focused(&c);
    }

    /// What part of the tree a tab shows. The difference is sent right away.
    pub fn set_view(&self, client: u64, view: View) {
        let running = {
            let mut c = self.control.lock();
            c.tabs.entry(client).or_default().view.set(view);
            c.running.is_some()
        };
        if running {
            self.emit_tree();
        }
    }

    pub fn remove_client(&self, client: u64) {
        let mut c = self.control.lock();
        c.tabs.remove(&client);
        self.refresh_focused(&c);
    }

    // ------------------------------------------------------------ lifecycle

    /// Starts over with these patterns. Without a client the manager carries
    /// recorded messages: an imported bundle. Without patterns it runs and
    /// receives nothing.
    pub async fn start(
        self: &Arc<Self>,
        client: Option<&async_nats::Client>,
        inbox: &str,
        patterns: &[String],
    ) -> Result<(), String> {
        let _guard = self.lifecycle.lock().await;
        self.start_locked(client, inbox, patterns).await
    }

    async fn start_locked(
        self: &Arc<Self>,
        client: Option<&async_nats::Client>,
        inbox: &str,
        patterns: &[String],
    ) -> Result<(), String> {
        self.stop_locked().await;
        let list: Vec<_> = patterns.iter().map(|p| Pattern::new(p)).collect();
        *self.patterns.write() = Arc::new(list.clone());
        self.received.store(0, Relaxed);
        self.throttled.store(0, Relaxed);
        for s in &self.shards {
            *s.lock() = Shard::default();
        }
        self.subject_count.store(0, Relaxed);
        {
            let mut c = self.control.lock();
            c.tree = Tree::default();
            c.meter = Meter::default();
            for t in c.tabs.values_mut() {
                t.feed.0.lock().reset();
                t.view.need_full = true;
            }
        }
        // Before the first message, so the tree is not empty after a restart.
        if client.is_some() {
            tokio::task::block_in_place(|| self.restore(&list));
        }

        let stop = CancellationToken::new();
        let (mut queues, mut workers) = (Vec::new(), Vec::new());
        for i in 0..self.shards.len() {
            let (tx, rx) = mpsc::channel(SHARD_QUEUE);
            queues.push(tx);
            workers.push(tokio::spawn(self.clone().work(i, rx, stop.clone())));
        }
        self.control.lock().running = Some(Running {
            stop: stop.clone(),
            queues,
            workers,
        });
        if let Some(client) = client
            && let Err(e) = self.subscribe(client, inbox, &list).await
        {
            self.stop_locked().await;
            return Err(e);
        }
        self.spawn_loop(&stop, BATCH_INTERVAL, |m| {
            m.flush_batches();
            BATCH_INTERVAL
        });
        self.spawn_loop(&stop, TREE_INTERVAL, |m| tree_interval(m.emit_tree()));
        self.spawn_loop(&stop, STATS_INTERVAL, |m| {
            m.tick();
            STATS_INTERVAL
        });
        self.spawn_loop(&stop, INBOX_PRUNE_INTERVAL, |m| {
            m.prune_inboxes(now_ms());
            INBOX_PRUNE_INTERVAL
        });
        Ok(())
    }

    /// Runs `f` after `first`, then after whatever pause it asks for.
    fn spawn_loop(
        self: &Arc<Self>,
        stop: &CancellationToken,
        first: Duration,
        f: impl Fn(&Self) -> Duration + Send + 'static,
    ) {
        let m = self.clone();
        tokio::spawn(stop.clone().run_until_cancelled_owned(async move {
            let mut next = tokio::time::Instant::now() + first;
            loop {
                tokio::time::sleep_until(next).await;
                let pause = f(&m);
                next = (next + pause).max(tokio::time::Instant::now());
            }
        }));
    }

    async fn subscribe(
        self: &Arc<Self>,
        client: &async_nats::Client,
        inbox: &str,
        patterns: &[Arc<Pattern>],
    ) -> Result<(), String> {
        let queues = match &self.control.lock().running {
            Some(r) => r.queues.clone(),
            None => return Ok(()),
        };
        let own: Arc<str> = format!("{inbox}.").into();
        let mut subs = Vec::new();
        for p in patterns {
            let sub = client.subscribe(p.pattern.clone()).await;
            let mut sub = match sub {
                Ok(s) => s,
                Err(e) => {
                    subs.iter().for_each(JoinHandle::abort);
                    return Err(format!("nats: {e}"));
                }
            };
            let (m, p, own, queues) = (self.clone(), p.clone(), own.clone(), queues.clone());
            subs.push(tokio::spawn(async move {
                while let Some(msg) = sub.next().await {
                    if own_traffic(&msg, &own) {
                        continue;
                    }
                    let seq = m.received.fetch_add(1, Relaxed) + 1;
                    let record = Record::from_nats(&msg, seq, now_ms());
                    let queue = &queues[record.hash as usize % queues.len()];
                    if queue
                        .send(Delivery {
                            record,
                            pattern: p.clone(),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }));
        }
        self.control.lock().subs = subs;
        Ok(())
    }

    fn unsubscribe(&self) {
        for s in self.control.lock().subs.drain(..) {
            s.abort();
        }
    }

    /// Stops everything and forgets the connection's messages in memory.
    pub async fn stop(&self) {
        let _guard = self.lifecycle.lock().await;
        self.stop_locked().await;
    }

    async fn stop_locked(&self) {
        self.unsubscribe();
        let Some(running) = self.control.lock().running.take() else {
            return;
        };
        running.stop.cancel();
        for w in running.workers {
            let _ = w.await;
        }
        self.flush_batches();
        self.history.drop_conn(&self.conn_id);
    }

    /// Replaces the patterns of a running manager. The tree is what this
    /// connection has seen, not what it listens to right now, so every subject
    /// keeps its history, counters and node, covered or not.
    pub async fn set_subjects(
        self: &Arc<Self>,
        client: &async_nats::Client,
        inbox: &str,
        subjects: &[String],
    ) -> Result<(), String> {
        let _guard = self.lifecycle.lock().await;
        if !self.is_running() {
            return self.start_locked(Some(client), inbox, subjects).await;
        }
        let old = self.patterns.read().clone();
        let list: Vec<_> = subjects
            .iter()
            .map(|s| match old.iter().find(|p| p.pattern == *s) {
                Some(kept) => kept.clone(),
                None => Pattern::new(s),
            })
            .collect();
        *self.patterns.write() = Arc::new(list.clone());
        // First: a message that arrives in between would count against a
        // pattern that is about to disappear.
        self.unsubscribe();
        self.subscribe(client, inbox, &list).await?;
        self.emit_tree();
        Ok(())
    }

    /// Seeds the tree from the persistent history, for the subjects the
    /// patterns cover. Only the rate stays at zero: it describes the live
    /// connection.
    fn restore(&self, patterns: &[Arc<Pattern>]) {
        let Some(db) = self.history.db() else { return };
        let recorded = match db.recorded_subjects(&self.conn_id, MAX_RESTORED) {
            Ok(r) => r,
            Err(e) => {
                // A connection without its old tree beats one that does not open.
                log!("history: subjects of {} not restored: {e}", self.conn_id);
                return;
            }
        };
        let mut c = self.control.lock();
        for r in recorded {
            // Recorded by a version that still took them for traffic.
            if one_time_subject(&r.subject) {
                continue;
            }
            let covering: Vec<_> = patterns
                .iter()
                .filter(|p| matches(&p.pattern, &r.subject))
                .collect();
            if covering.is_empty() {
                continue;
            }
            for p in covering {
                p.subjects.fetch_add(1, Relaxed);
            }
            c.tree.observe(&r.subject, r.count, 0.0, r.last.clone());
            let stats = SubjectStats {
                count: r.count,
                last: r.last,
                ..Default::default()
            };
            self.shards[self.shard_index(&r.subject)]
                .lock()
                .subjects
                .insert(r.subject.into(), stats);
            self.subject_count.fetch_add(1, Relaxed);
        }
    }

    // ------------------------------------------------------------ messages

    async fn work(
        self: Arc<Self>,
        shard: usize,
        mut rx: mpsc::Receiver<Delivery>,
        stop: CancellationToken,
    ) {
        let mut batch = Vec::with_capacity(128);
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                n = rx.recv_many(&mut batch, 128) => {
                    if n == 0 {
                        return;
                    }
                }
            }
            for d in batch.drain(..) {
                self.process(shard, d);
            }
        }
    }

    /// Count, remember, feed, record.
    fn process(&self, shard: usize, d: Delivery) {
        let rec = Arc::new(d.record);
        d.pattern.received.fetch_add(1, Relaxed);
        {
            let mut guard = self.shards[shard].lock();
            let sh = &mut *guard;
            let st = match sh.subjects.get_mut(&rec.subject) {
                Some(st) => st,
                None => {
                    self.subject_count.fetch_add(1, Relaxed);
                    for p in self.patterns.read().iter() {
                        if matches(&p.pattern, &rec.subject) {
                            p.subjects.fetch_add(1, Relaxed);
                        }
                    }
                    sh.subjects.entry(rec.subject.clone()).or_default()
                }
            };
            st.count += 1;
            st.last = Some(rec.clone());
            st.rate.hit(rec.timestamp);
            st.dirty = true;
            if !std::mem::replace(&mut st.active, true) {
                sh.active.push(rec.subject.clone());
            }
        }
        let focused = self.focused.read().clone();
        for feed in focused.iter() {
            let mut f = feed.0.lock();
            if !f.wants(&rec.subject) {
                continue;
            }
            if f.admit(&rec.subject, rec.data.len()) {
                f.batch.push(rec.clone());
            } else {
                self.throttled.fetch_add(1, Relaxed);
            }
        }
        self.history.append(&self.conn_id, rec.clone());
        self.emit(Event::Record(&rec));
    }

    /// Takes recorded messages the way live ones go, with their own times and
    /// sequence numbers, so the tree, the counters and the history end up as
    /// they were.
    pub fn ingest(&self, messages: Vec<NatsMessage>) {
        let first = self.patterns.read().first().cloned();
        let Some(pattern) = first.filter(|_| self.is_running()) else {
            return;
        };
        for m in messages {
            let Ok(data) = message::decode_payload(&m.payload, m.payload_type) else {
                continue;
            };
            let n = self.received.fetch_add(1, Relaxed) + 1;
            let record = Record::new(
                m.subject.into(),
                Bytes::from(data),
                m.headers.unwrap_or_default(),
                &m.reply,
                if m.sequence == 0 { n } else { m.sequence },
                if m.timestamp == 0 {
                    now_ms()
                } else {
                    m.timestamp
                },
            );
            let shard = record.hash as usize % self.shards.len();
            self.process(
                shard,
                Delivery {
                    record,
                    pattern: pattern.clone(),
                },
            );
        }
    }

    // ------------------------------------------------------------ ticks

    fn flush_batches(&self) {
        let out: Vec<_> = self
            .control
            .lock()
            .tabs
            .iter()
            .map(|(id, t)| (*id, std::mem::take(&mut t.feed.0.lock().batch)))
            .filter(|(_, batch)| !batch.is_empty())
            .collect();
        for (client, batch) in out {
            let mut messages: Vec<_> = batch.iter().map(|r| r.wire("")).collect();
            // The verdict the history carries too, so a row does not change
            // colour when it is read back.
            filter::annotate(&mut messages);
            self.emit(Event::Batch { client, messages });
        }
    }

    /// Carries the shards' changes into the tree.
    fn sync_tree(&self, tree: &mut Tree, now: i64) {
        for sh in &self.shards {
            let mut guard = sh.lock();
            let sh = &mut *guard;
            let subjects = &mut sh.subjects;
            sh.active.retain(|subject| {
                // It may have been forgotten since.
                let Some(st) = subjects.get_mut(subject) else {
                    return false;
                };
                let rate = st.rate.value(now);
                if std::mem::take(&mut st.dirty) || tree.rate_of(subject).is_some_and(|r| r != rate)
                {
                    tree.observe(subject, st.count, rate, st.last.clone());
                }
                st.active = rate != 0.0;
                st.active
            });
        }
    }

    /// Sends every tab the part of the change it can see. Returns the number
    /// of subjects, for the pause until the next one.
    fn emit_tree(&self) -> usize {
        let mut out = Vec::new();
        {
            let mut guard = self.control.lock();
            let c = &mut *guard;
            self.sync_tree(&mut c.tree, now_ms());
            c.tree.refresh();
            for (id, tab) in &mut c.tabs {
                out.extend(tab.view.update(&c.tree).map(|u| (*id, u)));
            }
            c.tree.clear_dirty();
        }
        for (client, update) in out {
            self.emit(Event::Tree { client, update });
        }
        self.subject_count.load(Relaxed)
    }

    /// Once a second: budgets start over and the counters go out.
    fn tick(&self) {
        {
            let mut c = self.control.lock();
            for t in c.tabs.values() {
                t.feed.0.lock().reset_second();
            }
            c.meter.tick(self.received.load(Relaxed));
            for p in self.patterns.read().iter() {
                p.meter.lock().tick(p.received.load(Relaxed));
            }
        }
        self.emit(Event::Stats(self.stats()));
    }

    pub fn stats(&self) -> Stats {
        Stats {
            received: self.received.load(Relaxed),
            throttled: self.throttled.load(Relaxed),
            subjects: self.subject_count.load(Relaxed),
            rate: self.control.lock().meter.rate(),
            history: self.history.stats(&self.conn_id),
            patterns: self
                .patterns
                .read()
                .iter()
                .map(|p| PatternStats {
                    pattern: p.pattern.clone(),
                    received: p.received.load(Relaxed),
                    subjects: p.subjects.load(Relaxed),
                    rate: p.meter.lock().rate(),
                })
                .collect(),
        }
    }

    // ------------------------------------------------------------ subjects

    /// Known subjects that contain `q` in any case, the shortest first. The
    /// system's own are left out unless `q` starts like one, or they bury what
    /// was looked for.
    pub fn find_subjects(&self, q: &str, limit: usize) -> Vec<String> {
        let q = q.to_lowercase();
        let system = q.starts_with(['$', '_']);
        let mut out = Vec::new();
        for sh in &self.shards {
            out.extend(
                sh.lock()
                    .subjects
                    .keys()
                    .filter(|s| system || !(s.starts_with('$') || s.starts_with("_INBOX")))
                    .filter(|s| s.to_lowercase().contains(&q))
                    .map(|s| s.to_string()),
            );
        }
        out.sort_by(|a, b| (a.len(), a).cmp(&(b.len(), b)));
        out.truncate(limit);
        out
    }

    /// Drops subjects from the tree and the counters; the caller has cleared
    /// their history.
    pub fn forget(&self, subjects: &[String]) {
        let gone: HashSet<&str> = subjects.iter().map(String::as_str).collect();
        let mut removed = Vec::new();
        let mut left = 0;
        for sh in &self.shards {
            let mut sh = sh.lock();
            let known = subjects
                .iter()
                .filter(|s| sh.subjects.contains_key(s.as_str()));
            removed.extend(known);
            sh.subjects.retain(|s, _| !gone.contains(&**s));
            sh.active.retain(|s| !gone.contains(&**s));
            left += sh.subjects.len();
        }
        if removed.is_empty() {
            return;
        }
        self.subject_count.store(left, Relaxed);
        {
            let mut c = self.control.lock();
            for s in removed {
                c.tree.remove(s);
            }
            c.tabs.values_mut().for_each(|t| t.view.dirty = true);
        }
        self.emit_tree();
    }

    /// Takes inboxes that fell silent out of the tree. A client may use a new
    /// one for every request, so they would only ever accumulate. What was
    /// received on them stays in the history.
    fn prune_inboxes(&self, now: i64) {
        let oldest = now - INBOX_IDLE.as_millis() as i64;
        let mut idle = Vec::new();
        for sh in &self.shards {
            let sh = sh.lock();
            let silent = sh.subjects.iter().filter(|(s, st)| {
                s.starts_with("_INBOX.") && st.last.as_ref().is_none_or(|r| r.timestamp < oldest)
            });
            idle.extend(silent.map(|(s, _)| s.to_string()));
        }
        self.forget(&idle);
    }

    /// Empties the tree and the counters per subject, as if the connection had
    /// just been opened. The subscriptions stay.
    pub fn forget_all(&self) {
        for sh in &self.shards {
            *sh.lock() = Shard::default();
        }
        self.subject_count.store(0, Relaxed);
        for p in self.patterns.read().iter() {
            p.subjects.store(0, Relaxed);
        }
        {
            let mut c = self.control.lock();
            c.tree = Tree::default();
            c.tabs.values_mut().for_each(|t| t.view.need_full = true);
        }
        self.emit_tree();
    }
}

/// Slows the tree feed down as the tree grows, so a huge subject space does
/// not saturate the socket and the browser's main thread.
fn tree_interval(subjects: usize) -> Duration {
    match subjects {
        0..=2_000 => TREE_INTERVAL,
        2_001..=10_000 => Duration::from_secs(1),
        _ => Duration::from_secs(2),
    }
}

/// Tells the messages a wildcard sees that nobody published to be read:
///
/// - a JetStream consumer's delivery: it carries the subject it was stored
///   under, so a subscription matching the consumer's inbox would take a
///   stored message -- the explorer's own browsing included -- for a new one;
/// - the server's control messages to an inbox: a status and no payload;
/// - replies to the explorer's own requests, on its inbox prefix;
/// - the explorer's own calls into the system's subjects, which are answered
///   on that inbox. What it publishes to an ordinary subject is traffic;
/// - acknowledgements and the answers to a server's own MQTT calls, see
///   [`one_time_subject`].
fn own_traffic(msg: &async_nats::Message, inbox: &str) -> bool {
    let reply = msg.reply.as_deref().unwrap_or("");
    reply.starts_with("$JS.ACK.")
        || one_time_subject(&msg.subject)
        || (msg.payload.is_empty() && msg.status.is_some())
        || msg.subject.starts_with(inbox)
        || (msg.subject.starts_with('$') && reply.starts_with(inbox))
}

/// Tells the subjects the server makes up for a single message: the
/// acknowledgement of a delivery, which names that delivery, and the answer to
/// a JetStream call of its MQTT side. One MQTT message with QoS 1 leaves
/// several of them, and none is ever seen again.
fn one_time_subject(subject: &str) -> bool {
    subject.starts_with("$JS.ACK.") || subject.starts_with("$MQTT.JSA.")
}

#[cfg(test)]
mod tests {
    use super::*;

    type Log = Arc<Mutex<Vec<(u64, TreeUpdate)>>>;

    fn manager() -> (Arc<Manager>, Log) {
        let log = Log::default();
        let sink = log.clone();
        let m = Manager::new(
            "c",
            Arc::new(History::with_shards(0, 0, 2)),
            Arc::new(move |_, e| {
                if let Event::Tree { client, update } = e {
                    sink.lock().push((client, update));
                }
            }),
        );
        (m, log)
    }

    fn msg(subject: &str, payload: &str) -> NatsMessage {
        NatsMessage {
            subject: subject.into(),
            payload: payload.into(),
            timestamp: now_ms(),
            ..Default::default()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ingest_counts_and_forgets() {
        let (m, log) = manager();
        m.start(None, "", &[">".into()]).await.unwrap();
        m.set_view(
            1,
            View {
                all: true,
                ..Default::default()
            },
        );
        m.ingest(vec![
            msg("a.b", "1"),
            msg("a.b", "2"),
            msg("a.c", "3"),
            msg("$SYS.x", "4"),
        ]);
        let st = m.stats();
        assert_eq!((st.received, st.subjects, st.history.messages), (4, 3, 4));
        assert_eq!(st.patterns[0].subjects, 3);
        assert_eq!(m.find_subjects("", 10), ["a.b", "a.c"]);
        assert_eq!(m.find_subjects("$s", 10), ["$SYS.x"]);
        m.emit_tree();
        log.lock().clear();
        m.forget(&["a.b".into(), "never.seen".into()]);
        assert_eq!(m.stats().subjects, 2);
        assert_eq!(log.lock()[0].1.removed, ["a.b".into()]);
        m.forget_all();
        let last = log.lock().pop().unwrap().1;
        assert!(last.full && last.entries.is_empty());
        m.stop().await;
        assert_eq!(m.stats().history.messages, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_inboxes_leave_the_tree() {
        let (m, _) = manager();
        m.start(None, "", &[">".into()]).await.unwrap();
        m.ingest(vec![msg("_INBOX.a.1", "1"), msg("plant.temp", "2")]);
        m.prune_inboxes(now_ms());
        assert_eq!(m.stats().subjects, 2);
        m.prune_inboxes(now_ms() + INBOX_IDLE.as_millis() as i64 + 1000);
        let st = m.stats();
        assert_eq!((st.subjects, st.history.messages), (1, 2));
        assert_eq!(m.find_subjects("", 10), ["plant.temp"]);
        m.stop().await;
    }

    #[test]
    fn budgets() {
        let mut f = FeedState {
            focus: vec!["a".into()],
            ..Default::default()
        };
        assert!(f.wants("a") && f.wants("a.b") && !f.wants("ab"));
        let s: Arc<str> = "a".into();
        assert_eq!((0..100).filter(|_| f.admit(&s, 1)).count(), MAX_PER_SUBJECT);
        f.reset_second();
        // The first always fits; a repeat past half the bytes does not.
        assert!(f.admit(&s, MAX_BYTES_PER_CLIENT * 2));
        assert!(!f.admit(&"b".into(), 1));
        f.reset_second();
        let admitted = (0..3000)
            .filter(|i| f.admit(&format!("a.{i}").into(), 1))
            .count();
        assert_eq!(admitted, MAX_PER_CLIENT);
    }

    #[test]
    fn own_messages() {
        let m =
            |subject: &str, reply: &str, payload: &'static str, status: bool| async_nats::Message {
                subject: subject.into(),
                reply: (!reply.is_empty()).then(|| reply.into()),
                payload: payload.into(),
                headers: None,
                status: status.then_some(async_nats::StatusCode::IDLE_HEARTBEAT),
                description: None,
                length: 0,
            };
        for (msg, own) in [
            (m("orders", "$JS.ACK.S.C.1", "x", false), true),
            (m("_INBOX.other", "", "", true), true),
            (m("_INBOX.me.1", "", "x", false), true),
            (m("$JS.API.INFO", "_INBOX.me.1", "", false), true),
            (m("$JS.API.INFO", "_INBOX.other.1", "", false), false),
            (m("orders", "_INBOX.me.1", "x", false), false),
            (m("$JS.ACK.S.C.1.2.3.4.0", "", "", false), true),
            (m("$MQTT.JSA.srv.MS.abc", "", "{}", false), true),
            (m("$MQTT.msgs.plant.temp", "", "21", false), false),
        ] {
            assert_eq!(own_traffic(&msg, "_INBOX.me."), own, "{}", msg.subject);
        }
    }
}
