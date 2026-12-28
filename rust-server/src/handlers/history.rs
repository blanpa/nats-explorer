//! What was recorded: a subject and its branch, ranges, search, charts, and
//! the switch for the database behind it.

use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use serde::Deserialize;
use serde_json::json;
use tokio::task::block_in_place;

use super::series::{Aggregation, Point, number_at, rate};
use crate::filter::{self, Program};
use crate::history::DEFAULT_MAX_PER_SUBJECT;
use crate::history::db::{Db, Page, Scope};
use crate::history::persistence::{DEFAULT_RETENTION, PersistenceError, PersistenceRequest};
use crate::http::{
    ApiError, ApiResult, Body, Caller, Params, bad_request, internal, json as answer, not_found,
    success,
};
use crate::message::{Kind, NatsMessage, now_ms};
use crate::server::App;
use crate::{auth::Identity, godur};

const MAX_SUBJECT: usize = 5000;
const MAX_BRANCH: usize = 2000;
const MAX_RANGE: usize = 10_000;
const MAX_SEARCH: usize = 2000;
const MAX_SERIES: usize = 200_000;
pub const POINTS: usize = 400;
pub const MAX_POINTS: usize = 4000;
/// Beyond this a chart reads minute aggregates instead of messages.
const ROLLUP_FROM_MS: i64 = 6 * 3600 * 1000;

/// An invalid expression is the client's error, not an empty result.
fn program(q: &Params) -> ApiResult<Option<Arc<Program>>> {
    filter::compile_opt(q.get("expr").trim()).map_err(bad_request)
}

/// How many messages to read when a filter still has to run over them.
fn scan_limit(limit: usize, filtered: bool, max: usize) -> usize {
    if filtered {
        (limit * 20).min(max)
    } else {
        limit
    }
}

fn time_range(q: &Params) -> Option<(i64, i64)> {
    match (q.num("from"), q.num("to")) {
        (0, 0) => None,
        (from, 0) => Some((from, now_ms())),
        range => Some(range),
    }
}

fn conns(app: &App, id: &Identity, q: &Params) -> Vec<String> {
    match q.conn() {
        "" => app.visible(id).into_iter().map(|s| s.id).collect(),
        c => vec![c.into()],
    }
}

fn age(m: &NatsMessage) -> (i64, u64) {
    (m.timestamp, m.sequence)
}

/// Merges newest-first lists of several connections; true when it was cut.
fn merge_newest(out: &mut Vec<NatsMessage>, limit: usize) -> bool {
    out.sort_by_key(|m| Reverse(age(m)));
    let cut = out.len() > limit;
    out.truncate(limit);
    cut
}

/// GET /api/history/range: a time range from the database, newest first.
/// beforeTs/beforeSeq page backwards.
pub async fn range(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let off = || not_found("the persistent history is switched off");
    let db = app.history.db().ok_or_else(off)?;
    let subject = q.get("subject");
    let (from, to) = time_range(&q)
        .filter(|_| !subject.is_empty())
        .ok_or_else(|| bad_request("subject and from/to are required"))?;
    let limit = q.limit("limit", 1000, MAX_RANGE);
    let prog = program(&q)?;
    let scope = if q.is_on("branch") {
        Scope::WithBelow
    } else {
        Scope::Subject
    };
    let page = Page {
        from,
        to,
        before_ts: q.num("beforeTs"),
        before_seq: q.num("beforeSeq"),
        limit: scan_limit(limit, prog.is_some(), MAX_RANGE * 10),
    };
    let conns = conns(&app, &id, &q);
    let count = q.is_on("count") && prog.is_none();
    let (mut out, mut more, mut total) = (Vec::new(), false, 0);
    block_in_place(|| {
        for c in &conns {
            let msgs = db.range(c, subject, scope, page)?;
            more |= msgs.len() == page.limit;
            out.extend(filter::keep(prog.as_deref(), msgs, limit));
            if count {
                total += db.count_range(c, subject, q.is_on("branch"), from, to)?;
            }
        }
        Ok(())
    })
    .map_err(|e: rusqlite::Error| internal(e))?;
    if conns.len() > 1 {
        more |= merge_newest(&mut out, limit);
    }
    filter::annotate(&mut out);
    let mut body = json!({
        "subject": subject, "from": from, "to": to, "messages": out, "more": more, "expr": q.get("expr"),
    });
    if count {
        body["total"] = total.into();
    }
    answer(body)
}

/// One list of a view: a subject's own messages, or those below it.
struct List<'a> {
    app: &'a App,
    db: Option<Arc<Db>>,
    subject: &'a str,
    scope: Scope,
}

impl List<'_> {
    /// Up to `limit` messages before the cursor, newest first, and whether
    /// there are more. Memory answers first; past its edge the database does.
    ///
    /// The cursor is time and sequence: sequences start over whenever a
    /// connection is opened, so by itself a number says nothing.
    fn page(&self, conn: &str, before: (i64, u64), limit: usize) -> (Vec<NatsMessage>, bool) {
        let history = &self.app.history;
        let mut msgs = match self.scope {
            Scope::Subject => {
                let mut msgs = history.subject(conn, self.subject, limit, before.1);
                msgs.reverse();
                msgs
            }
            _ => history.branch(conn, self.subject, limit, before.1),
        };
        if before.0 != 0 {
            msgs.retain(|m| age(m) < before);
        }
        if msgs.len() == limit {
            return (msgs, true);
        }
        let Some(db) = &self.db else {
            return (msgs, false);
        };
        let (ts, seq) = msgs.last().map_or(before, age);
        let rest = limit - msgs.len();
        // One more than asked for says whether there is another page.
        let page = Page {
            from: 0,
            to: if ts == 0 { now_ms() } else { ts },
            before_ts: ts,
            before_seq: seq,
            limit: rest + 1,
        };
        let mut older = db
            .range(conn, self.subject, self.scope, page)
            .unwrap_or_else(|e| {
                crate::log!("history page from disk {conn} {}: {e}", self.subject);
                Vec::new()
            });
        let more = older.len() > rest;
        older.truncate(rest);
        msgs.append(&mut older);
        (msgs, more)
    }
}

/// GET /api/history: the messages on exactly the subject, oldest first, and
/// the newest ones below it, newest first. Each has a cursor of its own.
pub async fn get(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let subject = q.get("subject");
    if subject.is_empty() {
        return Err(bad_request("subject is required"));
    }
    let prog = program(&q)?;
    let conns = conns(&app, &id, &q);
    let read = |scope, limit: usize, max, before| {
        let list = List {
            app: &app,
            db: app.history.db(),
            subject,
            scope,
        };
        let scan = scan_limit(limit, prog.is_some(), max);
        let (mut out, mut more) = (Vec::new(), false);
        if limit == 0 {
            return (out, more);
        }
        for c in &conns {
            let (msgs, m) = list.page(c, before, scan);
            more |= m;
            out.extend(filter::keep(prog.as_deref(), msgs, limit));
        }
        if conns.len() > 1 {
            more |= merge_newest(&mut out, limit);
        }
        filter::annotate(&mut out);
        (out, more)
    };
    // An explicit zero means "no branch".
    let branch_limit = match q.get("branchLimit") {
        "0" => 0,
        _ => q.limit("branchLimit", 200, MAX_BRANCH),
    };
    let ((mut messages, more), (branch, branch_more)) = block_in_place(|| {
        let before = (q.num("beforeTs"), q.num("before"));
        let own = read(
            Scope::Subject,
            q.limit("limit", 500, MAX_SUBJECT),
            MAX_SUBJECT,
            before,
        );
        let before = (q.num("branchBeforeTs"), q.num("branchBefore"));
        (own, read(Scope::Below, branch_limit, MAX_BRANCH, before))
    });
    messages.reverse();
    let mut out =
        json!({ "subject": subject, "messages": messages, "branch": branch, "more": more });
    if branch_more {
        out["branchMore"] = true.into();
    }
    answer(out)
}

/// GET /api/history/search: the newest messages whose subject or payload
/// contains q, on a subject and everything below it, or on every subject.
pub async fn search(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let (subject, needle) = (q.get("subject"), q.get("q"));
    let limit = q.limit("limit", 200, MAX_SEARCH);
    let prog = program(&q)?;
    // With a database a search without a range still goes there.
    let (from, to) = time_range(&q).unwrap_or((0, now_ms()));
    let page = Page {
        from,
        to,
        before_ts: q.num("beforeTs"),
        before_seq: q.num("beforeSeq"),
        limit: scan_limit(limit, prog.is_some(), MAX_SEARCH * 5),
    };
    let conns = conns(&app, &id, &q);
    let db = app.history.db();
    let (mut out, mut more) = (Vec::new(), false);
    block_in_place(|| {
        for c in &conns {
            let msgs = match &db {
                Some(db) => db.search(c, subject, needle, page)?,
                None => app
                    .history
                    .search(c, subject, needle, page.limit, page.before_seq),
            };
            more |= msgs.len() == page.limit;
            out.extend(filter::keep(prog.as_deref(), msgs, limit));
        }
        Ok(())
    })
    .map_err(|e: rusqlite::Error| internal(e))?;
    if conns.len() > 1 {
        more |= merge_newest(&mut out, limit);
    }
    filter::annotate(&mut out);
    answer(
        json!({ "subject": subject, "q": needle, "expr": q.get("expr"), "messages": out, "more": more }),
    )
}

/// DELETE /api/history: a subject, with branch=1 everything below it, or all
/// of a connection. The persisted copy and the tree go with it.
pub async fn clear(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let subject = q.get("subject");
    if !subject.is_empty() {
        let branch = q.is_on("branch");
        let mut cleared = 0;
        for c in conns(&app, &id, &q) {
            let gone = block_in_place(|| app.history.drop_matching(&c, subject, branch));
            cleared += gone.len();
            if let Some(m) = app.manager(&c) {
                m.forget(&gone);
            }
        }
        return answer(
            json!({ "success": true, "subject": subject, "branch": branch, "cleared": cleared }),
        );
    }
    block_in_place(|| app.history.drop_recorded(q.conn())).map_err(internal)?;
    for m in app.managers() {
        if q.conn().is_empty() || *m.conn_id == *q.conn() {
            m.forget_all();
        }
    }
    success()
}

/// GET /api/history/series: a numeric field over the history, reduced for a
/// chart. Long ranges come from the minute aggregates.
pub async fn series(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let (subject, field) = (q.get("subject"), q.get("field"));
    if subject.is_empty() || field.is_empty() {
        return Err(bad_request("subject and field are required"));
    }
    let points = q.limit("points", POINTS, MAX_POINTS);
    let agg = Aggregation::param(&q)?;
    let prog = program(&q)?;
    let conns = conns(&app, &id, &q);
    let db = app.history.db();
    let range = time_range(&q);
    let asked = q.is_on("rollup");

    if let (Some(db), Some((from, to)), None) = (&db, range, &prog)
        && (asked || to - from > ROLLUP_FROM_MS)
    {
        let minutes = block_in_place(|| {
            let read = |c| db.series_rollup(c, subject, field, from, to);
            conns.iter().map(|c| read(c)).collect::<Result<Vec<_>, _>>()
        });
        let minutes = minutes.map_err(internal)?.concat();
        let samples: i64 = minutes.iter().map(|m| m.count).sum();
        let mut points: Vec<Point> = minutes.iter().flat_map(|m| agg.rollup(m)).collect();
        points.sort_by(|a, b| a.0.total_cmp(&b.0));
        if agg == Aggregation::Rate {
            points = rate(&points);
        }
        // Few messages reduce to one minute, and a chart of one instant has
        // no width: those are read as messages, which have the real times.
        let spans_time = points.first().map(|p| p.0) != points.last().map(|p| p.0);
        if asked || spans_time {
            return answer(json!({
                "subject": subject, "field": field, "points": points, "samples": samples,
                "last": 0, "source": "rollup", "agg": agg,
            }));
        }
    }

    let read = || {
        let mut samples = Vec::new();
        let mut newest = (0, 0);
        for c in &conns {
            let msgs = match (&db, range) {
                (Some(db), Some((from, to))) => db.series(c, subject, from, to, MAX_SERIES)?,
                _ => {
                    let list = List {
                        app: &app,
                        db: db.clone(),
                        subject,
                        scope: Scope::Subject,
                    };
                    let (mut msgs, _) = list.page(c, (0, 0), DEFAULT_MAX_PER_SUBJECT);
                    msgs.reverse();
                    msgs
                }
            };
            for m in &msgs {
                newest = newest.max(age(m));
                if m.payload_type == Kind::Json
                    && prog.as_ref().is_none_or(|p| p.matches_message(m))
                    && let Some(v) = number_at(m.payload.as_bytes(), field)
                {
                    samples.push((m.timestamp as f64, v));
                }
            }
        }
        Ok((samples, newest.1))
    };
    let (mut samples, last) = block_in_place(read).map_err(|e: rusqlite::Error| internal(e))?;
    samples.sort_by(|a, b| a.0.total_cmp(&b.0));
    answer(json!({
        "subject": subject, "field": field, "points": agg.reduce(&samples, points),
        "samples": samples.len(), "last": last, "agg": agg,
    }))
}

/// GET /api/history/fields: the numeric fields the minute aggregates know.
pub async fn fields(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let subject = q.get("subject");
    if subject.is_empty() {
        return Err(bad_request("subject is required"));
    }
    let mut fields = BTreeSet::new();
    if let Some(db) = app.history.db() {
        for c in conns(&app, &id, &q) {
            fields.extend(block_in_place(|| db.rollup_fields(&c, subject)).map_err(internal)?);
        }
    }
    answer(json!({ "subject": subject, "fields": fields }))
}

pub async fn persistence(State(app): State<Arc<App>>) -> ApiResult {
    answer(block_in_place(|| app.persistence.status()))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SetPersistence {
    enabled: bool,
    retention: String,
    full_text: Option<bool>,
    /// What is written to disk; absent leaves the current filter.
    filter: Option<String>,
    queue_bytes: i64,
    /// Absent keeps the cap, 0 lifts it.
    max_bytes: Option<i64>,
    /// Deletes the file when switching off.
    purge: bool,
}

pub async fn set_persistence(
    State(app): State<Arc<App>>,
    Body(b): Body<SetPersistence>,
) -> ApiResult {
    let retention = match b.retention.as_str() {
        "" => DEFAULT_RETENTION,
        r => godur::parse(r).ok_or_else(|| bad_request("retention must be a duration like 24h"))?,
    };
    let req = PersistenceRequest {
        enabled: b.enabled,
        retention,
        full_text: b.full_text.unwrap_or(true),
        filter: b.filter.unwrap_or_else(|| app.history.persist_filter()),
        queue_bytes: b.queue_bytes,
        max_bytes: b.max_bytes,
        purge: b.purge,
    };
    block_in_place(|| app.persistence.set(req)).map_err(|e| {
        let status = match e {
            PersistenceError::Unavailable(_) => StatusCode::CONFLICT,
            PersistenceError::Invalid(_) => StatusCode::BAD_REQUEST,
        };
        ApiError(status, e.to_string())
    })?;
    persistence(State(app)).await
}
