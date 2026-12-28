//! The pinned schemas, and the endpoints that manage them. The verdict is
//! exposed through the payload filter (`valid`, `violations`), so the tree,
//! the history, the search and the alerts all know it.

use std::sync::Arc;

use axum::extract::State;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::expect::{Expected, Violation};
use crate::http::{ApiResult, Body, Params, bad_request, json as answer, success};
use crate::message::{Kind, now_ms};
use crate::server::App;
use crate::settings::Settings;
use crate::subject;

const SETTINGS_KEY: &str = "ne.schemas.v1";
/// Every message is matched against all of them.
const MAX_PINNED: usize = 200;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Pinned {
    pub id: String,
    pub pattern: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
    pub pinned_at: i64,
    /// How many messages it was derived from.
    pub samples: usize,
    #[serde(flatten)]
    pub expected: Expected,
}

#[derive(Default)]
pub struct Registry(RwLock<Vec<Pinned>>);

impl Registry {
    pub fn load(settings: Option<&Settings>) -> Self {
        let raw = settings.and_then(|s| s.get(SETTINGS_KEY));
        let list = raw
            .map(serde_json::from_value)
            .transpose()
            .unwrap_or_else(|e| {
                crate::log!("schemas: saved schemas unreadable: {e}");
                None
            });
        Registry(RwLock::new(list.unwrap_or_default()))
    }

    /// The schema for a subject; the most specific pattern wins.
    fn with<T>(&self, subject: &str, f: impl FnOnce(&Pinned) -> T) -> Option<T> {
        let all = self.0.read();
        let matching = all.iter().filter(|p| subject::matches(&p.pattern, subject));
        // The first of equals: the list is sorted by pattern.
        let best = matching
            .rev()
            .max_by_key(|p| subject::literal_prefix(&p.pattern).len());
        best.map(f)
    }

    /// The violations and the pattern that judged; "" when none is pinned.
    pub fn check(
        &self,
        subject: &str,
        kind: Kind,
        payload: Option<&[u8]>,
    ) -> (Vec<String>, String) {
        self.with(subject, |p| {
            let found = payload
                .map(|data| p.expected.check(kind, data))
                .unwrap_or_default();
            (strings(&found), p.pattern.clone())
        })
        .unwrap_or_default()
    }

    fn change(
        &self,
        settings: Option<&Settings>,
        f: impl FnOnce(&mut Vec<Pinned>) -> ApiResult<()>,
    ) -> ApiResult<()> {
        let mut all = self.0.write();
        f(&mut all)?;
        all.sort_by(|a, b| a.pattern.cmp(&b.pattern));
        if let Some(s) = settings
            && let Err(e) = s.set(SETTINGS_KEY, json!(*all))
        {
            crate::log!("schemas: cannot save: {e}");
        }
        Ok(())
    }
}

fn strings(found: &[Violation]) -> Vec<String> {
    found.iter().map(Violation::to_string).collect()
}

pub async fn list(State(app): State<Arc<App>>) -> ApiResult {
    answer(json!({ "schemas": *app.pinned.0.read() }))
}

/// Pins one, replacing what was pinned for the same pattern.
pub async fn put(State(app): State<Arc<App>>, Body(mut p): Body<Pinned>) -> ApiResult {
    if p.pattern.is_empty() {
        return Err(bad_request("pattern is required"));
    }
    if p.expected.fields.is_empty() {
        return Err(bad_request(
            "a schema without fields would accept everything",
        ));
    }
    p.pinned_at = now_ms();
    if p.id.is_empty() {
        p.id = p.pattern.clone();
    }
    app.pinned.change(app.settings.as_deref(), |all| {
        let others = all.iter().filter(|o| o.pattern != p.pattern).count();
        if others >= MAX_PINNED {
            return Err(bad_request("too many pinned schemas"));
        }
        all.retain(|o| o.pattern != p.pattern);
        all.push(p.clone());
        Ok(())
    })?;
    answer(p)
}

pub async fn delete(State(app): State<Arc<App>>, q: Params) -> ApiResult {
    app.pinned.change(app.settings.as_deref(), |all| {
        all.retain(|p| p.pattern != q.get("pattern"));
        Ok(())
    })?;
    success()
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Check {
    subject: String,
    payload: String,
    kind: Option<Kind>,
}

/// Judges one payload that has not been published yet.
pub async fn check(State(app): State<Arc<App>>, Body(c): Body<Check>) -> ApiResult {
    let kind = c.kind.unwrap_or(Kind::Json);
    let verdict = app.pinned.with(&c.subject, |p| {
        let found = strings(&p.expected.check(kind, c.payload.as_bytes()));
        json!({ "pinned": true, "pattern": p.pattern, "violations": found })
    });
    answer(verdict.unwrap_or_else(|| json!({ "pinned": false, "violations": [] })))
}
