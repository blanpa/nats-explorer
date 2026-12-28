//! Key-Value buckets and their entries. A bucket is configured through the
//! stream behind it, so settings this server does not know stay as they are.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_nats::jetstream::context::KeyValueErrorKind;
use async_nats::jetstream::kv::{CreateErrorKind, Entry, Operation, Store, UpdateErrorKind};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;

use super::jetstream::{Js, object, set, set_or_remove, text};
use super::streams::{merge_metadata, missing};
use crate::connection::null_default;
use crate::http::{
    ApiResult, Body, Params, bad_gateway, bad_request, json as answer, not_found, parse_body,
    success,
};
use crate::message::encode_payload;
use crate::server::App;

pub const PREFIX: &str = "KV_";
const MAX_BULK: usize = 10_000;
const INVALID_KEY: &str =
    "invalid key: letters, digits and - / _ = . are allowed, and no . at either end";
/// The longest a stream remembers message ids, and never longer than a value.
const DUPLICATES: i64 = 120_000_000_000;

type Shared = State<Arc<App>>;

async fn open(app: &App, q: &Params, bucket: &str) -> ApiResult<Store> {
    Js::of(app, q)?
        .context()
        .get_key_value(bucket)
        .await
        .map_err(|e| match e.kind() {
            KeyValueErrorKind::InvalidStoreName => bad_request("invalid bucket name"),
            _ => not_found(missing_bucket(&e)),
        })
}

/// The library wraps the answer of the server; a missing bucket is said plainly.
pub fn missing_bucket(e: &dyn std::error::Error) -> String {
    let text = e.to_string();
    if text.contains("error code 10059") {
        "bucket not found".into()
    } else {
        text
    }
}

/// The library names one of its rules for every key it refuses.
fn check_key(key: &str) -> ApiResult<()> {
    let valid = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '/' | '_' | '=' | '.');
    if key.is_empty() || key.starts_with('.') || key.ends_with('.') || !key.chars().all(valid) {
        return Err(bad_request(INVALID_KEY));
    }
    Ok(())
}

fn stream_of(bucket: &str) -> String {
    format!("{PREFIX}{bucket}")
}

fn describe(si: &Value) -> Value {
    let c = &si["config"];
    let name = text(c, "name");
    let source = |s: &Value| {
        let mut out = json!({ "bucket": text(s, "name").trim_start_matches(PREFIX) });
        if let Some(api) = s["external"]["api"].as_str() {
            set(&mut out, "externalApi", api);
        }
        out
    };
    let mut out = json!({
        "bucket": name.trim_start_matches(PREFIX),
        "description": text(c, "description"),
        "values": si["state"]["messages"],
        "history": c["max_msgs_per_subject"],
        "ttl": c["max_age"].as_i64().unwrap_or(0),
        "maxValueSize": c["max_msg_size"].as_i64().unwrap_or(0),
        "maxBytes": c["max_bytes"],
        "storage": if c["storage"] == "memory" { "Memory" } else { "File" },
        "replicas": c["num_replicas"],
        "bytes": si["state"]["bytes"],
        "backingStreamName": name,
        "compression": c["compression"] == "s2",
    });
    if c["mirror"].is_object() {
        set(&mut out, "mirror", source(&c["mirror"]));
    }
    if let Some(s) = c["sources"].as_array().filter(|s| !s.is_empty()) {
        set(
            &mut out,
            "sources",
            s.iter().map(source).collect::<Vec<_>>(),
        );
    }
    if c["metadata"].as_object().is_some_and(|m| !m.is_empty()) {
        set(&mut out, "metadata", c["metadata"].clone());
    }
    if c["placement"].is_object() {
        let p = &c["placement"];
        set(
            &mut out,
            "placement",
            json!({ "cluster": text(p, "cluster"), "tags": p["tags"] }),
        );
    }
    out
}

pub async fn list(State(app): Shared, q: Params) -> ApiResult {
    let streams = Js::of(&app, &q)?.streams().await?;
    let buckets = streams
        .iter()
        .filter(|si| text(&si["config"], "name").starts_with(PREFIX));
    answer(buckets.map(describe).collect::<Vec<_>>())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Settings {
    bucket: String,
    description: String,
    history: i64,
    ttl: i64,
    max_value_size: i64,
    max_bytes: i64,
    storage: String,
    replicas: i64,
    compression: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Source {
    bucket: String,
    domain: String,
    external_api: String,
}

impl Source {
    /// The stream of another bucket. As a source, its keys are renamed to
    /// belong to this one.
    fn stream(&self, into: Option<&str>) -> Option<Value> {
        let bucket = self.bucket.trim().trim_start_matches(PREFIX);
        if bucket.is_empty() {
            return None;
        }
        let mut out = json!({ "name": stream_of(bucket) });
        let api = match (self.external_api.trim(), self.domain.trim()) {
            ("", "") => String::new(),
            ("", domain) => format!("$JS.{domain}.API"),
            (api, _) => api.into(),
        };
        let elsewhere = !api.is_empty();
        if elsewhere {
            set(&mut out, "external", json!({ "api": api, "deliver": "" }));
        }
        if let Some(into) = into.filter(|b| !elsewhere || *b != bucket) {
            let rename =
                json!([{ "src": format!("$KV.{bucket}.>"), "dest": format!("$KV.{into}.>") }]);
            set(&mut out, "subject_transforms", rename);
        }
        Some(out)
    }
}

/// Copies what the body sets onto the stream behind a bucket. Mirror, sources
/// and metadata are left alone when absent and removed when empty.
fn apply(
    cfg: &mut Value,
    bucket: &str,
    s: &Settings,
    raw: &Map<String, Value>,
) -> Result<(), String> {
    if !s.description.is_empty() || cfg["description"].is_string() {
        set(cfg, "description", s.description.as_str());
    }
    if (1..=64).contains(&s.history) {
        set(cfg, "max_msgs_per_subject", s.history);
    }
    if s.ttl >= 0 {
        set(cfg, "max_age", s.ttl);
        set(
            cfg,
            "duplicate_window",
            if s.ttl > 0 {
                s.ttl.min(DUPLICATES)
            } else {
                DUPLICATES
            },
        );
    }
    for (key, n) in [
        ("max_msg_size", s.max_value_size),
        ("max_bytes", s.max_bytes),
    ] {
        if n != 0 {
            set(cfg, key, n);
        }
    }
    if s.replicas > 0 {
        set(cfg, "num_replicas", s.replicas);
    }
    if let Some(on) = s.compression {
        set(cfg, "compression", if on { "s2" } else { "none" });
    }
    if let Some(v) = raw.get("mirror") {
        let mirror: Option<Source> =
            Deserialize::deserialize(v).map_err(|e| format!("mirror: {e}"))?;
        let mirror = mirror.and_then(|m| m.stream(None));
        // A mirror takes its subjects from the bucket it copies.
        if mirror.is_some() {
            set_or_remove(cfg, "subjects", None);
            set(cfg, "mirror_direct", true);
        }
        set_or_remove(cfg, "mirror", mirror);
    }
    if let Some(v) = raw.get("sources") {
        let list: Option<Vec<Source>> =
            Deserialize::deserialize(v).map_err(|e| format!("sources: {e}"))?;
        let list: Vec<_> = list
            .unwrap_or_default()
            .iter()
            .filter_map(|s| s.stream(Some(bucket)))
            .collect();
        set_or_remove(
            cfg,
            "sources",
            Some(list).filter(|l| !l.is_empty()).map(Value::from),
        );
    }
    if let Some(v) = raw.get("metadata") {
        merge_metadata(cfg, &object(v.clone()));
    }
    Ok(())
}

fn new_bucket(s: &Settings, raw: &Map<String, Value>) -> Result<Value, String> {
    let valid = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if !s.bucket.chars().all(valid) {
        return Err("invalid bucket name".into());
    }
    let mut cfg = json!({
        "name": stream_of(&s.bucket),
        "subjects": [format!("$KV.{}.>", s.bucket)],
        "retention": "limits",
        "storage": if s.storage == "memory" { "memory" } else { "file" },
        "discard": "new",
        "max_msgs_per_subject": 1,
        "max_msgs": -1,
        "max_bytes": -1,
        "max_msg_size": -1,
        "max_consumers": -1,
        "num_replicas": 1,
        "allow_rollup_hdrs": true,
        "allow_direct": true,
        "deny_delete": true,
    });
    apply(&mut cfg, &s.bucket, s, raw)?;
    Ok(cfg)
}

/// The settings, and the object they came from: there null is not absent.
fn settings(body: &[u8]) -> ApiResult<(Settings, Map<String, Value>)> {
    Ok((
        parse_body(body)?,
        serde_json::from_slice(body).map_err(bad_request)?,
    ))
}

pub async fn create(State(app): Shared, q: Params, body: Bytes) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let (s, raw) = settings(&body)?;
    if s.bucket.is_empty() {
        return Err(bad_request("bucket required"));
    }
    let cfg = new_bucket(&s, &raw).map_err(bad_request)?;
    js.stream("CREATE", &stream_of(&s.bucket), &cfg)
        .await
        .map_err(bad_gateway)?;
    answer(json!({ "success": true, "bucket": s.bucket }))
}

/// Storage stays what the bucket was made with.
pub async fn update(
    State(app): Shared,
    Path(bucket): Path<String>,
    q: Params,
    body: Bytes,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let (s, raw) = settings(&body)?;
    let name = stream_of(&bucket);
    let mut cfg = js.stream_info(&name).await.map_err(missing)?["config"].take();
    apply(&mut cfg, &bucket, &s, &raw).map_err(bad_request)?;
    js.stream("UPDATE", &name, &cfg)
        .await
        .map_err(bad_gateway)?;
    answer(describe(&js.stream_info(&name).await.map_err(bad_gateway)?))
}

pub async fn delete(State(app): Shared, Path(bucket): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    js.stream("DELETE", &stream_of(&bucket), &Value::Null)
        .await
        .map_err(bad_gateway)?;
    success()
}

pub async fn status(State(app): Shared, Path(bucket): Path<String>, q: Params) -> ApiResult {
    let si = Js::of(&app, &q)?
        .stream_info(&stream_of(&bucket))
        .await
        .map_err(missing)?;
    let d = describe(&si);
    answer(json!({
        "bucket": bucket, "values": d["values"], "history": d["history"], "ttl": d["ttl"], "bytes": d["bytes"],
    }))
}

pub async fn keys(State(app): Shared, Path(bucket): Path<String>, q: Params) -> ApiResult {
    let kv = open(&app, &q, &bucket).await?;
    let keys = kv.keys().await.map_err(bad_gateway)?;
    answer(keys.try_collect::<Vec<_>>().await.map_err(bad_gateway)?)
}

pub fn describe_entry(e: &Entry) -> Value {
    let (value, kind) = encode_payload(&e.value);
    let operation = match e.operation {
        Operation::Put => "put",
        Operation::Delete => "delete",
        Operation::Purge => "purge",
    };
    json!({
        "bucket": e.bucket,
        "key": e.key,
        "value": value,
        "payloadType": kind,
        "size": e.value.len(),
        "revision": e.revision,
        "created": e.created.format(&Rfc3339).unwrap_or_default(),
        "operation": operation,
    })
}

type Key = Path<(String, String)>;

pub async fn get(State(app): Shared, Path((bucket, key)): Key, q: Params) -> ApiResult {
    let kv = open(&app, &q, &bucket).await?;
    let entry = kv.entry(key.as_str()).await.map_err(not_found)?;
    let entry = entry.filter(|e| e.operation == Operation::Put);
    let mut out = describe_entry(&entry.ok_or_else(|| not_found("nats: key not found"))?);
    let mut history = Vec::new();
    if let Ok(mut entries) = kv.history(key.as_str()).await {
        while let Some(Ok(e)) = entries.next().await {
            history.push(describe_entry(&e));
        }
    }
    set(&mut out, "history", history);
    answer(out)
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Put {
    value: String,
    /// The revision the value was read at: the write only goes through if
    /// nobody wrote in between. Zero says the key must not exist yet.
    revision: Option<u64>,
}

pub async fn put(
    State(app): Shared,
    Path((bucket, key)): Key,
    q: Params,
    Body(b): Body<Put>,
) -> ApiResult {
    check_key(&key)?;
    let kv = open(&app, &q, &bucket).await?;
    let value = Bytes::from(b.value);
    let written = match b.revision {
        None => kv
            .put(key.as_str(), value)
            .await
            .map_err(|e| (false, e.to_string())),
        Some(0) => {
            let made = kv.create(key.as_str(), value).await;
            made.map_err(|e| (e.kind() == CreateErrorKind::AlreadyExists, e.to_string()))
        }
        Some(r) => {
            let made = kv.update(key.as_str(), value, r).await;
            made.map_err(|e| {
                (
                    e.kind() == UpdateErrorKind::WrongLastRevision,
                    e.to_string(),
                )
            })
        }
    };
    match written {
        Ok(revision) => answer(json!({ "success": true, "revision": revision })),
        Err((false, e)) => Err(bad_gateway(e)),
        // Lost the race: the reader wants the current revision, to look again.
        Err((true, _)) => {
            let mut out = json!({ "error": "the key changed since it was read" });
            if let Ok(Some(now)) = kv.entry(key.as_str()).await
                && now.operation == Operation::Put
            {
                let r = now.revision;
                out = json!({
                    "error": format!("the key changed since it was read; it is at revision {r} now"),
                    "revision": r,
                });
            }
            Ok((StatusCode::CONFLICT, axum::Json(out)).into_response())
        }
    }
}

pub async fn delete_key(State(app): Shared, Path((bucket, key)): Key, q: Params) -> ApiResult {
    open(&app, &q, &bucket)
        .await?
        .delete(key.as_str())
        .await
        .map_err(bad_gateway)?;
    success()
}

pub async fn purge_key(State(app): Shared, Path((bucket, key)): Key, q: Params) -> ApiResult {
    open(&app, &q, &bucket)
        .await?
        .purge(key.as_str())
        .await
        .map_err(bad_gateway)?;
    success()
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Bulk {
    #[serde(deserialize_with = "null_default")]
    keys: Vec<String>,
    purge: bool,
}

/// Every key named; what failed is named back instead of failing the call.
pub async fn delete_keys(
    State(app): Shared,
    Path(bucket): Path<String>,
    q: Params,
    Body(b): Body<Bulk>,
) -> ApiResult {
    let kv = open(&app, &q, &bucket).await?;
    if b.keys.is_empty() || b.keys.len() > MAX_BULK {
        return Err(bad_request("between 1 and 10000 keys"));
    }
    let mut failed = BTreeMap::new();
    let total = b.keys.len();
    for key in b.keys {
        if check_key(&key).is_err() {
            failed.insert(key, INVALID_KEY.into());
            continue;
        }
        let done = if b.purge {
            kv.purge(&key).await
        } else {
            kv.delete(&key).await
        };
        if let Err(e) = done {
            failed.insert(key, e.to_string());
        }
    }
    answer(json!({ "deleted": total - failed.len(), "failed": failed }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket(body: Value) -> Result<Value, String> {
        new_bucket(
            &serde_json::from_value(body.clone()).unwrap(),
            &object(body),
        )
    }

    #[test]
    fn a_new_bucket() {
        let cfg = bucket(json!({"bucket":"b","ttl":5,"history":3,"compression":true})).unwrap();
        assert_eq!(cfg["subjects"], json!(["$KV.b.>"]));
        assert_eq!(
            (&cfg["max_age"], &cfg["duplicate_window"]),
            (&json!(5), &json!(5))
        );
        assert_eq!(
            (&cfg["max_msgs_per_subject"], &cfg["compression"]),
            (&json!(3), &json!("s2"))
        );
        assert_eq!(
            bucket(json!({"bucket":"b"})).unwrap()["duplicate_window"],
            DUPLICATES
        );
        assert!(bucket(json!({"bucket":"a.b"})).is_err());
    }

    #[test]
    fn mirrors_and_sources() {
        let cfg = bucket(json!({"bucket":"b","mirror":{"bucket":"a","domain":"hub"}})).unwrap();
        assert_eq!(
            cfg["mirror"],
            json!({"name":"KV_a","external":{"api":"$JS.hub.API","deliver":""}})
        );
        assert_eq!(
            (&cfg["subjects"], &cfg["mirror_direct"]),
            (&Value::Null, &json!(true))
        );

        let mut cfg =
            bucket(json!({"bucket":"b","sources":[{"bucket":"KV_a"},{"bucket":" "}]})).unwrap();
        let want =
            json!([{"name":"KV_a","subject_transforms":[{"src":"$KV.a.>","dest":"$KV.b.>"}]}]);
        assert_eq!(cfg["sources"], want);
        apply(&mut cfg, "b", &Settings::default(), &Map::new()).unwrap();
        assert_eq!(cfg["sources"], want, "absent leaves them");
        apply(
            &mut cfg,
            "b",
            &Settings::default(),
            &object(json!({"sources":[]})),
        )
        .unwrap();
        assert_eq!(cfg["sources"], Value::Null);
    }
}
