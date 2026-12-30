//! The SQLite copy of the history. Writes are asynchronous and batched: the
//! hot path only enqueues, a writer thread inserts in transactions, and a full
//! queue drops rather than blocks. The schema is the Go server's, so either
//! server opens the other's file.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::time::{Duration, Instant};

use bytes::Bytes;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, Row, ToSql, params, params_from_iter};
use serde::Serialize;

use super::owner::Owner;
use crate::godur;
use crate::message::{Headers, Kind, NatsMessage, Record, now_ms};

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStats {
    pub path: String,
    pub messages: i64,
    pub bytes: u64,
    /// Oldest message kept, unix ms; 0 when empty.
    pub oldest: i64,
    /// Not persisted because the writer fell behind.
    pub dropped: i64,
    /// Excluded by the persist filter: a choice, not a loss.
    pub filtered: i64,
    pub queued: i64,
    pub queue_bytes: i64,
    pub retention: String,
    pub max_bytes: i64,
    /// Deleted for size before their retention was up.
    pub trimmed: i64,
}

const BATCH: usize = 2000;
const FLUSH_EVERY: Duration = Duration::from_millis(250);
const CLEANUP_EVERY: Duration = Duration::from_secs(60);
/// How much of a burst the writer buffers before it starts dropping.
pub const DEFAULT_QUEUE_BYTES: i64 = 64 << 20;
/// What a pending record costs beyond its payload.
const QUEUED_OVERHEAD: i64 = 128;
const TRIM_CHUNK: i64 = 5000;
const TRIM_ROUNDS: usize = 20;
/// What a trim brings the database down to, as a share of the cap.
const TRIM_TARGET: f64 = 0.9;
const FTS_SCHEMA_VERSION: i64 = 2;
const ROLLUP_MAX_FIELDS: usize = 16;
const ROLLUP_RETENTION: Duration = Duration::from_secs(90 * 24 * 3600);
/// Bounds what a restore pulls back into memory per subject.
const MAX_RESTORED_PAYLOAD: i64 = 4 << 10;

struct Queued {
    conn: Arc<str>,
    rec: Arc<Record>,
    size: i64,
}

enum Job {
    Write(Queued),
    Flush(SyncSender<()>),
    Stop,
}

/// The state the writer shares with everyone else.
struct Shared {
    path: PathBuf,
    retention_ms: AtomicU64,
    max_bytes: AtomicI64,
    full_text: AtomicBool,
    rollup_keep: Duration,
    queued: AtomicI64,
    queue_budget: AtomicI64,
    dropped: AtomicI64,
    filtered: AtomicI64,
    trimmed: AtomicI64,
    count: AtomicI64,
}

pub struct Db {
    shared: Arc<Shared>,
    tx: Sender<Job>,
    writer: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Idle connections for readers.
    pool: Mutex<Vec<Connection>>,
}

/// A subject the database holds messages for, with its newest message --
/// absent when its payload was too large to bring back.
pub struct RecordedSubject {
    pub subject: String,
    pub count: usize,
    pub last: Option<Arc<Record>>,
}

/// One minute of one numeric field.
#[derive(Debug, Clone, PartialEq)]
pub struct RollupPoint {
    pub t: i64,
    pub min: f64,
    pub max: f64,
    pub avg: f64,
    pub count: i64,
}

/// What a page covers: one subject, that and everything under it, or only
/// what is under it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scope {
    Subject,
    WithBelow,
    Below,
}

/// A time range, and optionally the message to continue before. The cursor is
/// a timestamp and a sequence: sequences start over with every reconnect.
#[derive(Debug, Clone, Copy, Default)]
pub struct Page {
    pub from: i64,
    pub to: i64,
    pub before_ts: i64,
    pub before_seq: u64,
    pub limit: usize,
}

const COLUMNS: &str = "subject, ts, seq, kind, data, headers";

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let c = Connection::open(path)?;
    c.busy_timeout(Duration::from_secs(5))?;
    c.pragma_update(None, "journal_mode", "WAL")?;
    c.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(c)
}

const OWNER_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS connections (
    conn TEXT PRIMARY KEY,
    name TEXT NOT NULL
) WITHOUT ROWID";

fn owner(c: &Connection, conn: &str) -> rusqlite::Result<Owner> {
    let name = "SELECT name FROM connections WHERE conn = ?";
    if let Some(name) = c.query_row(name, [conn], |r| r.get(0)).optional()? {
        return Ok(Owner::Name(name));
    }
    let recorded = "SELECT EXISTS (SELECT 1 FROM messages WHERE conn = ?)";
    let any = c.query_row(recorded, [conn], |r| r.get(0))?;
    Ok(if any { Owner::Unnamed } else { Owner::Nobody })
}

/// Asks a database that is switched off.
pub fn owner_in_file(path: &Path, conn: &str) -> rusqlite::Result<Owner> {
    let c = open(path)?;
    c.execute_batch(OWNER_SCHEMA)?;
    owner(&c, conn)
}

const TRIGGERS: &str = "
    CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
        INSERT INTO messages_fts(rowid, subject, body)
        VALUES (new.id, new.subject, CASE WHEN new.kind = 'binary' THEN '' ELSE CAST(new.data AS TEXT) END);
    END;
    CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
        INSERT INTO messages_fts(messages_fts, rowid, subject, body) VALUES ('delete', old.id, old.subject, '');
    END;";

fn ensure_schema(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS messages (
            id      INTEGER PRIMARY KEY,
            conn    TEXT NOT NULL,
            subject TEXT NOT NULL,
            ts      INTEGER NOT NULL,
            seq     INTEGER NOT NULL,
            kind    TEXT NOT NULL,
            data    BLOB NOT NULL,
            headers TEXT
        );
        CREATE INDEX IF NOT EXISTS messages_subject_ts ON messages (conn, subject, ts);
        CREATE INDEX IF NOT EXISTS messages_ts ON messages (ts);
        CREATE TABLE IF NOT EXISTS rollups (
            conn    TEXT NOT NULL,
            subject TEXT NOT NULL,
            field   TEXT NOT NULL,
            minute  INTEGER NOT NULL,
            min     REAL NOT NULL,
            max     REAL NOT NULL,
            sum     REAL NOT NULL,
            count   INTEGER NOT NULL,
            PRIMARY KEY (conn, subject, field, minute)
        ) WITHOUT ROWID;
        CREATE INDEX IF NOT EXISTS rollups_minute ON rollups (minute);",
    )?;
    c.execute_batch(OWNER_SCHEMA)?;
    let version: i64 = c.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < FTS_SCHEMA_VERSION {
        // Version 1 indexed the table directly and cannot be rebuilt.
        c.execute_batch(
            "DROP TRIGGER IF EXISTS messages_ai;
             DROP TRIGGER IF EXISTS messages_ad;
             DROP TABLE IF EXISTS messages_fts;
             DROP VIEW IF EXISTS messages_fts_src;",
        )?;
    }
    c.execute_batch(
        "CREATE VIEW IF NOT EXISTS messages_fts_src AS
            SELECT id, subject, CASE WHEN kind = 'binary' THEN '' ELSE CAST(data AS TEXT) END AS body FROM messages;
        CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
            subject, body, content='messages_fts_src', content_rowid='id', tokenize='unicode61'
        );",
    )?;
    c.execute_batch(TRIGGERS)?;
    if version < FTS_SCHEMA_VERSION {
        let rows: i64 = c.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        if rows > 0 {
            c.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')")?;
        }
        c.pragma_update(None, "user_version", FTS_SCHEMA_VERSION)?;
    }
    Ok(())
}

impl Db {
    /// Opens or creates the database and starts the writer.
    pub fn open(path: impl Into<PathBuf>, retention: Duration) -> rusqlite::Result<Arc<Db>> {
        let path = path.into();
        let conn = open(&path)?;
        ensure_schema(&conn)?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))?;
        let rollup_keep = std::env::var("ROLLUP_RETENTION")
            .ok()
            .and_then(|v| godur::parse(v.trim()))
            .filter(|d| !d.is_zero())
            .unwrap_or(ROLLUP_RETENTION);
        let shared = Arc::new(Shared {
            path,
            retention_ms: AtomicU64::new(retention.as_millis() as u64),
            max_bytes: AtomicI64::new(0),
            full_text: AtomicBool::new(true),
            rollup_keep,
            queued: AtomicI64::new(0),
            queue_budget: AtomicI64::new(DEFAULT_QUEUE_BYTES),
            dropped: AtomicI64::new(0),
            filtered: AtomicI64::new(0),
            trimmed: AtomicI64::new(0),
            count: AtomicI64::new(count),
        });
        // Unbounded in entries: the byte budget is the limit.
        let (tx, rx) = channel();
        let writer = {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("history-db".into())
                .spawn(move || shared.write_loop(conn, rx))
                .expect("spawn the history writer")
        };
        Ok(Arc::new(Db {
            shared,
            tx,
            writer: Mutex::new(Some(writer)),
            pool: Mutex::new(Vec::new()),
        }))
    }

    /// Hands a record to the writer. Over the budget it is dropped and
    /// counted: stalling the live feed for a slow disk would be worse.
    pub fn enqueue(&self, conn: &Arc<str>, rec: Arc<Record>) {
        let s = &self.shared;
        let size = rec.data.len() as i64 + rec.subject.len() as i64 + QUEUED_OVERHEAD;
        let sent = s.queued.fetch_add(size, Relaxed) + size <= s.queue_budget.load(Relaxed)
            && self
                .tx
                .send(Job::Write(Queued {
                    conn: conn.clone(),
                    rec,
                    size,
                }))
                .is_ok();
        if !sent {
            s.queued.fetch_sub(size, Relaxed);
            s.dropped.fetch_add(1, Relaxed);
        }
    }

    pub fn owner(&self, conn: &str) -> rusqlite::Result<Owner> {
        self.with(|c| owner(c, conn))
    }

    pub fn save_owner(&self, conn: &str, name: &str) -> rusqlite::Result<()> {
        let sql = "INSERT OR REPLACE INTO connections (conn, name) VALUES (?, ?)";
        self.with(|c| c.execute(sql, [conn, name]).map(drop))
    }

    pub fn count_filtered(&self) {
        self.shared.filtered.fetch_add(1, Relaxed);
    }

    /// Blocks until everything queued so far has been written.
    pub fn flush(&self) {
        let (tx, rx) = sync_channel(1);
        if self.tx.send(Job::Flush(tx)).is_ok() {
            let _ = rx.recv();
        }
    }

    /// Stops the writer after it has drained the queue.
    pub fn close(&self) {
        let _ = self.tx.send(Job::Stop);
        if let Some(w) = self.writer.lock().take() {
            let _ = w.join();
        }
        self.pool.lock().clear();
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        let idle = self.pool.lock().pop();
        let c = match idle {
            Some(c) => c,
            None => open(&self.shared.path)?,
        };
        let out = f(&c);
        let mut pool = self.pool.lock();
        if pool.len() < 4 {
            pool.push(c);
        }
        out
    }

    fn messages(
        &self,
        conn: &str,
        sql: &str,
        args: &[&dyn ToSql],
    ) -> rusqlite::Result<Vec<NatsMessage>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(sql)?;
            stmt.query_map(params_from_iter(args), |r| Ok(record_of(r)?.wire(conn)))?
                .collect()
        })
    }

    /// A page of a time range, newest first.
    pub fn range(
        &self,
        conn: &str,
        subject: &str,
        scope: Scope,
        p: Page,
    ) -> rusqlite::Result<Vec<NatsMessage>> {
        let mut q = Query::range(conn, p.from, p.to);
        q.before(&p);
        q.scope(subject, scope);
        q.messages(self, conn, p.limit)
    }

    /// How many messages a range holds, from the index alone.
    pub fn count_range(
        &self,
        conn: &str,
        subject: &str,
        branch: bool,
        from: i64,
        to: i64,
    ) -> rusqlite::Result<i64> {
        let mut q = Query::range(conn, from, to);
        if !subject.is_empty() {
            q.scope(
                subject,
                if branch {
                    Scope::WithBelow
                } else {
                    Scope::Subject
                },
            );
        }
        let sql = format!("SELECT COUNT(*) FROM messages WHERE {}", q.sql);
        self.with(|c| c.query_row(&sql, params_from_iter(&q.args), |r| r.get(0)))
    }

    /// Everything of a connection in a range, newest first.
    pub fn range_all(
        &self,
        conn: &str,
        from: i64,
        to: i64,
        limit: usize,
    ) -> rusqlite::Result<Vec<NatsMessage>> {
        Query::range(conn, from, to).messages(self, conn, limit)
    }

    /// Recorded messages whose subject or payload matches `q`, newest first.
    /// The word index answers first; a fragment, a paged search or a database
    /// without the index falls back to a scan.
    pub fn search(
        &self,
        conn: &str,
        subject: &str,
        q: &str,
        p: Page,
    ) -> rusqlite::Result<Vec<NatsMessage>> {
        if self.shared.full_text.load(Relaxed)
            && p.before_ts == 0
            && let Some(words) = fts_query(q)
        {
            let found = self.search_fts(conn, subject, &words, &p)?;
            if !found.is_empty() {
                return Ok(found);
            }
        }
        let mut query = Query::range(conn, p.from, p.to);
        query.before(&p);
        if !subject.is_empty() {
            query.scope(subject, Scope::WithBelow);
        }
        if !q.is_empty() {
            let needle = format!("%{}%", like_escape(&q.to_lowercase()));
            query.and(
                r"(lower(subject) LIKE ? ESCAPE '\' OR (kind != 'binary' AND lower(CAST(data AS TEXT)) LIKE ? ESCAPE '\'))",
                [Box::new(needle.clone()) as Box<dyn ToSql>, Box::new(needle)],
            );
        }
        query.messages(self, conn, p.limit)
    }

    fn search_fts(
        &self,
        conn: &str,
        subject: &str,
        words: &str,
        p: &Page,
    ) -> rusqlite::Result<Vec<NatsMessage>> {
        let limit = p.limit as i64;
        let below = format!("{}.%", like_escape(subject));
        let mut args: Vec<&dyn ToSql> = vec![&words, &conn, &p.from, &p.to];
        let mut scope = "";
        if !subject.is_empty() {
            scope = r" AND (m.subject = ? OR m.subject LIKE ? ESCAPE '\')";
            args.extend([&subject as &dyn ToSql, &below]);
        }
        args.push(&limit);
        self.messages(
            conn,
            &format!(
                "SELECT m.subject, m.ts, m.seq, m.kind, m.data, m.headers
                 FROM messages_fts f JOIN messages m ON m.id = f.rowid
                 WHERE messages_fts MATCH ? AND m.conn = ? AND m.ts BETWEEN ? AND ?{scope}
                 ORDER BY m.ts DESC, m.seq DESC LIMIT ?"
            ),
            &args,
        )
    }

    /// The JSON messages of a subject in a range, oldest first.
    pub fn series(
        &self,
        conn: &str,
        subject: &str,
        from: i64,
        to: i64,
        limit: usize,
    ) -> rusqlite::Result<Vec<NatsMessage>> {
        self.messages(
            conn,
            &format!(
                "SELECT {COLUMNS} FROM messages WHERE conn = ? AND subject = ? AND kind = 'json'
                 AND ts BETWEEN ? AND ? ORDER BY ts ASC, seq ASC LIMIT ?"
            ),
            &[&conn, &subject, &from, &to, &(limit as i64)],
        )
    }

    /// The subjects of a connection with their message count and newest
    /// message, the largest first: what brings the tree back after a restart.
    pub fn recorded_subjects(
        &self,
        conn: &str,
        limit: usize,
    ) -> rusqlite::Result<Vec<RecordedSubject>> {
        self.with(|c| {
            // The bare columns beside MAX(ts) come from that same row.
            let mut stmt = c.prepare_cached(
                "SELECT subject, MAX(ts), seq, kind, CASE WHEN length(data) <= ? THEN data END, headers, COUNT(*) AS n
                 FROM messages WHERE conn = ? GROUP BY subject ORDER BY n DESC LIMIT ?",
            )?;
            stmt.query_map(params![MAX_RESTORED_PAYLOAD, conn, limit as i64], |r| {
                let whole = r.get_ref(4)? != rusqlite::types::ValueRef::Null;
                Ok(RecordedSubject {
                    subject: r.get(0)?,
                    count: r.get::<_, i64>(6)? as usize,
                    last: whole.then(|| record_of(r)).transpose()?.map(Arc::new),
                })
            })?
            .collect()
        })
    }

    pub fn delete_connection(&self, conn: &str) -> rusqlite::Result<()> {
        let mut q = Query::default();
        if !conn.is_empty() {
            q.and("conn = ?", [Box::new(conn.to_string()) as Box<dyn ToSql>]);
        }
        self.delete(&q)
    }

    pub fn delete_subject(&self, conn: &str, subject: &str, branch: bool) -> rusqlite::Result<()> {
        let mut q = Query::default();
        q.and("conn = ?", [Box::new(conn.to_string()) as Box<dyn ToSql>]);
        q.scope(
            subject,
            if branch {
                Scope::WithBelow
            } else {
                Scope::Subject
            },
        );
        self.delete(&q)
    }

    fn delete(&self, q: &Query) -> rusqlite::Result<()> {
        // What is still queued would otherwise be written after the clear.
        self.flush();
        let filter = if q.sql.is_empty() { "1" } else { &q.sql };
        self.with(|c| {
            let n = c.execute(
                &format!("DELETE FROM messages WHERE {filter}"),
                params_from_iter(&q.args),
            )?;
            self.shared.count.fetch_sub(n as i64, Relaxed);
            c.execute(
                &format!("DELETE FROM rollups WHERE {filter}"),
                params_from_iter(&q.args),
            )?;
            Ok(())
        })
    }

    /// The minute buckets of one field, oldest first.
    pub fn series_rollup(
        &self,
        conn: &str,
        subject: &str,
        field: &str,
        from: i64,
        to: i64,
    ) -> rusqlite::Result<Vec<RollupPoint>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached(
                "SELECT minute, min, max, sum, count FROM rollups
                 WHERE conn = ? AND subject = ? AND field = ? AND minute BETWEEN ? AND ? ORDER BY minute ASC",
            )?;
            stmt.query_map(params![conn, subject, field, from / 60_000 * 60_000, to], |r| {
                let count: i64 = r.get(4)?;
                let sum: f64 = r.get(3)?;
                Ok(RollupPoint {
                    t: r.get(0)?,
                    min: r.get(1)?,
                    max: r.get(2)?,
                    avg: if count > 0 { sum / count as f64 } else { 0.0 },
                    count,
                })
            })?
            .collect()
        })
    }

    pub fn rollup_fields(&self, conn: &str, subject: &str) -> rusqlite::Result<Vec<String>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT DISTINCT field FROM rollups WHERE conn = ? AND subject = ? ORDER BY field",
            )?
            .query_map([conn, subject], |r| r.get(0))?
            .collect()
        })
    }

    pub fn stats(&self) -> DbStats {
        let s = &self.shared;
        let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len());
        let mut wal = s.path.clone().into_os_string();
        wal.push("-wal");
        DbStats {
            path: s.path.display().to_string(),
            messages: s.count.load(Relaxed),
            bytes: size(&s.path) + size(Path::new(&wal)),
            oldest: self
                .with(|c| {
                    c.query_row("SELECT COALESCE(MIN(ts), 0) FROM messages", [], |r| {
                        r.get(0)
                    })
                })
                .unwrap_or(0),
            dropped: s.dropped.load(Relaxed),
            filtered: s.filtered.load(Relaxed),
            queued: s.queued.load(Relaxed),
            queue_bytes: s.queue_budget.load(Relaxed),
            retention: godur::format(self.retention()),
            max_bytes: s.max_bytes.load(Relaxed),
            trimmed: s.trimmed.load(Relaxed),
        }
    }

    pub fn retention(&self) -> Duration {
        Duration::from_millis(self.shared.retention_ms.load(Relaxed))
    }
    pub fn set_retention(&self, d: Duration) {
        self.shared
            .retention_ms
            .store(d.as_millis() as u64, Relaxed);
    }
    pub fn queue_bytes(&self) -> i64 {
        self.shared.queue_budget.load(Relaxed)
    }
    pub fn set_queue_bytes(&self, n: i64) {
        self.shared.queue_budget.store(n, Relaxed);
    }
    pub fn max_bytes(&self) -> i64 {
        self.shared.max_bytes.load(Relaxed)
    }
    pub fn set_max_bytes(&self, n: i64) {
        self.shared.max_bytes.store(n, Relaxed);
    }
    pub fn full_text(&self) -> bool {
        self.shared.full_text.load(Relaxed)
    }

    /// Turns the word index on or off: on rebuilds it from what is stored,
    /// off empties it, because a half-filled index would answer searches with
    /// a subset and call it the result.
    pub fn set_full_text(&self, on: bool) -> rusqlite::Result<()> {
        if self.full_text() == on {
            return Ok(());
        }
        self.flush();
        self.with(|c| {
            if on {
                c.execute_batch(TRIGGERS)?;
                c.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')")
            } else {
                // Both triggers go: FTS5 rejects the removal of a row it
                // never indexed, which would fail the delete behind it.
                c.execute_batch(
                    "DROP TRIGGER IF EXISTS messages_ai; DROP TRIGGER IF EXISTS messages_ad;",
                )?;
                c.execute_batch("INSERT INTO messages_fts(messages_fts) VALUES ('delete-all')")
            }
        })?;
        self.shared.full_text.store(on, Relaxed);
        Ok(())
    }
}

/// A WHERE clause with its arguments.
#[derive(Default)]
struct Query {
    sql: String,
    args: Vec<Box<dyn ToSql>>,
}

impl Query {
    fn range(conn: &str, from: i64, to: i64) -> Self {
        let mut q = Query::default();
        q.and(
            "conn = ? AND ts BETWEEN ? AND ?",
            [
                Box::new(conn.to_string()) as Box<dyn ToSql>,
                Box::new(from),
                Box::new(to),
            ],
        );
        q
    }

    fn and(&mut self, sql: &str, args: impl IntoIterator<Item = Box<dyn ToSql>>) {
        if !self.sql.is_empty() {
            self.sql.push_str(" AND ");
        }
        self.sql.push_str(sql);
        self.args.extend(args);
    }

    fn before(&mut self, p: &Page) {
        if p.before_ts > 0 {
            self.and(
                "(ts < ? OR (ts = ? AND seq < ?))",
                [
                    Box::new(p.before_ts) as Box<dyn ToSql>,
                    Box::new(p.before_ts),
                    Box::new(p.before_seq as i64),
                ],
            );
        }
    }

    fn scope(&mut self, subject: &str, scope: Scope) {
        let exact = || Box::new(subject.to_string()) as Box<dyn ToSql>;
        let below = || Box::new(format!("{}.%", like_escape(subject))) as Box<dyn ToSql>;
        match scope {
            Scope::Subject => self.and("subject = ?", [exact()]),
            Scope::Below => self.and(r"subject LIKE ? ESCAPE '\'", [below()]),
            Scope::WithBelow => self.and(
                r"(subject = ? OR subject LIKE ? ESCAPE '\')",
                [exact(), below()],
            ),
        }
    }

    fn messages(&self, db: &Db, conn: &str, limit: usize) -> rusqlite::Result<Vec<NatsMessage>> {
        let limit = limit as i64;
        let mut args: Vec<&dyn ToSql> = self.args.iter().map(|a| a.as_ref()).collect();
        args.push(&limit);
        db.messages(
            conn,
            &format!(
                "SELECT {COLUMNS} FROM messages WHERE {} ORDER BY ts DESC, seq DESC LIMIT ?",
                self.sql
            ),
            &args,
        )
    }
}

fn like_escape(s: &str) -> String {
    s.replace('\\', r"\\")
        .replace('%', r"\%")
        .replace('_', r"\_")
}

/// Reads the [`COLUMNS`] of a row.
fn record_of(r: &Row) -> rusqlite::Result<Record> {
    let subject: String = r.get(0)?;
    // An empty payload written by the Go server may be stored as text.
    let data = match r.get_ref(4)? {
        rusqlite::types::ValueRef::Blob(b) | rusqlite::types::ValueRef::Text(b) => {
            Bytes::copy_from_slice(b)
        }
        _ => Bytes::new(),
    };
    let headers: Headers = r
        .get::<_, Option<String>>(5)?
        .and_then(|h| serde_json::from_str(&h).ok())
        .unwrap_or_default();
    Ok(Record::new(
        subject.into(),
        data,
        headers,
        "",
        r.get::<_, i64>(2)? as u64,
        r.get(1)?,
    ))
}

/// Turns what a user typed into an FTS5 expression: every word a phrase, all
/// must appear, a trailing `*` stays a prefix search. None when no word is left.
fn fts_query(q: &str) -> Option<String> {
    let parts: Vec<String> = q
        .split_whitespace()
        .filter_map(|field| {
            let (word, star) = match field.strip_suffix('*') {
                Some(w) => (w, "*"),
                None => (field, ""),
            };
            word.chars()
                .any(|c| c.is_ascii_alphanumeric() || !c.is_ascii())
                .then(|| format!("\"{}\"{star}", word.replace('"', "\"\"")))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" AND "))
}

// ---------------------------------------------------------------- the writer

impl Shared {
    fn write_loop(&self, mut c: Connection, rx: Receiver<Job>) {
        let mut batch: Vec<Queued> = Vec::with_capacity(BATCH);
        let mut next_flush = Instant::now() + FLUSH_EVERY;
        let mut next_cleanup = Instant::now() + CLEANUP_EVERY;
        loop {
            match rx.recv_timeout(next_flush.saturating_duration_since(Instant::now())) {
                Ok(Job::Write(q)) => {
                    batch.push(q);
                    if batch.len() >= BATCH {
                        self.commit(&mut c, &mut batch);
                    }
                }
                Ok(Job::Flush(ack)) => {
                    self.commit(&mut c, &mut batch);
                    let _ = ack.send(());
                }
                Ok(Job::Stop) | Err(RecvTimeoutError::Disconnected) => {
                    // Jobs arrive in order, so nothing sent before is left.
                    self.commit(&mut c, &mut batch);
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            let now = Instant::now();
            if now >= next_flush {
                self.commit(&mut c, &mut batch);
                next_flush = now + FLUSH_EVERY;
            }
            if now >= next_cleanup {
                self.cleanup(&c);
                next_cleanup = now + CLEANUP_EVERY;
            }
        }
    }

    fn commit(&self, c: &mut Connection, batch: &mut Vec<Queued>) {
        if batch.is_empty() {
            return;
        }
        let n = batch.len() as i64;
        match insert(c, batch) {
            Ok(()) => self.count.fetch_add(n, Relaxed),
            Err(e) => {
                crate::log!("history db: {e}");
                self.dropped.fetch_add(n, Relaxed)
            }
        };
        // An entry leaves the budget only once it is written, so a slow
        // writer is never handed more than it can hold.
        self.queued
            .fetch_sub(batch.drain(..).map(|q| q.size).sum(), Relaxed);
    }

    /// Deletes what has aged out, then what does not fit. Zero retention
    /// keeps everything.
    fn cleanup(&self, c: &Connection) {
        let cut = |keep: Duration| now_ms() - keep.as_millis() as i64;
        let keep = Duration::from_millis(self.retention_ms.load(Relaxed));
        if !keep.is_zero()
            && let Ok(n) = c.execute("DELETE FROM messages WHERE ts < ?", [cut(keep)])
        {
            self.count.fetch_sub(n as i64, Relaxed);
        }
        let _ = c.execute(
            "DELETE FROM rollups WHERE minute < ?",
            [cut(self.rollup_keep)],
        );
        if let Err(e) = self.trim_to_size(c) {
            crate::log!("history db: trim: {e}");
        }
    }

    /// Deletes the oldest messages until the rows fit the cap. The file does
    /// not shrink; what the cap promises is that it stops growing.
    fn trim_to_size(&self, c: &Connection) -> rusqlite::Result<()> {
        let limit = self.max_bytes.load(Relaxed);
        let mut used = used_bytes(c)?;
        if limit <= 0 || used <= limit {
            return Ok(());
        }
        let target = (limit as f64 * TRIM_TARGET) as i64;
        for _ in 0..TRIM_ROUNDS {
            let count = self.count.load(Relaxed);
            if used <= target || count <= 0 {
                break;
            }
            // How many rows the excess is worth if every row cost the same;
            // the next measurement corrects the estimate.
            let rows = (count as f64 * (used - target) as f64 / used as f64) as i64 + 1;
            let n = c.execute(
                "DELETE FROM messages WHERE id IN (SELECT id FROM messages ORDER BY ts, id LIMIT ?)",
                [rows.min(TRIM_CHUNK)],
            )? as i64;
            if n == 0 {
                break;
            }
            self.count.fetch_sub(n, Relaxed);
            self.trimmed.fetch_add(n, Relaxed);
            used = used_bytes(c)?;
        }
        Ok(())
    }
}

/// What the rows occupy: pages in use, not the file, which never shrinks.
fn used_bytes(c: &Connection) -> rusqlite::Result<i64> {
    let get = |p: &str| c.query_row(&format!("PRAGMA {p}"), [], |r| r.get::<_, i64>(0));
    Ok((get("page_count")? - get("freelist_count")?) * get("page_size")?)
}

fn insert(c: &mut Connection, batch: &[Queued]) -> rusqlite::Result<()> {
    let tx = c.transaction()?;
    {
        let mut stmt = tx.prepare_cached(
            "INSERT INTO messages (conn, subject, ts, seq, kind, data, headers) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )?;
        for q in batch {
            let r = &q.rec;
            let headers = (!r.headers.is_empty())
                .then(|| serde_json::to_string(&r.headers).ok())
                .flatten();
            stmt.execute(params![
                &*q.conn,
                &*r.subject,
                r.timestamp,
                r.sequence as i64,
                r.kind().as_str(),
                &r.data[..],
                headers
            ])?;
        }
    }
    // In the same transaction, so a chart over days never reads the messages.
    rollup(&tx, batch)?;
    tx.commit()
}

/// Folds a batch into minute buckets of its numeric fields.
fn rollup(tx: &Connection, batch: &[Queued]) -> rusqlite::Result<()> {
    struct Agg {
        min: f64,
        max: f64,
        sum: f64,
        count: i64,
    }
    let mut agg: HashMap<(&str, &str, String, i64), Agg> = HashMap::new();
    for q in batch.iter().filter(|q| q.rec.kind() == Kind::Json) {
        let minute = q.rec.timestamp / 60_000 * 60_000;
        for (field, v) in numeric_fields(&q.rec.data) {
            agg.entry((&*q.conn, &*q.rec.subject, field, minute))
                .and_modify(|a| {
                    a.min = a.min.min(v);
                    a.max = a.max.max(v);
                    a.sum += v;
                    a.count += 1;
                })
                .or_insert(Agg {
                    min: v,
                    max: v,
                    sum: v,
                    count: 1,
                });
        }
    }
    let mut stmt = tx.prepare_cached(
        "INSERT INTO rollups (conn, subject, field, minute, min, max, sum, count)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (conn, subject, field, minute) DO UPDATE SET
            min = MIN(min, excluded.min),
            max = MAX(max, excluded.max),
            sum = sum + excluded.sum,
            count = count + excluded.count",
    )?;
    for ((conn, subject, field, minute), a) in agg {
        stmt.execute(params![
            conn, subject, field, minute, a.min, a.max, a.sum, a.count
        ])?;
    }
    Ok(())
}

/// The numbers of a JSON object: the top level and one level below, as dotted
/// paths, in key order, at most a few.
fn numeric_fields(data: &[u8]) -> Vec<(String, f64)> {
    use serde_json::Value as J;
    let Ok(J::Object(doc)) = serde_json::from_slice(data) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, v) in &doc {
        match v {
            J::Number(n) => out.extend(n.as_f64().map(|n| (k.clone(), n))),
            J::Object(nested) => out.extend(
                nested
                    .iter()
                    .filter_map(|(k2, v)| Some((format!("{k}.{k2}"), v.as_f64()?))),
            ),
            _ => {}
        }
        if out.len() >= ROLLUP_MAX_FIELDS {
            break;
        }
    }
    out.truncate(ROLLUP_MAX_FIELDS);
    out
}

/// Whether a database file already exists and is readable; for tests.
#[cfg(test)]
fn message_count(path: &Path) -> Option<i64> {
    open(path)
        .ok()?
        .query_row("SELECT COUNT(*) FROM messages", [], |r| r.get(0))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::super::test_record;
    use super::*;

    fn temp() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("h.db");
        (dir, path)
    }

    fn all(limit: usize) -> Page {
        Page {
            to: i64::MAX,
            limit,
            ..Default::default()
        }
    }

    #[test]
    fn write_read_reopen() {
        let (_dir, path) = temp();
        let conn: Arc<str> = "c".into();
        let db = Db::open(&path, Duration::ZERO).unwrap();
        for i in 1..=5 {
            db.enqueue(
                &conn,
                test_record(
                    "a.b",
                    &format!(r#"{{"t":{i},"n":{{"x":1}}}}"#),
                    i,
                    60_000 + i as i64,
                ),
            );
        }
        db.enqueue(&conn, test_record("a", "celsius", 6, 60_006));
        db.flush();
        let msgs = db.range("c", "a", Scope::WithBelow, all(10)).unwrap();
        assert_eq!(
            msgs.iter().map(|m| m.sequence).collect::<Vec<_>>(),
            [6, 5, 4, 3, 2, 1]
        );
        assert_eq!(db.range("c", "a", Scope::Below, all(10)).unwrap().len(), 5);
        let page = Page {
            before_ts: 60_003,
            before_seq: 3,
            ..all(10)
        };
        assert_eq!(db.range("c", "a.b", Scope::Subject, page).unwrap().len(), 2);
        // A word from the index, and a fragment only the scan finds.
        assert_eq!(db.search("c", "", "celsius", all(10)).unwrap().len(), 1);
        assert_eq!(db.search("c", "", "elsiu", all(10)).unwrap().len(), 1);
        let buckets = db.series_rollup("c", "a.b", "t", 0, i64::MAX).unwrap();
        assert_eq!(
            buckets,
            [RollupPoint {
                t: 60_000,
                min: 1.0,
                max: 5.0,
                avg: 3.0,
                count: 5
            }]
        );
        assert_eq!(db.rollup_fields("c", "a.b").unwrap(), ["n.x", "t"]);
        db.close();

        let db = Db::open(&path, Duration::ZERO).unwrap();
        let subjects = db.recorded_subjects("c", 10).unwrap();
        assert_eq!(
            (subjects[0].subject.as_str(), subjects[0].count),
            ("a.b", 5)
        );
        assert_eq!(subjects[0].last.as_ref().unwrap().sequence, 5);
        db.set_full_text(false).unwrap();
        db.delete_subject("c", "a.b", false).unwrap();
        assert_eq!(db.stats().messages, 1);
        db.set_full_text(true).unwrap();
        assert_eq!(db.search("c", "", "celsius", all(10)).unwrap().len(), 1);
        db.close();
        assert_eq!(message_count(&path), Some(1));
    }

    #[test]
    fn over_budget_drops_and_counts() {
        let (_dir, path) = temp();
        let db = Db::open(&path, Duration::ZERO).unwrap();
        db.set_queue_bytes(10);
        db.enqueue(&"c".into(), test_record("a", "x", 1, 1));
        assert_eq!(db.stats().dropped, 1);
        assert_eq!(db.stats().queued, 0);
        db.close();
    }

    #[test]
    fn cleanup_ages_out_and_trims() {
        let (_dir, path) = temp();
        let conn: Arc<str> = "c".into();
        let db = Db::open(&path, Duration::from_secs(3600)).unwrap();
        db.enqueue(&conn, test_record("a", "old", 1, 1));
        let big = "x".repeat(4000);
        for i in 2..500 {
            db.enqueue(&conn, test_record("a", &big, i, now_ms()));
        }
        db.flush();
        db.set_max_bytes(1 << 20);
        let c = open(&path).unwrap();
        db.shared.cleanup(&c);
        let st = db.stats();
        assert!(st.trimmed > 0 && used_bytes(&c).unwrap() <= 1 << 20);
        assert!(st.oldest > 1);
        db.close();
    }

    #[test]
    fn fts_quotes_what_was_typed() {
        assert_eq!(
            fts_query(r#"foo ba* "x"#).unwrap(),
            r#""foo" AND "ba"* AND """x""#
        );
        assert_eq!(fts_query("-- ."), None);
    }
}
