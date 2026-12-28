//! Streams: their configuration, their messages, and what a stuck replica
//! group needs.

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::history::{MAX_POINTS, POINTS};
use super::jetstream::{
    Delivered, Js, JsError, Stored, millis, object, set, set_or_remove, text, without_nulls,
};
use super::series::{Aggregation, number_at};
use crate::http::{
    ApiError, ApiResult, Body, Params, bad_gateway, bad_request, json as answer, not_found, success,
};
use crate::message::encode_payload;
use crate::server::App;

/// More holes than this are counted, not listed.
const MAX_GAPS: u64 = 5000;
/// The widest a search backwards for matching messages goes.
const SCAN_CAP: usize = 50_000;

#[derive(Clone, Copy, PartialEq)]
enum Type {
    Int,
    Bool,
}

/// The plain settings: the name in our API, the one of the server, and what
/// kind of value it is.
const FIELDS: [(&str, &str, Type); 21] = [
    ("maxConsumers", "max_consumers", Type::Int),
    ("maxMsgs", "max_msgs", Type::Int),
    ("maxMsgsPerSubject", "max_msgs_per_subject", Type::Int),
    ("maxBytes", "max_bytes", Type::Int),
    ("maxAge", "max_age", Type::Int),
    ("maxMsgSize", "max_msg_size", Type::Int),
    ("replicas", "num_replicas", Type::Int),
    ("noAck", "no_ack", Type::Bool),
    ("duplicateWindow", "duplicate_window", Type::Int),
    ("denyDelete", "deny_delete", Type::Bool),
    ("denyPurge", "deny_purge", Type::Bool),
    ("allowRollup", "allow_rollup_hdrs", Type::Bool),
    ("allowDirect", "allow_direct", Type::Bool),
    (
        "discardNewPerSubject",
        "discard_new_per_subject",
        Type::Bool,
    ),
    ("allowMsgTtl", "allow_msg_ttl", Type::Bool),
    (
        "subjectDeleteMarkerTtl",
        "subject_delete_marker_ttl",
        Type::Int,
    ),
    ("allowMsgCounter", "allow_msg_counter", Type::Bool),
    ("allowAtomicPublish", "allow_atomic", Type::Bool),
    ("allowMsgSchedules", "allow_msg_schedules", Type::Bool),
    ("mirrorDirect", "mirror_direct", Type::Bool),
    ("firstSeq", "first_seq", Type::Int),
];

/// Settings that take one of a few words: our name, the server's, and the
/// words with how they are shown.
type Words = &'static [(&'static str, &'static str)];
const CHOICES: [(&str, &str, Words); 5] = [
    (
        "retention",
        "retention",
        &[
            ("limits", "Limits"),
            ("interest", "Interest"),
            ("workqueue", "WorkQueue"),
        ],
    ),
    (
        "storage",
        "storage",
        &[("file", "File"), ("memory", "Memory")],
    ),
    (
        "discard",
        "discard",
        &[("old", "DiscardOld"), ("new", "DiscardNew")],
    ),
    (
        "compression",
        "compression",
        &[("none", "none"), ("s2", "s2")],
    ),
    (
        "persistMode",
        "persist_mode",
        &[("default", "default"), ("async", "async")],
    ),
];

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Source {
    name: String,
    filter_subject: String,
    opt_start_seq: u64,
    /// Unix milliseconds.
    opt_start_time: i64,
    subject_transforms: Vec<Transform>,
    /// A stream in another account or domain, by its API prefix.
    external_api: String,
    external_deliver: String,
    domain: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Transform {
    src: String,
    dest: String,
    headers_only: bool,
}

/// Unix milliseconds as the server writes a time.
pub fn rfc3339(ms: i64) -> String {
    let t = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok();
    t.and_then(|t| t.format(&Rfc3339).ok()).unwrap_or_default()
}

/// A time of the server without the fraction.
pub fn whole_seconds(v: &Value) -> String {
    let s = v.as_str().unwrap_or("0001-01-01T00:00:00Z");
    let Some((head, tail)) = s.split_once('.') else {
        return s.into();
    };
    format!(
        "{head}{}",
        tail.trim_start_matches(|c: char| c.is_ascii_digit())
    )
}

/// A mirror or source as the server wants it; None without a name.
fn source(v: Value) -> Result<Option<Value>, String> {
    let s: Source = serde_json::from_value(v).map_err(|e| e.to_string())?;
    if s.name.trim().is_empty() {
        return Ok(None);
    }
    let external = match (s.external_api.as_str(), s.domain.as_str()) {
        ("", "") => Value::Null,
        (api, "") => json!({ "api": api, "deliver": s.external_deliver }),
        ("", domain) => json!({ "api": format!("$JS.{domain}.API"), "deliver": "" }),
        _ => return Err("a source names either a domain or an external API".into()),
    };
    let transforms: Vec<_> = s.subject_transforms.iter().map(transform).collect();
    Ok(Some(without_nulls(json!({
        "name": s.name.trim(),
        "filter_subject": Some(s.filter_subject.trim()).filter(|s| !s.is_empty()),
        "opt_start_seq": Some(s.opt_start_seq).filter(|n| *n > 0),
        "opt_start_time": Some(s.opt_start_time).filter(|t| *t > 0).map(rfc3339),
        "subject_transforms": Some(transforms).filter(|t| !t.is_empty()),
        "external": external,
    }))))
}

fn transform(t: &Transform) -> Value {
    json!({ "src": t.src.trim(), "dest": t.dest.trim() })
}

/// Entries the server keeps under _nats.* stay; the reader's are replaced.
pub fn merge_metadata(cfg: &mut Value, new: &Map<String, Value>) {
    let mut kept = object(cfg["metadata"].clone());
    kept.retain(|k, _| k.starts_with("_nats."));
    kept.extend(
        new.clone()
            .into_iter()
            .filter(|(k, _)| !k.starts_with("_nats.")),
    );
    set_or_remove(
        cfg,
        "metadata",
        Some(kept).filter(|m| !m.is_empty()).map(Value::Object),
    );
}

/// Copies what the body sets onto a configuration. Absent leaves the stream's
/// own; for the optional parts null, or an empty value, takes it away.
fn apply(cfg: &mut Value, body: &Map<String, Value>) -> Result<(), String> {
    let given = |k: &str| body.get(k).filter(|v| !v.is_null());
    for (ours, theirs, kind) in FIELDS {
        if let Some(v) = given(ours) {
            let ok = if kind == Type::Int {
                v.is_i64() || v.is_u64()
            } else {
                v.is_boolean()
            };
            if !ok {
                return Err(format!("{ours} has the wrong type"));
            }
            set(cfg, theirs, v.clone());
        }
    }
    for (ours, theirs, words) in CHOICES {
        let word = given(ours).and_then(Value::as_str);
        if let Some(w) = word.filter(|w| words.iter().any(|(k, _)| k == w)) {
            set(cfg, theirs, w);
        }
    }
    if let Some(d) = body.get("description").and_then(Value::as_str) {
        set(cfg, "description", d);
    } else if cfg["description"].is_string() {
        set(cfg, "description", "");
    }
    if let Some(s) = given("subjects") {
        let subjects: Vec<String> =
            Deserialize::deserialize(s).map_err(|e| format!("subjects: {e}"))?;
        set(cfg, "subjects", subjects);
    }
    let limits = [
        ("consumerInactiveThreshold", "inactive_threshold"),
        ("consumerMaxAckPending", "max_ack_pending"),
    ];
    for (ours, theirs) in limits {
        if let Some(v) = given(ours) {
            let n = v
                .as_i64()
                .ok_or_else(|| format!("{ours} has the wrong type"))?;
            let mut l = json!(object(cfg["consumer_limits"].clone()));
            set(&mut l, theirs, n);
            set(cfg, "consumer_limits", l);
        }
    }
    if given("sealed") == Some(&Value::Bool(true)) {
        set(cfg, "sealed", true);
    }

    if let Some(v) = body.get("mirror") {
        let mirror = if v.is_null() {
            None
        } else {
            source(v.clone())?
        };
        set_or_remove(cfg, "mirror", mirror);
    }
    if let Some(v) = body.get("sources") {
        let list = v.as_array().cloned().unwrap_or_default();
        let sources: Vec<_> = list.into_iter().map(source).collect::<Result<_, _>>()?;
        let sources: Vec<_> = sources.into_iter().flatten().collect();
        set_or_remove(
            cfg,
            "sources",
            Some(sources).filter(|s| !s.is_empty()).map(Value::from),
        );
    }
    let to = |k: &str| -> Result<Option<(Value, bool)>, String> {
        let t: Option<Transform> = body
            .get(k)
            .map(Deserialize::deserialize)
            .transpose()
            .map_err(|e| format!("{k}: {e}"))?
            .flatten();
        Ok(t.filter(|t| !t.dest.trim().is_empty())
            .map(|t| (transform(&t), t.headers_only)))
    };
    if body.contains_key("republish") {
        let v = to("republish")?.map(|(mut v, headers_only)| {
            set(&mut v, "headers_only", headers_only);
            v
        });
        set_or_remove(cfg, "republish", v);
    }
    if body.contains_key("subjectTransform") {
        set_or_remove(
            cfg,
            "subject_transform",
            to("subjectTransform")?.map(|t| t.0),
        );
    }
    if let Some(v) = body.get("placement") {
        let cluster = v["cluster"].as_str().unwrap_or("").trim();
        let tags = super::matching::patterns(&v["tags"]);
        let any = !cluster.is_empty() || !tags.is_empty();
        set_or_remove(
            cfg,
            "placement",
            any.then(|| json!({ "cluster": cluster, "tags": tags })),
        );
    }
    if let Some(v) = body.get("metadata") {
        merge_metadata(cfg, &object(v.clone()));
    }
    Ok(())
}

/// A stream the way the browser reads it.
pub fn describe(si: &Value) -> Value {
    let c = &si["config"];
    let mut out = json!({
        "name": c["name"],
        "description": text(c, "description"),
        "subjects": c["subjects"].as_array().cloned().unwrap_or_default(),
        "sealed": c["sealed"].as_bool().unwrap_or(false),
        "created": whole_seconds(&si["created"]),
        "state": {
            "messages": si["state"]["messages"],
            "bytes": si["state"]["bytes"],
            "firstSeq": si["state"]["first_seq"],
            "lastSeq": si["state"]["last_seq"],
            "firstTs": whole_seconds(&si["state"]["first_ts"]),
            "lastTs": whole_seconds(&si["state"]["last_ts"]),
            "numSubjects": si["state"]["num_subjects"].as_u64().unwrap_or(0),
            "numDeleted": si["state"]["num_deleted"].as_u64().unwrap_or(0),
            "consumerCount": si["state"]["consumer_count"],
        },
    });
    for (ours, theirs, kind) in FIELDS {
        let absent = if kind == Type::Int {
            json!(0)
        } else {
            json!(false)
        };
        set(
            &mut out,
            ours,
            Some(c[theirs].clone())
                .filter(|v| !v.is_null())
                .unwrap_or(absent),
        );
    }
    for (ours, theirs, words) in CHOICES {
        let word = c[theirs].as_str().unwrap_or(words[0].0);
        let shown = words
            .iter()
            .find(|(k, _)| *k == word)
            .map_or(word, |(_, shown)| shown);
        set(&mut out, ours, shown);
    }
    let r = &c["republish"];
    if r.is_object() {
        let headers_only = r["headers_only"].as_bool().unwrap_or(false);
        set(
            &mut out,
            "republish",
            json!({ "src": text(r, "src"), "dest": text(r, "dest"), "headersOnly": headers_only }),
        );
    }
    let t = &c["subject_transform"];
    if t.is_object() {
        set(
            &mut out,
            "subjectTransform",
            json!({ "src": text(t, "src"), "dest": text(t, "dest") }),
        );
    }
    let p = &c["placement"];
    if p.is_object() {
        set(
            &mut out,
            "placement",
            json!({ "cluster": text(p, "cluster"), "tags": p["tags"] }),
        );
    }
    if c["metadata"].as_object().is_some_and(|m| !m.is_empty()) {
        set(&mut out, "metadata", c["metadata"].clone());
    }
    let l = &c["consumer_limits"];
    let (idle, pending) = (
        l["inactive_threshold"].as_i64(),
        l["max_ack_pending"].as_i64(),
    );
    if idle.max(pending) > Some(0) {
        set(
            &mut out,
            "consumerLimits",
            json!({ "inactiveThreshold": idle.unwrap_or(0), "maxAckPending": pending.unwrap_or(0) }),
        );
    }
    if let Some(cl) = si["cluster"].as_object() {
        let list = si["cluster"]["replicas"].as_array().into_iter().flatten();
        let replica = |r: &Value| {
            json!({
                "name": r["name"], "current": r["current"].as_bool().unwrap_or(false),
                "offline": r["offline"].as_bool().unwrap_or(false), "lag": r["lag"].as_u64().unwrap_or(0),
            })
        };
        let replicas: Vec<_> = list.map(replica).collect();
        let part = |k: &str| cl.get(k).cloned().unwrap_or_else(|| "".into());
        set(
            &mut out,
            "cluster",
            json!({ "name": part("name"), "leader": part("leader"), "replicas": replicas }),
        );
    }
    if c["mirror"].is_object() {
        set(
            &mut out,
            "mirror",
            describe_source(&c["mirror"], &si["mirror"]),
        );
    }
    // The configuration names a source even before data flows; the info adds
    // lag and activity once it does.
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let (configured, running) = (list(&c["sources"]), list(&si["sources"]));
    if !configured.is_empty() || !running.is_empty() {
        let info = |name: &Value| {
            running
                .iter()
                .find(|r| r["name"] == *name)
                .cloned()
                .unwrap_or_default()
        };
        let extra = running
            .iter()
            .filter(|r| configured.iter().all(|c| c["name"] != r["name"]));
        let sources = configured
            .iter()
            .map(|s| describe_source(s, &info(&s["name"])))
            .chain(extra.map(|r| describe_source(&json!({ "name": r["name"] }), r)));
        set(&mut out, "sources", sources.collect::<Vec<_>>());
    }
    out
}

/// `active` is milliseconds since the last activity, -1 before any.
fn describe_source(cfg: &Value, info: &Value) -> Value {
    let filter = Some(&cfg["filter_subject"])
        .filter(|v| v.is_string())
        .unwrap_or(&info["filter_subject"]);
    let active = info["active"]
        .as_i64()
        .map(|n| if n < 0 { -1 } else { n / 1_000_000 });
    let external = &cfg["external"];
    without_nulls(json!({
        "name": cfg["name"],
        "filterSubject": filter.as_str().filter(|s| !s.is_empty()),
        "optStartSeq": cfg["opt_start_seq"].as_u64().filter(|n| *n > 0),
        "optStartTime": cfg["opt_start_time"].as_str().map(|_| millis(&cfg["opt_start_time"])),
        "subjectTransforms": cfg["subject_transforms"],
        "externalApi": external.is_object().then(|| text(external, "api")),
        "externalDeliver": external.is_object().then(|| text(external, "deliver")),
        "lag": info.is_object().then(|| info["lag"].as_u64().unwrap_or(0)),
        "active": active,
    }))
}

/// Fills in who mirrors or sources from each stream, which only a listing of
/// all of them shows.
fn add_sourced_by(streams: &mut [Value], all: &[Value]) {
    let mut users: HashMap<&str, Vec<Value>> = HashMap::new();
    for si in all {
        let c = &si["config"];
        if let Some(m) = c["mirror"]["name"].as_str() {
            users
                .entry(m)
                .or_default()
                .push(json!({ "name": c["name"], "kind": "mirror" }));
        }
        for s in c["sources"].as_array().into_iter().flatten() {
            if let Some(s) = s["name"].as_str() {
                users
                    .entry(s)
                    .or_default()
                    .push(json!({ "name": c["name"], "kind": "source" }));
            }
        }
    }
    for s in streams {
        if let Some(list) = s["name"].as_str().and_then(|n| users.get(n)) {
            let list = list.clone();
            set(s, "sourcedBy", list);
        }
    }
}

type Shared = State<Arc<App>>;

pub async fn list(State(app): Shared, q: Params) -> ApiResult {
    let all = Js::of(&app, &q)?.streams().await?;
    let mut out: Vec<_> = all.iter().map(describe).collect();
    add_sourced_by(&mut out, &all);
    answer(out)
}

/// A JSON object in which null and absent stay apart.
fn object_body(body: &[u8]) -> ApiResult<Map<String, Value>> {
    serde_json::from_slice(body).map_err(bad_request)
}

pub async fn create(State(app): Shared, q: Params, body: Bytes) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let body = object_body(&body)?;
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err(bad_request("name required"));
    }
    let mut cfg =
        json!({ "name": name, "retention": "limits", "storage": "file", "discard": "old" });
    apply(&mut cfg, &body).map_err(bad_request)?;
    let si = js.stream("CREATE", name, &cfg).await.map_err(bad_gateway)?;
    answer(describe(&si))
}

pub async fn get(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let mut out = [describe(&js.stream_info(&name).await.map_err(missing)?)];
    add_sourced_by(&mut out, &js.streams().await.unwrap_or_default());
    answer(&out[0])
}

/// A stream that cannot be read is reported as not there.
pub fn missing(e: JsError) -> ApiError {
    not_found(e)
}

pub async fn update(
    State(app): Shared,
    Path(name): Path<String>,
    q: Params,
    body: Bytes,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let mut cfg = js.stream_info(&name).await.map_err(missing)?["config"].take();
    apply(&mut cfg, &object_body(&body)?).map_err(bad_request)?;
    let si = js
        .stream("UPDATE", &name, &cfg)
        .await
        .map_err(bad_gateway)?;
    answer(describe(&si))
}

pub async fn delete(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    js.stream("DELETE", &name, &Value::Null)
        .await
        .map_err(bad_gateway)?;
    success()
}

pub async fn purge(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    js.stream_info(&name).await.map_err(missing)?;
    let body = match q.get("subject") {
        "" => json!({}),
        s => json!({ "filter": s }),
    };
    js.stream("PURGE", &name, &body)
        .await
        .map_err(bad_gateway)?;
    success()
}

pub fn describe_message(m: &Delivered) -> Value {
    let (payload, kind) = encode_payload(&m.data);
    without_nulls(json!({
        "seq": m.seq,
        "subject": m.subject,
        "payload": payload,
        "payloadType": kind,
        "timestamp": m.timestamp,
        "size": m.data.len(),
        "headers": Some(&m.headers).filter(|h| !h.is_empty()),
    }))
}

fn describe_stored(m: Stored) -> Value {
    describe_message(&Delivered {
        timestamp: millis(&m.time.into()),
        subject: m.subject,
        data: m.data.into(),
        headers: m.headers,
        reply: String::new(),
        seq: m.seq,
        consumer_seq: 0,
        deliveries: 0,
        pending: 0,
    })
}

/// Up to `max` messages from `start` to `end`, only on `subject` if given.
async fn read(
    js: &Js,
    name: &str,
    subject: &str,
    start: u64,
    end: u64,
    max: usize,
) -> Result<Vec<Value>, JsError> {
    let from = without_nulls(json!({
        "deliver_policy": "by_start_sequence",
        "opt_start_seq": start,
        "filter_subject": Some(subject).filter(|s| !s.is_empty()),
    }));
    let mut out = Vec::new();
    js.scan(name, from, max.min(500), |m| {
        if m.seq <= end {
            out.push(describe_message(&m));
        }
        m.seq < end && out.len() < max
    })
    .await?;
    Ok(out)
}

/// A page of messages: from startSeq on, or the newest one.
pub async fn messages(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let limit = q.limit("limit", 50, 200);
    let asked = q.num::<u64>("startSeq");
    let subject = q.get("subject").trim();
    let state = js.stream_info(&name).await.map_err(missing)?["state"].take();
    let num = |k: &str| state[k].as_u64().unwrap_or(0);
    let (total, first, last) = (num("messages"), num("first_seq"), num("last_seq"));
    let page = |messages: Vec<Value>, start: u64, end: u64| {
        let subject = Some(subject).filter(|s| !s.is_empty());
        answer(without_nulls(json!({
            "messages": messages, "total": total, "firstSeq": first, "lastSeq": last,
            "pageStart": start, "pageEnd": end, "subject": subject,
        })))
    };
    if total == 0 || last == 0 {
        return page(vec![], 0, 0);
    }
    if subject.is_empty() {
        let start = if asked == 0 {
            (last + 1).saturating_sub(limit as u64)
        } else {
            asked
        }
        .max(first)
        .max(1);
        let end = (start + limit as u64 - 1).min(last);
        let messages = match read(&js, &name, "", start, end, limit).await {
            Ok(m) => m,
            // Creating a consumer can be forbidden; single gets still work.
            Err(_) => {
                let mut out = Vec::new();
                for seq in start..=end {
                    if let Ok(m) = js.message(&name, json!({ "seq": seq })).await {
                        out.push(describe_stored(m));
                    }
                }
                out
            }
        };
        return page(messages, start, end);
    }

    let (messages, start) = if asked == 0 {
        // A consumer cannot run backwards: start a span before the end, and
        // widen it until there is a page.
        let mut span = limit as u64 * 20;
        let mut found = loop {
            let from = last.saturating_sub(span).max(first);
            let found = read(&js, &name, subject, from, last, SCAN_CAP)
                .await
                .map_err(bad_gateway)?;
            if found.len() >= limit || from == first {
                break found;
            }
            span *= 20;
        };
        let messages = found.split_off(found.len().saturating_sub(limit));
        let start = messages
            .first()
            .and_then(|m| m["seq"].as_u64())
            .unwrap_or(0);
        (messages, start)
    } else {
        let start = asked.max(first);
        let found = read(&js, &name, subject, start, last, limit).await;
        (found.map_err(bad_gateway)?, start)
    };
    // A page shorter than asked for ran to the end of the stream.
    let end = match messages.last() {
        None => return page(vec![], 0, 0),
        Some(m) if messages.len() >= limit => m["seq"].as_u64().unwrap_or(last),
        Some(_) => last,
    };
    page(messages, start, end)
}

pub async fn delete_message(
    State(app): Shared,
    Path((name, seq)): Path<(String, String)>,
    q: Params,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let seq = seq.parse::<u64>().ok().filter(|s| *s > 0);
    let seq = seq.ok_or_else(|| bad_request("invalid sequence"))?;
    js.stream_info(&name).await.map_err(missing)?;
    let body = json!({ "seq": seq, "no_erase": true });
    js.stream("MSG.DELETE", &name, &body)
        .await
        .map_err(bad_gateway)?;
    success()
}

/// The newest message on a subject, wildcards included.
pub async fn last_message(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let subject = q.get("subject").trim();
    if subject.is_empty() {
        return Err(bad_request("subject required"));
    }
    js.stream_info(&name).await.map_err(missing)?;
    let found = js.message(&name, json!({ "last_by_subj": subject })).await;
    let msg = found.map_err(|e| match e.is_not_found() {
        true => not_found(format!("no message on {subject}")),
        false => bad_gateway(e),
    })?;
    answer(describe_stored(msg))
}

/// A numeric field over the last messages of a stream, for a chart.
pub async fn series(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let (field, subject) = (q.get("field"), q.get("subject"));
    if field.is_empty() {
        return Err(bad_request("field is required"));
    }
    let agg = Aggregation::param(&q)?;
    let back = q.limit("last", 2000, 50_000) as u64;
    let state = js.stream_info(&name).await.map_err(missing)?["state"].take();
    let (first, end) = (
        state["first_seq"].as_u64(),
        state["last_seq"].as_u64().unwrap_or(0),
    );
    let mut start = first.unwrap_or(0);
    let (mut samples, mut scanned) = (Vec::new(), 0);
    if state["messages"] == 0 || end == 0 {
        start = 0;
    } else {
        start = (end + 1).saturating_sub(back).max(start);
        let from = json!({ "deliver_policy": "by_start_sequence", "opt_start_seq": start });
        let read = js.scan(&name, from, 1000, |m| {
            if m.seq <= end {
                scanned += 1;
                if (subject.is_empty() || m.subject == subject)
                    && let Some(v) = number_at(&m.data, field)
                {
                    samples.push((m.timestamp as f64, v));
                }
            }
            m.seq < end
        });
        read.await.map_err(bad_gateway)?;
    }
    let points = agg.reduce(&samples, q.limit("points", POINTS, MAX_POINTS));
    let subject = Some(subject).filter(|s| !s.is_empty());
    answer(without_nulls(json!({
        "stream": name, "field": field, "subject": subject, "points": points, "agg": agg,
        "samples": samples.len(), "scanned": scanned, "fromSeq": start, "toSeq": if start == 0 { 0 } else { end },
    })))
}

/// The first sequence at or after a time, or one past the end.
pub async fn seq_at_time(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let ms: i64 = q
        .get("time")
        .parse()
        .map_err(|_| bad_request("time (unix ms) is required"))?;
    let state = js.stream_info(&name).await.map_err(missing)?["state"].take();
    let mut seq = state["last_seq"].as_u64().unwrap_or(0) + 1;
    let mut timestamp = 0;
    let from = json!({ "deliver_policy": "by_start_time", "opt_start_time": rfc3339(ms) });
    let read = js.scan(&name, from, 1, |m| {
        (seq, timestamp) = (m.seq, m.timestamp);
        false
    });
    read.await.map_err(bad_gateway)?;
    answer(json!({
        "seq": seq, "timestamp": timestamp, "firstSeq": state["first_seq"], "lastSeq": state["last_seq"],
    }))
}

/// Where sequences are missing: "my consumer skipped a message" and "the
/// stream never had it" look the same from the outside.
pub async fn gaps(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let state = js.stream_info(&name).await.map_err(missing)?["state"].take();
    let missing = state["num_deleted"].as_u64().unwrap_or(0);
    let mut out = json!({
        "stream": name, "firstSeq": state["first_seq"], "lastSeq": state["last_seq"],
        "messages": state["messages"], "missing": missing, "ranges": [], "listed": false,
    });
    // The list is one number per hole, so it is only asked for when short.
    if (1..=MAX_GAPS).contains(&missing)
        && let Ok(si) = js
            .stream("INFO", &name, &json!({ "deleted_details": true }))
            .await
    {
        let deleted = si["state"]["deleted"].as_array().into_iter().flatten();
        out["ranges"] = gap_ranges(deleted.filter_map(Value::as_u64).collect()).into();
        out["listed"] = true.into();
    }
    answer(out)
}

/// Single sequences as the runs a reader can take in.
fn gap_ranges(mut seqs: Vec<u64>) -> Vec<Value> {
    seqs.sort_unstable();
    seqs.dedup();
    let runs = seqs.chunk_by(|a, b| a + 1 == *b);
    runs.map(|r| json!({ "from": r[0], "to": r[r.len() - 1] }))
        .collect()
}

/// The configuration as the server has it: `nats stream add --config` reads
/// exactly this.
pub async fn config(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let si = Js::of(&app, &q)?
        .stream_info(&name)
        .await
        .map_err(missing)?;
    answer(&si["config"])
}

/// Closes a stream for good: no more messages, and none lost.
pub async fn seal(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    answer(describe(&seal_stream(&js, &name).await?))
}

pub async fn seal_stream(js: &Js, name: &str) -> ApiResult<Value> {
    let mut cfg = js.stream_info(name).await.map_err(missing)?["config"].take();
    set(&mut cfg, "sealed", true);
    js.stream("UPDATE", name, &cfg).await.map_err(bad_gateway)
}

/// Hands the leadership of a stream to another peer.
pub async fn step_down(State(app): Shared, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    js.stream("LEADER.STEPDOWN", &name, &Value::Null)
        .await
        .map_err(bad_gateway)?;
    success()
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Peer {
    peer: String,
}

/// Takes a server out of a stream's group; a replica is placed elsewhere.
pub async fn remove_peer(
    State(app): Shared,
    Path(name): Path<String>,
    q: Params,
    Body(b): Body<Peer>,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    if b.peer.trim().is_empty() {
        return Err(bad_request("peer required"));
    }
    let body = json!({ "peer": b.peer.trim() });
    js.stream("PEER.REMOVE", &name, &body)
        .await
        .map_err(bad_gateway)?;
    success()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applied(mut cfg: Value, body: Value) -> Value {
        apply(&mut cfg, &object(body)).unwrap();
        cfg
    }

    #[test]
    fn absent_leaves_and_null_removes() {
        let cfg = json!({
            "name":"S","max_age":5,"future_field":{"x":1},"mirror":{"name":"M"},
            "placement":{"cluster":"c"},"metadata":{"_nats.ver":"2","mine":"1"}
        });
        assert_eq!(applied(cfg.clone(), json!({})), cfg);
        let out = applied(
            cfg,
            json!({"mirror":null,"placement":{},"metadata":{"b":"2","_nats.ver":"x"},"maxAge":9}),
        );
        assert_eq!(
            out,
            json!({"name":"S","max_age":9,"future_field":{"x":1},"metadata":{"_nats.ver":"2","b":"2"}})
        );
    }

    #[test]
    fn sources_and_transforms() {
        let out = applied(
            json!({}),
            json!({
                "sources":[{"name":" A ","domain":"leaf","optStartTime":1000},{"name":""}],
                "republish":{"src":"a.>","dest":"b.>","headersOnly":true},
                "subjectTransform":{"dest":" "},
                "consumerMaxAckPending":7,
            }),
        );
        assert_eq!(
            out,
            json!({
                "sources":[{"name":"A","opt_start_time":"1970-01-01T00:00:01Z","external":{"api":"$JS.leaf.API","deliver":""}}],
                "republish":{"src":"a.>","dest":"b.>","headers_only":true},
                "consumer_limits":{"max_ack_pending":7},
            })
        );
        let both = object(json!({"mirror":{"name":"A","domain":"d","externalApi":"$JS.x.API"}}));
        assert!(apply(&mut json!({}), &both).is_err());
        assert!(apply(&mut json!({}), &object(json!({"maxMsgs":"5"}))).is_err());
    }

    #[test]
    fn descriptions() {
        let si = json!({
            "created":"2026-01-02T03:04:05.678Z",
            "config":{"name":"S","retention":"workqueue","storage":"memory","discard":"new","num_replicas":3,
                "sources":[{"name":"A"}]},
            "state":{"messages":1,"bytes":2,"first_seq":1,"last_seq":1,"first_ts":"2026-01-02T03:04:05Z","consumer_count":0},
            "sources":[{"name":"A","lag":4,"active":2_000_000},{"name":"B","lag":0,"active":-1}],
        });
        let out = describe(&si);
        assert_eq!(out["created"], "2026-01-02T03:04:05Z");
        assert_eq!(
            [&out["retention"], &out["storage"], &out["discard"]],
            ["WorkQueue", "Memory", "DiscardNew"]
        );
        assert_eq!(
            (&out["replicas"], &out["maxAge"], &out["noAck"]),
            (&json!(3), &json!(0), &json!(false))
        );
        assert_eq!(
            out["sources"],
            json!([{"name":"A","lag":4,"active":2},{"name":"B","lag":0,"active":-1}])
        );
        let mut list = [json!({"name":"A"})];
        add_sourced_by(&mut list, &[si]);
        assert_eq!(list[0]["sourcedBy"], json!([{"name":"S","kind":"source"}]));
    }

    #[test]
    fn holes_become_runs() {
        assert_eq!(
            gap_ranges(vec![9, 3, 4, 5, 5]),
            [json!({"from":3,"to":5}), json!({"from":9,"to":9})]
        );
        assert!(gap_ranges(vec![]).is_empty());
    }
}
