//! The settings of an installation with a directory of its own. The browser
//! mirrors them into its local storage.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use bytes::Bytes;
use serde_json::json;
use tokio::task::block_in_place;

use crate::http::{ApiResult, bad_request, error, internal, json as answer, not_found, success};
use crate::server::App;
use crate::settings::Settings;

const MAX_BYTES: usize = 4 << 20;

/// Entries that are not the browser's: the sessions and the personal tokens,
/// which whoever reads them could use or forge.
fn server_owned(key: &str) -> bool {
    key.starts_with(crate::auth::SETTINGS_PREFIX)
}

fn refuse_server_owned(key: &str) -> ApiResult<()> {
    if server_owned(key) {
        return error(StatusCode::FORBIDDEN, "this entry belongs to the server");
    }
    Ok(())
}

fn store(app: &App) -> ApiResult<&Settings> {
    app.settings
        .as_deref()
        .ok_or_else(|| not_found("not found"))
}

pub async fn all(State(app): State<Arc<App>>) -> ApiResult {
    let mut entries = block_in_place(|| store(&app)?.all().map_err(internal))?;
    entries.retain(|key, _| !server_owned(key));
    answer(json!({ "entries": entries }))
}

pub async fn put(State(app): State<Arc<App>>, Path(key): Path<String>, body: Bytes) -> ApiResult {
    refuse_server_owned(&key)?;
    if body.len() > MAX_BYTES {
        return error(StatusCode::PAYLOAD_TOO_LARGE, "setting too large");
    }
    let value = serde_json::from_slice(&body).map_err(bad_request)?;
    block_in_place(|| store(&app)?.set(&key, value).map_err(bad_request))?;
    success()
}

pub async fn delete(State(app): State<Arc<App>>, Path(key): Path<String>) -> ApiResult {
    refuse_server_owned(&key)?;
    block_in_place(|| store(&app)?.delete(&key).map_err(bad_request))?;
    success()
}
