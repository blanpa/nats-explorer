//! The settings of an installation with a directory of its own. The browser
//! mirrors them into its local storage.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use bytes::Bytes;
use serde_json::{Map, Value, json};
use tokio::task::block_in_place;

use crate::auth::{Identity, Role};
use crate::connection::{redact_url, scrubber};
use crate::http::{
    ApiError, ApiResult, Caller, bad_request, error, internal, json as answer, not_found, success,
};
use crate::server::App;
use crate::settings::{CONNECTIONS_KEY, Settings};

const MAX_BYTES: usize = 4 << 20;

/// Entries that are not the browser's: the sessions and the personal tokens,
/// which whoever reads them could use or forge.
fn server_owned(key: &str) -> bool {
    key.starts_with(crate::auth::SETTINGS_PREFIX)
}

/// Entries that say what the server does for everybody. They have an API of
/// their own; an account narrowed to some connections does not write them.
fn installation_wide(key: &str) -> bool {
    key == crate::history::persistence::SETTINGS_KEY
        || key.starts_with("ne.alerts.")
        || key.starts_with("ne.schemas.")
}

fn may_write(id: &Identity, key: &str) -> ApiResult<()> {
    if server_owned(key) {
        return error(StatusCode::FORBIDDEN, "this entry belongs to the server");
    }
    if id.is_restricted() && installation_wide(key) {
        return error(
            StatusCode::FORBIDDEN,
            "this account may not change what holds for every connection",
        );
    }
    Ok(())
}

/// Takes the passwords and tokens in the URLs of saved connections
/// (`nats://user:secret@host`) out of them, wherever they are repeated: a
/// connection may be named after its URL. The store itself only sets the
/// credential fields apart.
fn redact_urls(saved: &mut Value) {
    let connections = saved.as_array_mut().into_iter().flatten();
    for c in connections.filter_map(Value::as_object_mut) {
        let mut urls = Vec::new();
        each_text(c, |key, text| {
            if is_url(key, text) {
                urls.push(text.clone());
            }
        });
        let scrub = scrubber(&urls);
        each_text(c, |key, text| {
            *text = scrub(text);
            if is_url(key, text) {
                *text = redact_url(text);
            }
        });
    }
}

/// A server is an address also without a scheme.
fn is_url(key: &str, text: &str) -> bool {
    key.eq_ignore_ascii_case("servers") || text.contains("://")
}

/// Visits every text of a saved connection, in lists too.
fn each_text(c: &mut Map<String, Value>, mut visit: impl FnMut(&str, &mut String)) {
    for (key, value) in c {
        match value {
            Value::String(s) => visit(key, s),
            Value::Array(items) => {
                for item in items {
                    if let Value::String(s) = item {
                        visit(key, s);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Whether a saved connection has no id, or spells one of the fields the
/// check goes by a second way: the server in Go, which may read the same
/// file, takes "ID" for "id".
fn ambiguous(c: &Value) -> bool {
    let twice = |key: &String| {
        ["id", "name"]
            .iter()
            .any(|n| key != n && key.eq_ignore_ascii_case(n))
    };
    c["id"].as_str().unwrap_or("").is_empty() || c.as_object().is_some_and(|c| c.keys().any(twice))
}

/// Parts saved connections into those an account may use and the others.
fn split(id: &Identity, saved: Value) -> (Vec<Value>, Vec<Value>) {
    let all = match saved {
        Value::Array(all) => all,
        _ => Vec::new(),
    };
    let text = |c: &Value, key: &str| c[key].as_str().unwrap_or("").to_string();
    all.into_iter()
        .partition(|c| id.allows(&text(c, "id"), &text(c, "name")))
}

/// What an account narrowed to some connections stores when it saves its
/// list: the connections it does not see stay as they are.
/// Neither do they take an id that `is_free` refuses: connecting at start
/// opens it without asking who saved it.
fn narrowed(
    id: &Identity,
    wanted: Value,
    stored: Value,
    is_free: impl Fn(&str) -> Result<bool, String>,
) -> Result<Value, String> {
    let (mut mine, foreign) = split(id, wanted);
    if !foreign.is_empty() {
        return Err("this account may not save a connection under that name".into());
    }
    let (_, hidden) = split(id, stored);
    if mine.iter().any(ambiguous) {
        return Err("a connection needs an id, and only one".into());
    }
    for c in &mine {
        if hidden.iter().any(|h| h["id"] == c["id"]) || !is_free(c["id"].as_str().unwrap_or(""))? {
            return Err("this account may not replace that connection".into());
        }
    }
    mine.extend(hidden);
    Ok(Value::Array(mine))
}

fn store(app: &App) -> ApiResult<&Settings> {
    app.settings
        .as_deref()
        .ok_or_else(|| not_found("not found"))
}

/// The entries the caller may see: the credentials of the saved connections
/// go to admins, and an account narrowed to some connections gets only those.
pub async fn all(State(app): State<Arc<App>>, Caller(id): Caller) -> ApiResult {
    let store = store(&app)?;
    let mut entries = block_in_place(|| store.all()).map_err(internal)?;
    // The rules name where alerts are sent, and a webhook URL is a key.
    entries.retain(|key, _| {
        !server_owned(key) && (id.runs_server() || key != crate::alerts::api::RULES_KEY)
    });
    if let Some(saved) = entries.get_mut(CONNECTIONS_KEY) {
        if id.role != Role::Admin {
            *saved = store.get(CONNECTIONS_KEY).unwrap_or_default();
            redact_urls(saved);
        }
        if id.is_restricted() {
            *saved = Value::Array(split(&id, saved.take()).0);
        }
    }
    answer(json!({ "entries": entries }))
}

pub async fn put(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    Path(key): Path<String>,
    body: Bytes,
) -> ApiResult {
    may_write(&id, &key)?;
    if body.len() > MAX_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "setting too large");
    }
    let mut value: Value = serde_json::from_slice(&body).map_err(bad_request)?;
    let store = store(&app)?;
    if id.is_restricted() && key == CONNECTIONS_KEY {
        let mut stored = block_in_place(|| store.all()).map_err(internal)?;
        let stored = stored.remove(CONNECTIONS_KEY).unwrap_or_default();
        value = block_in_place(|| narrowed(&id, value, stored, |conn| app.is_free(&id, conn)))
            .map_err(|e| ApiError(StatusCode::FORBIDDEN, e))?;
    }
    block_in_place(|| store.set(&key, value)).map_err(bad_request)?;
    success()
}

pub async fn delete(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    Path(key): Path<String>,
) -> ApiResult {
    may_write(&id, &key)?;
    if id.is_restricted() && key == CONNECTIONS_KEY {
        return error(
            StatusCode::FORBIDDEN,
            "this account may not change what holds for every connection",
        );
    }
    block_in_place(|| store(&app)?.delete(&key).map_err(bad_request))?;
    success()
}
