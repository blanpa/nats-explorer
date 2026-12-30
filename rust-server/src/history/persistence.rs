//! The persistent history as a setting: opened, closed and tuned while the
//! server runs, and remembered for the next start. HISTORY_DB still wins: an
//! installation configured by its environment only reports the state.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use super::db::DEFAULT_QUEUE_BYTES;
use super::{Db, DbStats, History};
use crate::{filter, godur};

pub const SETTINGS_KEY: &str = "ne.historyDb.v1";

/// Keeps a mistyped value from emptying the database on the next cleanup.
const MIN_RETENTION: Duration = Duration::from_secs(60);
const MAX_RETENTION: Duration = Duration::from_secs(365 * 24 * 3600);
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(72 * 3600);
pub const MIN_QUEUE_BYTES: i64 = 1 << 20;
pub const MAX_QUEUE_BYTES: i64 = 2 << 30;
pub const MIN_MAX_BYTES: i64 = 16 << 20;

/// The stored choice.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PersistenceConfig {
    pub enabled: bool,
    pub retention: String,
    /// Absent in an older stored choice, where the default is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_text: Option<bool>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub filter: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub queue_bytes: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub max_bytes: i64,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistenceStatus {
    pub supported: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub reason: &'static str,
    pub managed: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    pub retention: String,
    pub full_text: bool,
    pub filter: String,
    pub queue_bytes: i64,
    pub max_queue_bytes: i64,
    pub max_bytes: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub db: Option<DbStats>,
}

pub type Save = Box<dyn Fn(PersistenceConfig) -> Result<(), String> + Send + Sync>;

/// The state to start in; a stored choice is applied with [`Self::apply`].
pub struct PersistenceOptions {
    /// Empty: this installation has nowhere to put a database.
    pub path: String,
    pub retention: Duration,
    pub managed: bool,
    pub enabled: bool,
    pub full_text: bool,
    pub filter: String,
    pub queue_bytes: i64,
    pub max_bytes: i64,
    pub save: Option<Save>,
}

impl PersistenceOptions {
    /// Reads a stored choice over the defaults. What is unreadable or no
    /// longer valid is ignored: a broken setting must not stop the server.
    pub fn apply(&mut self, c: PersistenceConfig) {
        self.enabled = c.enabled;
        if let Some(d) = godur::parse(&c.retention).filter(|d| valid_retention(*d)) {
            self.retention = d;
        }
        self.full_text = c.full_text.unwrap_or(self.full_text);
        if !c.filter.is_empty() && filter::compile(&c.filter).is_ok() {
            self.filter = c.filter;
        }
        if valid_queue(c.queue_bytes) {
            self.queue_bytes = c.queue_bytes;
        }
        if valid_max_bytes(c.max_bytes) {
            self.max_bytes = c.max_bytes;
        }
    }
}

pub struct PersistenceRequest {
    pub enabled: bool,
    pub retention: Duration,
    pub full_text: bool,
    pub filter: String,
    /// 0 keeps the current buffer.
    pub queue_bytes: i64,
    /// None keeps the current cap, 0 removes it.
    pub max_bytes: Option<i64>,
    /// Delete the file when switching off, so the payloads really go.
    pub purge: bool,
}

#[derive(Debug)]
pub enum PersistenceError {
    /// The environment owns the setting, or there is no place for a database.
    Unavailable(&'static str),
    Invalid(String),
}

impl std::fmt::Display for PersistenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PersistenceError::Unavailable(m) => f.write_str(m),
            PersistenceError::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for PersistenceError {}

pub struct Persistence {
    history: Arc<History>,
    state: Mutex<PersistenceOptions>,
}

impl Persistence {
    /// Builds the controller and opens the database when asked to. The error
    /// says why it could not; the controller is usable either way.
    pub fn new(history: Arc<History>, mut o: PersistenceOptions) -> (Self, Result<(), String>) {
        if !valid_queue(o.queue_bytes) {
            o.queue_bytes = DEFAULT_QUEUE_BYTES;
        }
        if !valid_max_bytes(o.max_bytes) {
            o.max_bytes = 0;
        }
        if !o.path.is_empty() {
            let _ = history.file.set(o.path.clone().into());
        }
        let mut result = apply_filter(&history, &o.filter);
        if result.is_err() {
            o.filter.clear();
        } else if o.enabled && !o.path.is_empty() {
            result = open(&o).map(|db| {
                history.set_db(Some(db));
            });
        }
        let p = Persistence {
            history,
            state: Mutex::new(o),
        };
        (p, result)
    }

    pub fn status(&self) -> PersistenceStatus {
        let s = self.state.lock();
        let db = self.history.db();
        let supported = !s.path.is_empty();
        PersistenceStatus {
            supported,
            reason: if supported {
                ""
            } else {
                "this installation keeps its state in the browser; start the server with STORAGE_DIR or HISTORY_DB to persist the history"
            },
            managed: s.managed,
            enabled: db.is_some(),
            path: s.path.clone(),
            retention: godur::format(db.as_ref().map_or(s.retention, |d| d.retention())),
            full_text: db.as_ref().map_or(s.full_text, |d| d.full_text()),
            filter: s.filter.clone(),
            queue_bytes: db.as_ref().map_or(s.queue_bytes, |d| d.queue_bytes()),
            max_queue_bytes: MAX_QUEUE_BYTES,
            max_bytes: db.as_ref().map_or(s.max_bytes, |d| d.max_bytes()),
            db: db.map(|d| d.stats()),
        }
    }

    pub fn set(&self, req: PersistenceRequest) -> Result<(), PersistenceError> {
        use PersistenceError::*;
        let mut s = self.state.lock();
        let queue_bytes = if req.queue_bytes == 0 {
            s.queue_bytes
        } else {
            req.queue_bytes
        };
        let max_bytes = req.max_bytes.unwrap_or(s.max_bytes);
        if s.managed {
            return Err(Unavailable(
                "the persistent history is configured by HISTORY_DB and cannot be changed from the UI",
            ));
        }
        if s.path.is_empty() {
            return Err(Unavailable(
                "this installation has no place for a history database",
            ));
        }
        if !valid_retention(req.retention) {
            return Err(Invalid(format!(
                "retention must be between {} and {}, or zero to keep everything",
                godur::format(MIN_RETENTION),
                godur::format(MAX_RETENTION)
            )));
        }
        if !valid_queue(queue_bytes) {
            return Err(Invalid(format!(
                "the write buffer must be between {} and {}",
                format_bytes(MIN_QUEUE_BYTES),
                format_bytes(MAX_QUEUE_BYTES)
            )));
        }
        if !valid_max_bytes(max_bytes) {
            return Err(Invalid(format!(
                "the disk limit must be at least {}, or zero for none",
                format_bytes(MIN_MAX_BYTES)
            )));
        }
        // Compiled before anything is opened or closed: a typo leaves the
        // setting as it was.
        apply_filter(&self.history, &req.filter).map_err(Invalid)?;
        s.retention = req.retention;
        s.full_text = req.full_text;
        s.filter = req.filter.trim().to_string();
        s.queue_bytes = queue_bytes;
        s.max_bytes = max_bytes;
        s.enabled = req.enabled;
        match (req.enabled, self.history.db()) {
            (true, None) => {
                self.history.set_db(Some(open(&s).map_err(Invalid)?));
            }
            (true, Some(db)) => {
                db.set_retention(req.retention);
                db.set_queue_bytes(queue_bytes);
                db.set_max_bytes(max_bytes);
                db.set_full_text(req.full_text)
                    .map_err(|e| Invalid(e.to_string()))?;
            }
            (false, Some(db)) => {
                self.history.set_db(None);
                db.close();
            }
            (false, None) => {}
        }
        if req.purge && !req.enabled {
            remove_db(&s.path).map_err(|e| Invalid(e.to_string()))?;
        }
        if let Some(save) = &s.save {
            save(PersistenceConfig {
                enabled: req.enabled,
                retention: godur::format(req.retention),
                full_text: Some(req.full_text),
                filter: s.filter.clone(),
                queue_bytes,
                max_bytes,
            })
            .map_err(Invalid)?;
        }
        Ok(())
    }

    /// Detaches and closes the database, writing what is queued.
    pub fn close(&self) {
        let _state = self.state.lock();
        if let Some(db) = self.history.set_db(None) {
            db.close();
        }
    }
}

fn open(o: &PersistenceOptions) -> Result<Arc<Db>, String> {
    let fail = |e: rusqlite::Error| format!("history db {}: {e}", o.path);
    let db = Db::open(&o.path, o.retention).map_err(fail)?;
    if let Err(e) = db.set_full_text(o.full_text) {
        db.close();
        return Err(fail(e));
    }
    db.set_queue_bytes(o.queue_bytes);
    db.set_max_bytes(o.max_bytes);
    Ok(db)
}

fn apply_filter(history: &History, expr: &str) -> Result<(), String> {
    let p = filter::compile_opt(expr).map_err(|e| format!("persist filter: {e}"))?;
    history.set_persist_filter(p);
    Ok(())
}

/// A duration in range, or zero, which keeps everything.
fn valid_retention(d: Duration) -> bool {
    d.is_zero() || (MIN_RETENTION..=MAX_RETENTION).contains(&d)
}

fn valid_queue(n: i64) -> bool {
    (MIN_QUEUE_BYTES..=MAX_QUEUE_BYTES).contains(&n)
}

fn valid_max_bytes(n: i64) -> bool {
    n == 0 || n >= MIN_MAX_BYTES
}

fn format_bytes(n: i64) -> String {
    if n >= 1 << 30 {
        format!("{} GB", n >> 30)
    } else {
        format!("{} MB", n >> 20)
    }
}

fn remove_db(path: &str) -> std::io::Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        match std::fs::remove_file(Path::new(&format!("{path}{suffix}"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}
