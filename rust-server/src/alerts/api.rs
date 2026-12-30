//! /api/alerts: the rules, the active alerts, the log and the maintenance
//! windows. Rules and windows live in the settings.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::task::block_in_place;

use super::{Alert, Engine, Event, Maintenance, Rule};
use crate::auth::Identity;
use crate::filter;
use crate::history::db::{Page, Scope};
use crate::http::{
    ApiError, ApiResult, Body, Caller, List, Params, bad_request, error, json as answer, not_found,
};
use crate::message::NatsMessage;
use crate::server::App;
use crate::settings::Settings;
use crate::subject;
use crate::ws::Client;

pub const RULES_KEY: &str = "ne.alerts.v1";
const MAINTENANCE_KEY: &str = "ne.alerts.maintenance.v1";

/// How many recorded messages a rule is tried on per connection. A pattern
/// with a wildcard is read through its literal prefix, so more are scanned.
const TEST_LIMIT: usize = 200;
const TEST_SCAN: usize = 25 * TEST_LIMIT;
const TEST_MATCHES: usize = 5;

/// The websocket event: what is active, and what changed since the last one.
#[derive(Serialize)]
pub struct Push {
    #[serde(rename = "type")]
    kind: &'static str,
    active: Vec<Alert>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    events: Vec<Event>,
}

impl Push {
    pub fn new(active: &[Alert], events: &[Event], client: &Client) -> Self {
        Push {
            kind: "alerts",
            active: active
                .iter()
                .filter(|a| client.may_see(&a.conn_id))
                .cloned()
                .collect(),
            events: events
                .iter()
                .filter(|e| client.may_see(&e.conn_id))
                .cloned()
                .map(|e| shown_event(e, client.rights.runs_server))
                .collect(),
        }
    }
}

/// An event without why its notification failed, for who may not change the
/// rules: the reason names where it was sent.
fn shown_event(mut e: Event, runs_server: bool) -> Event {
    if !e.webhook_error.is_empty() && !runs_server {
        e.webhook_error = "the notification could not be sent".into();
    }
    e
}

/// Rules and maintenance windows hold for every connection: a rule sends what
/// it matches on any of them to its webhook.
fn for_every_connection(id: &Identity) -> ApiResult<()> {
    if id.runs_server() {
        return Ok(());
    }
    error(
        StatusCode::FORBIDDEN,
        "this account may not change what holds for every connection",
    )
}

/// Takes over the rules and windows of the last run.
pub fn load(engine: &Arc<Engine>, settings: &Settings) {
    fn list<T: DeserializeOwned>(settings: &Settings, key: &str) -> Result<Vec<T>, String> {
        let raw = settings.get(key).map(serde_json::from_value).transpose();
        raw.map(Option::unwrap_or_default)
            .map_err(|e| e.to_string())
    }
    if let Err(e) = list(settings, RULES_KEY).and_then(|r| engine.set_rules(r)) {
        crate::log!("alerts: saved rules rejected: {e}");
    }
    if let Err(e) = list(settings, MAINTENANCE_KEY).and_then(|m| engine.set_maintenance(m)) {
        crate::log!("alerts: saved maintenance windows rejected: {e}");
    }
}

fn save(app: &App, key: &str, v: impl Serialize) {
    if let Some(s) = &app.settings
        && let Err(e) = s.set(key, json!(v))
    {
        crate::log!("alerts: cannot save {key}: {e}");
    }
}

fn set_rules(app: &App, rules: Vec<Rule>) -> ApiResult<()> {
    app.alerts.set_rules(rules).map_err(bad_request)?;
    save(app, RULES_KEY, app.alerts.rules());
    app.alerts.flush();
    Ok(())
}

pub async fn active(State(app): State<Arc<App>>, Caller(id): Caller) -> ApiResult {
    let mut active = app.alerts.active();
    active.retain(|a| app.allows(&id, &a.conn_id));
    answer(json!({ "active": active }))
}

pub async fn events(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let mut events = app.alerts.events(q.limit("limit", 200, 1000));
    events.retain(|e| app.allows(&id, &e.conn_id));
    let events: Vec<_> = events
        .into_iter()
        .map(|e| shown_event(e, id.runs_server()))
        .collect();
    answer(json!({ "events": events }))
}

/// Where a rule sends to is only for who may change it: whoever has the URL of
/// a webhook can post to it.
pub async fn rules(State(app): State<Arc<App>>, Caller(id): Caller) -> ApiResult {
    let mut rules = app.alerts.rules();
    if !id.runs_server() {
        for r in &mut rules {
            r.webhook.clear();
            r.webhook_format.clear();
            r.email.clear();
        }
    }
    answer(json!({ "rules": rules }))
}

pub async fn put_rules(
    state: State<Arc<App>>,
    Caller(id): Caller,
    List(rules): List<Rule>,
) -> ApiResult {
    for_every_connection(&id)?;
    set_rules(&state, rules)?;
    self::rules(state, Caller(id)).await
}

pub async fn put_rule(
    State(app): State<Arc<App>>,
    Caller(caller): Caller,
    Path(id): Path<String>,
    Body(mut rule): Body<Rule>,
) -> ApiResult {
    for_every_connection(&caller)?;
    rule.id = id;
    let mut rules = app.alerts.rules();
    match rules.iter_mut().find(|r| r.id == rule.id) {
        Some(r) => *r = rule.clone(),
        None => rules.push(rule.clone()),
    }
    set_rules(&app, rules)?;
    answer(rule)
}

pub async fn delete_rule(
    State(app): State<Arc<App>>,
    Caller(caller): Caller,
    Path(id): Path<String>,
) -> ApiResult {
    for_every_connection(&caller)?;
    let mut rules = app.alerts.rules();
    let before = rules.len();
    rules.retain(|r| r.id != id);
    if rules.len() == before {
        return Err(not_found("no such rule"));
    }
    set_rules(&app, rules)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(serde::Deserialize)]
pub struct Ack {
    #[serde(default)]
    key: String,
    acked: Option<bool>,
}

/// Seen: the alert stays until it resolves, but no longer counts as new.
pub async fn ack(state: State<Arc<App>>, Caller(id): Caller, Body(b): Body<Ack>) -> ApiResult {
    let app = &state.0;
    let hidden = |a: &Alert| a.key == b.key && !app.allows(&id, &a.conn_id);
    if app.alerts.active().iter().any(hidden)
        || !app.alerts.ack(&b.key, &id.name, b.acked.unwrap_or(true))
    {
        return Err(not_found("no such alert"));
    }
    app.alerts.flush();
    active(state, Caller(id)).await
}

pub async fn maintenance(State(app): State<Arc<App>>) -> ApiResult {
    answer(json!({ "windows": app.alerts.maintenance() }))
}

pub async fn put_maintenance(
    state: State<Arc<App>>,
    Caller(id): Caller,
    List(list): List<Maintenance>,
) -> ApiResult {
    for_every_connection(&id)?;
    state.alerts.set_maintenance(list).map_err(bad_request)?;
    save(&state, MAINTENANCE_KEY, state.alerts.maintenance());
    state.alerts.flush();
    maintenance(state).await
}

/// Tries a rule on what is already recorded, before it is saved.
pub async fn test_rule(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    Path(rule_id): Path<String>,
    Body(mut rule): Body<Rule>,
) -> ApiResult {
    rule.id = rule_id;
    rule.validate().map_err(bad_request)?;
    let program = filter::compile_opt(&rule.expr).map_err(bad_request)?;
    let sample = block_in_place(|| {
        let conns = app.visible(&id);
        let mut out = Vec::new();
        for prefix in prefixes(&app, &rule.pattern) {
            for conn in &conns {
                let recorded = recorded(&app, &conn.id, &prefix).into_iter();
                let matching = recorded.filter(|m| subject::matches(&rule.pattern, &m.subject));
                out.extend(matching.take(TEST_LIMIT));
            }
        }
        out
    });
    let sampled = sample.len();
    let mut matches = filter::keep(program.as_deref(), sample, usize::MAX);
    let matched = matches.len();
    matches.truncate(TEST_MATCHES);
    let mut out = json!({ "sampled": sampled, "matched": matched, "matches": matches });
    if sampled == 0 {
        out["note"] =
            "nothing recorded yet for this pattern; the rule still applies to new messages".into();
    }
    Ok::<_, ApiError>(Json(out).into_response())
}

/// The newest messages below a prefix: from the database, which still has
/// what came before a restart, or else from memory.
fn recorded(app: &App, conn: &str, prefix: &str) -> Vec<NatsMessage> {
    let page = Page {
        to: i64::MAX,
        limit: TEST_SCAN,
        ..Default::default()
    };
    let from_db = app
        .history
        .db()
        .map(|db| db.range(conn, prefix, Scope::WithBelow, page));
    let msgs = from_db.transpose().unwrap_or_else(|e| {
        crate::log!("alerts: rule test reads memory, database failed: {e}");
        None
    });
    msgs.filter(|m| !m.is_empty())
        .unwrap_or_else(|| app.history.search(conn, prefix, "", TEST_SCAN, 0))
}

/// The branches a pattern can be sampled from. One that starts with a
/// wildcard has no prefix of its own: the subscribed ones stand in for it.
fn prefixes(app: &App, pattern: &str) -> Vec<String> {
    let own = subject::literal_prefix(pattern);
    if !own.is_empty() {
        return vec![own];
    }
    let subs = app
        .store
        .statuses()
        .into_iter()
        .flat_map(|s| s.subscriptions);
    let mut out: Vec<_> = subs
        .map(|s| subject::literal_prefix(&s))
        .filter(|p| !p.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}
