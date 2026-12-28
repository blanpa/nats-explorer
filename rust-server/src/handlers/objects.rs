//! Object stores and what is in them.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::object_store::{ObjectMetadata, ObjectStore};
use axum::body::Body as RawBody;
use axum::extract::{Path, Request, State};
use axum::http::header;
use axum::response::IntoResponse;
use base64::prelude::{BASE64_STANDARD, Engine};
use futures_util::{StreamExt, TryStreamExt};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use tokio::io::AsyncRead;
use tokio_util::io::{ReaderStream, StreamReader};

use super::jetstream::{Js, set, text};
use super::streams::seal_stream;
use crate::connection::null_default;
use crate::handlers::kv::missing_bucket;
use crate::http::{
    ApiResult, Body, Params, bad_gateway, bad_request, json as answer, not_found, parse_body,
    success,
};
use crate::message::headers_of;
use crate::server::{App, MAX_BODY};

const PREFIX: &str = "OBJ_";
const MAX_BULK: usize = 10_000;
const UPLOAD: Duration = Duration::from_secs(300);

type Shared = State<Arc<App>>;

async fn open(app: &App, q: &Params, store: &str) -> ApiResult<ObjectStore> {
    Js::of(app, q)?
        .context()
        .get_object_store(store)
        .await
        .map_err(|e| not_found(missing_bucket(&e)))
}

pub async fn list(State(app): Shared, q: Params) -> ApiResult {
    let streams = Js::of(&app, &q)?.streams().await?;
    let describe = |si: &Value| {
        let c = &si["config"];
        let name = text(c, "name");
        let bucket = name.strip_prefix(PREFIX)?;
        Some(json!({
            "bucket": bucket,
            "description": text(c, "description"),
            "size": si["state"]["bytes"],
            "storage": if c["storage"] == "memory" { "Memory" } else { "File" },
            "sealed": c["sealed"].as_bool().unwrap_or(false),
            "replicas": c["num_replicas"],
            "chunks": si["state"]["messages"],
            "backingStreamName": name,
        }))
    };
    answer(streams.iter().filter_map(describe).collect::<Vec<_>>())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    bucket: String,
    description: String,
    max_bytes: i64,
    storage: String,
    replicas: i64,
    ttl: i64,
}

pub async fn create(State(app): Shared, q: Params, Body(b): Body<Settings>) -> ApiResult {
    let js = Js::of(&app, &q)?;
    if b.bucket.is_empty() {
        return Err(bad_request("bucket required"));
    }
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if !b.bucket.chars().all(valid) {
        return Err(bad_request("invalid bucket name"));
    }
    let name = format!("{PREFIX}{}", b.bucket);
    let mut cfg = json!({
        "name": name,
        "subjects": [format!("$O.{}.C.>", b.bucket), format!("$O.{}.M.>", b.bucket)],
        "retention": "limits",
        "storage": if b.storage == "memory" { "memory" } else { "file" },
        "discard": "new",
        "max_age": b.ttl.max(0),
        "max_bytes": if b.max_bytes > 0 { b.max_bytes } else { -1 },
        "num_replicas": b.replicas.max(1),
        "allow_rollup_hdrs": true,
        "allow_direct": true,
    });
    if !b.description.is_empty() {
        set(&mut cfg, "description", b.description);
    }
    js.stream("CREATE", &name, &cfg)
        .await
        .map_err(bad_gateway)?;
    answer(json!({ "success": true, "bucket": b.bucket }))
}

pub async fn delete(State(app): Shared, Path(store): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    js.stream("DELETE", &format!("{PREFIX}{store}"), &Value::Null)
        .await
        .map_err(bad_gateway)?;
    success()
}

pub async fn seal(State(app): Shared, Path(store): Path<String>, q: Params) -> ApiResult {
    seal_stream(&Js::of(&app, &q)?, &format!("{PREFIX}{store}")).await?;
    success()
}

pub async fn objects(State(app): Shared, Path(store): Path<String>, q: Params) -> ApiResult {
    let store = open(&app, &q, &store).await?;
    let mut list = store.list().await.map_err(bad_gateway)?;
    let mut out = Vec::new();
    while let Some(o) = list.next().await {
        let o = o.map_err(bad_gateway)?;
        if o.deleted {
            continue;
        }
        let headers = headers_of(o.headers.as_ref());
        out.push(json!({
            "name": o.name,
            "description": o.description.unwrap_or_default(),
            "size": o.size,
            "chunks": o.chunks,
            "nuid": o.nuid,
            "digest": o.digest.unwrap_or_default(),
            "deleted": false,
            "mtime": o.modified.and_then(|t| t.replace_nanosecond(0).ok()?.format(&Rfc3339).ok()),
            "headers": Some(headers).filter(|h| !h.is_empty()),
        }));
    }
    answer(out)
}

type Object = Path<(String, String)>;

pub async fn get(State(app): Shared, Path((store, name)): Object, q: Params) -> ApiResult {
    let store = open(&app, &q, &store).await?;
    let object = store.get(&name).await.map_err(not_found)?;
    let kind = mime_guess::from_path(&name).first_or_octet_stream();
    let headers = [
        (header::CONTENT_TYPE, kind.to_string()),
        (header::CONTENT_DISPOSITION, attachment(&name)),
        (header::CONTENT_LENGTH, object.info().size.to_string()),
    ];
    Ok((headers, RawBody::from_stream(ReaderStream::new(object))).into_response())
}

/// The header that makes a browser save an answer under a name.
pub fn attachment(name: &str) -> String {
    if name.chars().all(|c| c == ' ' || c.is_ascii_graphic()) {
        let quoted = name.replace('\\', "\\\\").replace('"', "\\\"");
        return format!("attachment; filename=\"{quoted}\"");
    }
    format!(
        "attachment; filename*=utf-8''{}",
        utf8_percent_encode(name, NON_ALPHANUMERIC)
    )
}

#[derive(Deserialize)]
struct Envelope {
    data: Option<String>,
    #[serde(default)]
    description: String,
}

/// Takes a file as the body, or as JSON the envelope
/// {"data": "<base64>", "description": "…"}.
pub async fn put(
    State(app): Shared,
    Path((store, name)): Object,
    q: Params,
    req: Request,
) -> ApiResult {
    let store = open(&app, &q, &store).await?;
    let is_json =
        crate::http::header(req.headers(), "content-type").starts_with("application/json");
    let (description, mut data): (String, Box<dyn AsyncRead + Unpin + Send>) = if is_json {
        let body = axum::body::to_bytes(req.into_body(), MAX_BODY)
            .await
            .map_err(bad_request)?;
        let b: Envelope = parse_body(&body)?;
        // A JSON file sent as itself has no "data" and would be stored empty.
        let data = b.data.ok_or_else(|| {
            bad_request(
                r#"a JSON body is the envelope {"data": "<base64>"}; send a file as application/octet-stream"#,
            )
        })?;
        let data = BASE64_STANDARD
            .decode(data)
            .map_err(|_| bad_request("invalid base64 data"))?;
        (b.description, Box::new(std::io::Cursor::new(data)))
    } else {
        let body = req
            .into_body()
            .into_data_stream()
            .map_err(std::io::Error::other);
        (
            q.get("description").into(),
            Box::new(StreamReader::new(body)),
        )
    };
    let meta = ObjectMetadata {
        name: name.clone(),
        description: Some(description).filter(|d| !d.is_empty()),
        ..Default::default()
    };
    let put = tokio::time::timeout(UPLOAD, store.put(meta, &mut data)).await;
    let info = put
        .map_err(|_| bad_gateway("the upload took too long"))?
        .map_err(bad_gateway)?;
    answer(json!({ "success": true, "name": name, "size": info.size, "chunks": info.chunks }))
}

pub async fn delete_object(
    State(app): Shared,
    Path((store, name)): Object,
    q: Params,
) -> ApiResult {
    open(&app, &q, &store)
        .await?
        .delete(&name)
        .await
        .map_err(bad_gateway)?;
    success()
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Bulk {
    #[serde(deserialize_with = "null_default")]
    names: Vec<String>,
}

pub async fn delete_objects(
    State(app): Shared,
    Path(store): Path<String>,
    q: Params,
    Body(b): Body<Bulk>,
) -> ApiResult {
    let store = open(&app, &q, &store).await?;
    if b.names.is_empty() || b.names.len() > MAX_BULK {
        return Err(bad_request("between 1 and 10000 names"));
    }
    let total = b.names.len();
    let mut failed = BTreeMap::new();
    for name in b.names {
        if let Err(e) = store.delete(&name).await {
            failed.insert(name, e.to_string());
        }
    }
    answer(json!({ "deleted": total - failed.len(), "failed": failed }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(
            attachment(r#"a "b".txt"#),
            r#"attachment; filename="a \"b\".txt""#
        );
        assert_eq!(
            attachment("ü.txt"),
            "attachment; filename*=utf-8''%C3%BC%2Etxt"
        );
        assert!(!attachment("a\r\nb").contains('\n'));
    }
}
