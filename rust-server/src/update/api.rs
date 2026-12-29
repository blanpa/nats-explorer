//! /api/update. The desktop app replaces itself when the user asks. A server, a
//! container or a .deb package is updated by whoever installed it, and the
//! answer says so.

use std::io::Write;
use std::sync::Arc;

use axum::extract::multipart::{Field, MultipartRejection};
use axum::extract::{Multipart, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use tempfile::NamedTempFile;
use tokio::task::block_in_place;

use super::{Status, Updater};
use crate::http::{
    self, ApiError, ApiResult, bad_request, error, host, internal, json as answer, not_found,
};
use crate::server::App;

/// The largest desktop package is around 30 MB.
pub const MAX_UPLOAD: usize = 600 << 20;
const NO_UPDATES: &str = "a server is updated by whoever runs it";

pub async fn status(State(app): State<Arc<App>>) -> ApiResult {
    answer(match &app.cfg.updater {
        Some(u) => u.status(),
        None => Status {
            reason: NO_UPDATES.into(),
            ..Default::default()
        },
    })
}

/// The updater, for a request that may use it: a web page of another origin
/// does not get to replace the app, which listens on loopback without a login.
fn updater<'a>(app: &'a App, headers: &HeaderMap) -> ApiResult<&'a Arc<Updater>> {
    let updater = app
        .cfg
        .updater
        .as_ref()
        .ok_or_else(|| not_found(NO_UPDATES))?;
    let origin = http::header(headers, "origin");
    let from = origin.parse::<Uri>().ok();
    let from = from.as_ref().and_then(Uri::authority);
    if !origin.is_empty() && !from.is_some_and(|a| a.as_str().eq_ignore_ascii_case(host(headers))) {
        return error(
            StatusCode::FORBIDDEN,
            "an update is started from the app itself",
        );
    }
    Ok(updater)
}

fn conflict(msg: String) -> ApiError {
    ApiError(StatusCode::CONFLICT, msg)
}

pub async fn start(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult {
    answer(updater(&app, &headers)?.start().map_err(conflict)?)
}

/// The version the last update replaced, back in place.
pub async fn rollback(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult {
    let updater = updater(&app, &headers)?;
    answer(block_in_place(|| updater.rollback()).map_err(conflict)?)
}

pub async fn restart(State(app): State<Arc<App>>, headers: HeaderMap) -> ApiResult {
    updater(&app, &headers)?
        .request_restart()
        .map_err(conflict)?;
    answer(serde_json::json!({ "ok": true }))
}

/// A release brought along, for a machine without internet.
pub async fn file(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    form: Result<Multipart, MultipartRejection>,
) -> ApiResult {
    let updater = updater(&app, &headers)?;
    let form =
        form.map_err(|_| bad_request("expected the files of the release as multipart/form-data"))?;
    let up = read(form).await?;
    let status = block_in_place(|| updater.install_file(up.package.path(), &up.sums, &up.sig));
    answer(status.map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, e))?)
}

struct Upload {
    package: NamedTempFile,
    sums: Vec<u8>,
    sig: Vec<u8>,
}

/// Takes an upload apart by the names the release gives its files. A browser
/// that renamed a second download to "SHA256SUMS (1).txt" keeps the suffix,
/// which is all that counts.
async fn read(mut form: Multipart) -> ApiResult<Upload> {
    let (mut package, mut sums, mut sig) = (None, None, None);
    while let Some(field) = form.next_field().await.map_err(bad_request)? {
        let name = field.file_name().unwrap_or("").to_lowercase();
        if name.is_empty() {
            continue;
        } else if name.ends_with(".sig") {
            sig = Some(small(field, 1 << 10).await?);
        } else if name.ends_with(".txt") {
            sums = Some(small(field, 1 << 20).await?);
        } else if package.is_some() {
            return Err(bad_request("choose one package, not several"));
        } else {
            package = Some(save(field).await?);
        }
    }
    let missing = |what: &str| bad_request(format!("{what} of the release is missing"));
    Ok(Upload {
        package: package.ok_or_else(|| missing("the package"))?,
        sums: sums.ok_or_else(|| missing("SHA256SUMS.txt"))?,
        sig: sig.ok_or_else(|| missing("SHA256SUMS.txt.sig"))?,
    })
}

async fn small(mut field: Field<'_>, limit: usize) -> ApiResult<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(chunk) = field.chunk().await.map_err(bad_request)? {
        out.extend_from_slice(&chunk);
        if out.len() > limit {
            return Err(bad_request(
                "the checksums or their signature are too large",
            ));
        }
    }
    Ok(out)
}

async fn save(mut field: Field<'_>) -> ApiResult<NamedTempFile> {
    let mut file = NamedTempFile::with_prefix("nats-explorer-upload-").map_err(internal)?;
    while let Some(chunk) = field.chunk().await.map_err(bad_request)? {
        file.write_all(&chunk).map_err(internal)?;
    }
    Ok(file)
}
