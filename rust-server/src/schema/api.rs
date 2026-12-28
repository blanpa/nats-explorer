//! GET /api/schema: the structure of a subject's payloads, derived from its
//! recorded messages.

use std::sync::Arc;

use axum::extract::State;
use serde_json::json;
use tokio::task::block_in_place;

use super::infer::infer;
use crate::filter::check_schema;
use crate::history::db::{Page, Scope};
use crate::http::{ApiResult, Caller, Params, bad_request, internal, json as answer};
use crate::message::{Kind, now_ms};
use crate::server::App;

/// Without connId the histories of all connections are merged; with from/to
/// and a database the messages come from there.
pub async fn derive(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let subject = q.get("subject");
    if subject.is_empty() {
        return Err(bad_request("subject is required"));
    }
    let limit = q.limit("limit", 200, 2000);
    let (from, mut to) = (q.num::<i64>("from"), q.num::<i64>("to"));
    let ranged = from != 0 || to != 0;
    if to == 0 {
        to = now_ms();
    }
    let conns = match q.conn() {
        "" => app.visible(&id).into_iter().map(|s| s.id).collect(),
        c => vec![c.to_string()],
    };
    let db = app.history.db().filter(|_| ranged);
    let msgs = block_in_place(|| {
        let mut msgs = Vec::new();
        for c in &conns {
            msgs.extend(match &db {
                Some(db) => {
                    let page = Page {
                        from,
                        to,
                        limit,
                        ..Default::default()
                    };
                    db.range(c, subject, Scope::Subject, page)
                        .map_err(internal)?
                }
                None => app.history.subject(c, subject, limit, 0),
            });
        }
        Ok::<_, crate::http::ApiError>(msgs)
    })?;
    let mut out = json!({ "subject": subject, "schema": infer(&msgs) });
    let (_, pattern) = check_schema(subject, Kind::Json, None);
    if !pattern.is_empty() {
        let bad = |m: &&_| {
            let m: &crate::message::NatsMessage = m;
            !check_schema(subject, m.payload_type, Some(m.payload.as_bytes()))
                .0
                .is_empty()
        };
        out["pinnedPattern"] = pattern.into();
        out["invalid"] = msgs.iter().filter(bad).count().into();
    }
    answer(out)
}
