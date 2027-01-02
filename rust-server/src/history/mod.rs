//! Recent messages per connection and subject, so the browser pulls what it
//! looks at instead of receiving everything. Memory is the live source; an
//! optional SQLite copy reaches back further.

pub mod db;
pub mod owner;
pub mod persistence;

use std::cmp::Ordering as Cmp;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use parking_lot::{Mutex, MutexGuard, RwLock};
use serde::Serialize;

use crate::filter::Program;
use crate::message::{Kind, NatsMessage, Record, subject_hash};
use crate::subject::is_below;

use db::{Db, DbStats};

pub const DEFAULT_MAX_BYTES: usize = 256 << 20;
pub const DEFAULT_MAX_PER_SUBJECT: usize = 10_000;

#[derive(Debug, Default, Clone, Serialize)]
pub struct Stats {
    pub messages: usize,
    pub bytes: usize,
    pub subjects: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db: Option<DbStats>,
}

struct Entry {
    id: u64,
    size: usize,
    rec: Arc<Record>,
}

#[derive(Default)]
struct ConnHist {
    subjects: HashMap<Arc<str>, VecDeque<Entry>, ahash::RandomState>,
    count: usize,
    bytes: usize,
}

/// Where the FIFO finds an entry again. The entry is dead when it is no
/// longer the head of its subject's queue: both orders are arrival order, so
/// the oldest live message of the shard is always the head of its subject.
struct FifoRef {
    id: u64,
    conn: Arc<str>,
    subject: Arc<str>,
}

/// The subjects whose hash lands on it. One arrival-ordered FIFO enforces the
/// byte budget over all connections.
#[derive(Default)]
struct Shard {
    max_bytes: usize,
    max_per_subject: usize,
    bytes: usize,
    count: usize,
    next_id: u64,
    fifo: VecDeque<FifoRef>,
    conns: HashMap<Arc<str>, ConnHist, ahash::RandomState>,
}

impl Shard {
    fn append(&mut self, conn: &Arc<str>, rec: Arc<Record>) {
        let size = rec.bytes();
        self.next_id += 1;
        let id = self.next_id;
        let ch = self.conns.entry(conn.clone()).or_default();
        let buf = ch.subjects.entry(rec.subject.clone()).or_default();
        self.fifo.push_back(FifoRef {
            id,
            conn: conn.clone(),
            subject: rec.subject.clone(),
        });
        buf.push_back(Entry { id, size, rec });
        ch.count += 1;
        ch.bytes += size;
        self.count += 1;
        self.bytes += size;
        if buf.len() > self.max_per_subject
            && let Some(old) = buf.pop_front()
        {
            ch.count -= 1;
            ch.bytes -= old.size;
            self.count -= 1;
            self.bytes -= old.size;
        }
        while self.bytes > self.max_bytes {
            let Some(oldest) = self.fifo.pop_front() else {
                break;
            };
            self.evict(&oldest);
        }
        // Entries that left through the per-subject cap stay in the FIFO as
        // dead references; sweep them once they outnumber the live ones.
        if self.fifo.len() > 2 * self.count + 4096 {
            let conns = &self.conns;
            self.fifo.retain(|r| {
                conns
                    .get(&r.conn)
                    .and_then(|c| c.subjects.get(&r.subject))
                    .and_then(|b| b.front())
                    .is_some_and(|head| head.id <= r.id)
            });
        }
    }

    fn evict(&mut self, r: &FifoRef) {
        let Some(ch) = self.conns.get_mut(&r.conn) else {
            return;
        };
        let Some(buf) = ch.subjects.get_mut(&r.subject) else {
            return;
        };
        if buf.front().is_some_and(|e| e.id == r.id)
            && let Some(e) = buf.pop_front()
        {
            ch.count -= 1;
            ch.bytes -= e.size;
            self.count -= 1;
            self.bytes -= e.size;
        }
        // A subject without messages is forgotten, or subjects that are used
        // once would pile up outside the budget.
        if buf.is_empty() {
            ch.subjects.remove(&r.subject);
        }
    }

    /// Forgets the subjects of a connection `gone` selects and names them.
    fn drop_where(&mut self, conn: &str, gone: impl Fn(&str) -> bool) -> Vec<String> {
        let Some(ch) = self.conns.get_mut(conn) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let (mut count, mut bytes) = (0, 0);
        ch.subjects.retain(|subject, buf| {
            if !gone(subject) {
                return true;
            }
            count += buf.len();
            bytes += buf.iter().map(|e| e.size).sum::<usize>();
            out.push(subject.to_string());
            false
        });
        ch.count -= count;
        ch.bytes -= bytes;
        self.count -= count;
        self.bytes -= bytes;
        if ch.subjects.is_empty() {
            self.conns.remove(conn);
        }
        out
    }
}

/// Walks one subject's queue from newest to oldest inside a merge.
struct Cursor<'a> {
    buf: &'a VecDeque<Entry>,
    i: usize,
}

impl Cursor<'_> {
    fn rec(&self) -> &Record {
        &self.buf[self.i].rec
    }
    fn key(&self) -> (i64, u64) {
        (self.rec().timestamp, self.rec().sequence)
    }
}

impl PartialEq for Cursor<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.key() == o.key()
    }
}
impl Eq for Cursor<'_> {}
impl PartialOrd for Cursor<'_> {
    fn partial_cmp(&self, o: &Self) -> Option<Cmp> {
        Some(self.cmp(o))
    }
}
impl Ord for Cursor<'_> {
    fn cmp(&self, o: &Self) -> Cmp {
        self.key().cmp(&o.key())
    }
}

/// How many entries of a queue are older than the cursor sequence (0: all).
fn end_before(buf: &VecDeque<Entry>, before: u64) -> usize {
    if before == 0 {
        buf.len()
    } else {
        buf.partition_point(|e| e.rec.sequence < before)
    }
}

/// ASCII case-insensitive substring test; `needle` must be lower case.
fn contains_fold(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || hay.windows(needle.len()).any(|w| {
            w.iter()
                .zip(needle)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        })
}

/// The message history: memory, split into shards by subject so busy
/// connections do not serialise on one lock, and behind it the database,
/// which can be opened and closed while the server runs.
pub struct History {
    shards: Vec<Mutex<Shard>>,
    db: RwLock<Option<Arc<Db>>>,
    /// Decides what reaches the disk. Memory is never filtered: the live feed
    /// and the tree show what actually arrives.
    persist: RwLock<Option<Arc<Program>>>,
    /// The names of the connections opened since the start; see `owner`.
    owners: Mutex<HashMap<String, String>>,
    claiming: Mutex<()>,
    /// Where the database is, also while it is switched off.
    file: OnceLock<PathBuf>,
}

impl History {
    /// One shard per CPU, at most 16; zero picks the default budget.
    pub fn new(max_bytes: usize) -> Self {
        let cpus = std::thread::available_parallelism().map_or(4, |n| n.get());
        Self::with_shards(max_bytes, 0, cpus.min(16))
    }

    pub fn with_shards(max_bytes: usize, max_per_subject: usize, shards: usize) -> Self {
        let or = |n: usize, d: usize| if n == 0 { d } else { n };
        let shards = shards.max(1);
        History {
            shards: (0..shards)
                .map(|_| {
                    Mutex::new(Shard {
                        max_bytes: or(max_bytes, DEFAULT_MAX_BYTES) / shards,
                        max_per_subject: or(max_per_subject, DEFAULT_MAX_PER_SUBJECT),
                        ..Default::default()
                    })
                })
                .collect(),
            db: RwLock::new(None),
            persist: RwLock::new(None),
            owners: Default::default(),
            claiming: Mutex::new(()),
            file: OnceLock::new(),
        }
    }

    fn shard(&self, hash: u32) -> &Mutex<Shard> {
        &self.shards[hash as usize % self.shards.len()]
    }

    fn lock_all(&self) -> Vec<MutexGuard<'_, Shard>> {
        self.shards.iter().map(|s| s.lock()).collect()
    }

    pub fn append(&self, conn: &Arc<str>, rec: Arc<Record>) {
        self.shard(rec.hash).lock().append(conn, rec.clone());
        let Some(db) = self.db() else { return };
        // Before the queue, not in the writer: what the filter excludes never
        // takes up queue budget, so it cannot push out what is being kept.
        let filter = self.persist.read().clone();
        if filter.is_some_and(|p| !p.matches(&rec)) {
            db.count_filtered();
            return;
        }
        db.enqueue(conn, rec);
    }

    /// Up to `limit` messages on exactly `subject`, oldest first; `before`
    /// pages backwards by sequence.
    pub fn subject(
        &self,
        conn: &str,
        subject: &str,
        limit: usize,
        before: u64,
    ) -> Vec<NatsMessage> {
        let sh = self.shard(subject_hash(subject)).lock();
        let Some(buf) = sh.conns.get(conn).and_then(|c| c.subjects.get(subject)) else {
            return Vec::new();
        };
        let end = end_before(buf, before);
        buf.range(end.saturating_sub(limit)..end)
            .map(|e| e.rec.wire(conn))
            .collect()
    }

    /// The newest messages on the selected subjects that pass `keep`, newest
    /// first. All shards stay locked so the snapshot is consistent.
    fn merge(
        &self,
        conn: &str,
        limit: usize,
        before: u64,
        select: impl Fn(&str) -> bool,
        keep: impl Fn(&Record) -> bool,
    ) -> Vec<NatsMessage> {
        let shards = self.lock_all();
        let mut heap: BinaryHeap<Cursor> = shards
            .iter()
            .filter_map(|s| s.conns.get(conn))
            .flat_map(|c| &c.subjects)
            .filter(|(s, _)| select(s))
            .filter_map(|(_, buf)| {
                let i = end_before(buf, before).checked_sub(1)?;
                Some(Cursor { buf, i })
            })
            .collect();
        let mut out = Vec::new();
        while out.len() < limit {
            let Some(mut top) = heap.pop() else { break };
            if keep(top.rec()) {
                out.push(top.rec().wire(conn));
            }
            if let Some(i) = top.i.checked_sub(1) {
                top.i = i;
                heap.push(top);
            }
        }
        out
    }

    /// The newest messages strictly below `prefix`, newest first.
    pub fn branch(&self, conn: &str, prefix: &str, limit: usize, before: u64) -> Vec<NatsMessage> {
        self.merge(conn, limit, before, |s| is_below(s, prefix), |_| true)
    }

    /// The newest messages on `subject` or below it (everything when empty)
    /// whose subject or text contains `q`.
    pub fn search(
        &self,
        conn: &str,
        subject: &str,
        q: &str,
        limit: usize,
        before: u64,
    ) -> Vec<NatsMessage> {
        // A trailing * is prefix syntax of the indexed search.
        let needle = q.strip_suffix('*').unwrap_or(q).to_lowercase();
        let needle = needle.as_bytes();
        self.merge(
            conn,
            limit,
            before,
            |s| subject.is_empty() || s == subject || is_below(s, subject),
            |r| {
                contains_fold(r.subject.as_bytes(), needle)
                    || (r.kind() != Kind::Binary && contains_fold(&r.data, needle))
            },
        )
    }

    /// Everything in memory for a connection, newest first.
    pub fn dump(&self, conn: &str, limit: usize) -> Vec<NatsMessage> {
        self.merge(conn, limit, 0, |_| true, |_| true)
    }

    /// Forgets a connection in memory only: closing a connection must not
    /// delete what was recorded of it.
    pub fn drop_conn(&self, conn: &str) {
        for s in &self.shards {
            s.lock().drop_where(conn, |_| true);
        }
    }

    /// Forgets a connection -- or everything, when `conn` is empty -- in
    /// memory and on disk.
    pub fn drop_recorded(&self, conn: &str) -> rusqlite::Result<()> {
        if conn.is_empty() {
            for s in &self.shards {
                let mut s = s.lock();
                s.conns.clear();
                s.fifo.clear();
                (s.bytes, s.count) = (0, 0);
            }
        } else {
            self.drop_conn(conn);
        }
        match self.db() {
            Some(db) => db.delete_connection(conn),
            None => Ok(()),
        }
    }

    /// Forgets a subject and, with `branch`, everything below it, in memory
    /// and on disk. Returns the subjects memory held.
    pub fn drop_matching(&self, conn: &str, subject: &str, branch: bool) -> Vec<String> {
        if subject.is_empty() {
            return Vec::new();
        }
        let gone = self
            .shards
            .iter()
            .flat_map(|s| {
                s.lock()
                    .drop_where(conn, |s| s == subject || (branch && is_below(s, subject)))
            })
            .collect::<HashSet<_>>();
        if let Some(db) = self.db()
            && let Err(e) = db.delete_subject(conn, subject, branch)
        {
            crate::log!("history db: clearing {subject}: {e}");
        }
        gone.into_iter().collect()
    }

    pub fn stats(&self, conn: &str) -> Stats {
        let mut st = Stats::default();
        for s in &self.shards {
            let s = s.lock();
            if let Some(c) = s.conns.get(conn) {
                st.messages += c.count;
                st.bytes += c.bytes;
                st.subjects += c.subjects.len();
            }
        }
        st.db = self.db().map(|db| db.stats());
        st
    }

    /// The database messages are copied to, when one is switched on.
    pub fn db(&self) -> Option<Arc<Db>> {
        self.db.read().clone()
    }

    fn set_persist_filter(&self, p: Option<Arc<Program>>) {
        *self.persist.write() = p;
    }

    /// The expression deciding what is written to disk, empty for everything.
    pub fn persist_filter(&self) -> String {
        self.persist
            .read()
            .as_ref()
            .map_or(String::new(), |p| p.expr.clone())
    }
}

#[cfg(test)]
pub(crate) fn test_record(subject: &str, payload: &str, seq: u64, ts: i64) -> Arc<Record> {
    Arc::new(Record::new(
        subject.into(),
        payload.to_string().into(),
        Default::default(),
        "",
        seq,
        ts,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(h: &History, conn: &str, items: &[(&str, &str)]) {
        let conn: Arc<str> = conn.into();
        for (i, (s, p)) in items.iter().enumerate() {
            h.append(&conn, test_record(s, p, i as u64 + 1, 1000 + i as i64));
        }
    }

    #[test]
    fn evicted_subjects_are_forgotten() {
        let h = History::with_shards(64 << 10, 0, 1);
        let names: Vec<_> = (0..5000).map(|i| format!("once.{i}")).collect();
        let items: Vec<_> = names.iter().map(|n| (n.as_str(), "x")).collect();
        fill(&h, "c", &items);
        let st = h.stats("c");
        assert!(st.messages > 0 && st.messages < 5000);
        assert_eq!(st.subjects, st.messages);
    }

    #[test]
    fn subject_pages_backwards() {
        let h = History::with_shards(0, 0, 4);
        let items: Vec<_> = (0..10).map(|_| ("a.b", "x")).collect();
        fill(&h, "c", &items);
        let page = h.subject("c", "a.b", 3, 0);
        assert_eq!(
            page.iter().map(|m| m.sequence).collect::<Vec<_>>(),
            [8, 9, 10]
        );
        let page = h.subject("c", "a.b", 3, 8);
        assert_eq!(
            page.iter().map(|m| m.sequence).collect::<Vec<_>>(),
            [5, 6, 7]
        );
        assert!(h.subject("other", "a.b", 3, 0).is_empty());
    }

    #[test]
    fn branch_is_strictly_below_and_newest_first() {
        let h = History::with_shards(0, 0, 4);
        fill(
            &h,
            "c",
            &[("a", "1"), ("a.b", "2"), ("ab.c", "3"), ("a.c.d", "4")],
        );
        let seqs: Vec<_> = h
            .branch("c", "a", 10, 0)
            .iter()
            .map(|m| m.sequence)
            .collect();
        assert_eq!(seqs, [4, 2]);
        let seqs: Vec<_> = h
            .branch("c", "a", 10, 4)
            .iter()
            .map(|m| m.sequence)
            .collect();
        assert_eq!(seqs, [2]);
    }

    #[test]
    fn per_subject_cap_and_accounting() {
        let h = History::with_shards(0, 5, 1);
        let items: Vec<_> = (0..20_000).map(|_| ("a", "x")).collect();
        fill(&h, "c", &items);
        assert_eq!(h.stats("c").messages, 5);
        // Dead references are swept instead of piling up.
        assert!(h.shards[0].lock().fifo.len() <= 2 * 5 + 4097);
    }

    #[test]
    fn byte_budget_evicts_the_oldest() {
        let size = test_record("a", "x", 1, 1).bytes();
        let h = History::with_shards(size * 3, 0, 1);
        fill(&h, "c", &[("a", "x"), ("b", "x"), ("a", "x"), ("b", "x")]);
        let st = h.stats("c");
        assert_eq!((st.messages, st.bytes), (3, 3 * size));
        assert_eq!(h.subject("c", "a", 10, 0)[0].sequence, 3);
    }

    #[test]
    fn search_folds_case() {
        let h = History::with_shards(0, 0, 2);
        fill(
            &h,
            "c",
            &[
                ("plant.a", "Hello World"),
                ("plant.b", "nope"),
                ("office", "hello"),
            ],
        );
        assert_eq!(h.search("c", "", "HELLO", 10, 0).len(), 2);
        assert_eq!(h.search("c", "plant", "hello*", 10, 0).len(), 1);
        assert_eq!(h.search("c", "", "plant.b", 10, 0).len(), 1);
    }

    #[test]
    fn dropping_keeps_the_rest() {
        let h = History::with_shards(0, 0, 2);
        fill(&h, "c", &[("a", "1"), ("a.b", "2"), ("z", "3")]);
        let mut gone = h.drop_matching("c", "a", true);
        gone.sort();
        assert_eq!(gone, ["a", "a.b"]);
        assert_eq!(h.stats("c").messages, 1);
        // The subject starts over; the old FIFO references must not hit it.
        let conn: Arc<str> = "c".into();
        h.append(&conn, test_record("a", "new", 9, 9));
        assert_eq!(h.subject("c", "a", 10, 0).len(), 1);
        h.drop_conn("c");
        assert_eq!(h.stats("c").messages, 0);
    }
}
