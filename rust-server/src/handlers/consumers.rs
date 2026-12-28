//! Consumers: their configuration, pausing them, and taking messages from
//! one the way its client would.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::jetstream::{Js, millis, set, set_or_remove, text};
use super::matching::filters;
use super::streams::{describe_message, merge_metadata, missing, rfc3339, whole_seconds};
use crate::http::{ApiResult, Body, Params, bad_gateway, bad_request, json as answer, success};
use crate::message::now_ms;
use crate::server::App;

const MAX_BATCH: i64 = 100;
const MAX_WAIT_MS: i64 = 10_000;

const DELIVER: [&str; 6] = [
    "all",
    "last",
    "new",
    "last_per_subject",
    "by_start_sequence",
    "by_start_time",
];

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    name: String,
    durable_name: String,
    description: Option<String>,
    deliver_policy: String,
    opt_start_seq: u64,
    /// Unix milliseconds.
    opt_start_time: i64,
    ack_policy: String,
    replay_policy: String,
    /// Times are nanoseconds.
    ack_wait: Option<i64>,
    max_deliver: Option<i64>,
    max_ack_pending: Option<i64>,
    filter_subject: Option<String>,
    filter_subjects: Option<Vec<String>>,
    backoff: Option<Vec<i64>>,
    inactive_threshold: Option<i64>,
    max_waiting: i64,
    headers_only: Option<bool>,
    max_request_batch: Option<i64>,
    rate_limit: Option<u64>,
    replicas: i64,
    memory_storage: bool,
    metadata: Option<Map<String, Value>>,
    /// Makes it a push consumer; the group shares it.
    deliver_subject: Option<String>,
    deliver_group: Option<String>,
}

impl Settings {
    /// Copies what may also be changed later onto a configuration.
    fn apply(&self, cfg: &mut Value) {
        let numbers = [
            ("ack_wait", self.ack_wait.filter(|n| *n > 0)),
            ("max_deliver", self.max_deliver),
            ("max_ack_pending", self.max_ack_pending),
            ("inactive_threshold", self.inactive_threshold),
            ("max_batch", self.max_request_batch),
        ];
        for (k, v) in numbers {
            if let Some(n) = v {
                set(cfg, k, n);
            }
        }
        if let Some(n) = self.rate_limit {
            set_or_remove(cfg, "rate_limit_bps", (n > 0).then(|| n.into()));
        }
        if let Some(b) = self.headers_only {
            set(cfg, "headers_only", b);
        }
        let texts = [
            ("description", &self.description),
            ("deliver_subject", &self.deliver_subject),
            ("deliver_group", &self.deliver_group),
        ];
        for (k, v) in texts {
            if let Some(s) = v {
                let s = s.trim();
                set_or_remove(cfg, k, (!s.is_empty()).then(|| s.into()));
            }
        }
        if self.filter_subject.is_some() || self.filter_subjects.is_some() {
            let all = self
                .filter_subject
                .iter()
                .chain(self.filter_subjects.iter().flatten());
            let all: Vec<_> = all.map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            // The server wants one in its own field, several as a list.
            let (one, many) = match all[..] {
                [] => (None, None),
                [one] => (Some(one.into()), None),
                _ => (None, Some(json!(all))),
            };
            set_or_remove(cfg, "filter_subject", one);
            set_or_remove(cfg, "filter_subjects", many);
        }
        if let Some(b) = &self.backoff {
            let steps: Vec<_> = b.iter().filter(|n| **n > 0).collect();
            set_or_remove(cfg, "backoff", (!steps.is_empty()).then(|| json!(steps)));
        }
        if let Some(m) = &self.metadata {
            merge_metadata(cfg, m);
        }
    }

    /// The configuration of a new consumer. 0 leaves a limit to the server.
    fn create(&self, name: &str) -> Value {
        let ack = match self.ack_policy.as_str() {
            p @ ("none" | "all") => p,
            _ => "explicit",
        };
        let deliver = DELIVER
            .iter()
            .find(|p| **p == self.deliver_policy)
            .unwrap_or(&"all");
        let replay = if self.replay_policy == "original" {
            "original"
        } else {
            "instant"
        };
        let durable = if self.durable_name.is_empty() {
            name
        } else {
            &self.durable_name
        };
        let mut cfg = json!({
            "name": name,
            "durable_name": durable,
            "ack_policy": ack,
            "deliver_policy": deliver,
            "replay_policy": replay,
            "num_replicas": self.replicas,
        });
        self.apply(&mut cfg);
        for k in [
            "max_deliver",
            "max_ack_pending",
            "inactive_threshold",
            "max_batch",
        ] {
            if cfg[k].as_i64().is_some_and(|n| n <= 0) {
                set_or_remove(&mut cfg, k, None);
            }
        }
        if *deliver == "by_start_sequence" {
            set(&mut cfg, "opt_start_seq", self.opt_start_seq);
        }
        if *deliver == "by_start_time" && self.opt_start_time > 0 {
            set(&mut cfg, "opt_start_time", rfc3339(self.opt_start_time));
        }
        if self.max_waiting > 0 {
            set(&mut cfg, "max_waiting", self.max_waiting);
        }
        if self.memory_storage {
            set(&mut cfg, "mem_storage", true);
        }
        cfg
    }
}

/// The policy as Go's client library names it, which the browser knows.
fn ack_name(cfg: &Value) -> &str {
    match cfg["ack_policy"].as_str().unwrap_or("none") {
        "none" => "AckNone",
        "all" => "AckAll",
        "explicit" => "AckExplicit",
        "flow_control" => "AckFlowControl",
        other => other,
    }
}

fn describe(ci: &Value) -> Value {
    let c = &ci["config"];
    let num = |k: &str| c[k].as_i64().unwrap_or(0);
    let flag = |k: &str| c[k].as_bool().unwrap_or(false);
    let mut config = json!({
        "name": c["name"].as_str().unwrap_or_else(|| ci["name"].as_str().unwrap_or("")),
        "durableName": text(c, "durable_name"),
        "description": text(c, "description"),
        "deliverPolicy": c["deliver_policy"],
        "ackPolicy": ack_name(c),
        "ackWait": num("ack_wait"),
        "maxDeliver": num("max_deliver"),
        "replayPolicy": c["replay_policy"],
        "maxAckPending": num("max_ack_pending"),
        "deliverSubject": text(c, "deliver_subject"),
        "deliverGroup": text(c, "deliver_group"),
        "optStartSeq": num("opt_start_seq"),
        "inactiveThreshold": num("inactive_threshold"),
        "maxWaiting": num("max_waiting"),
        "headersOnly": flag("headers_only"),
        "maxRequestBatch": num("max_batch"),
        "rateLimit": num("rate_limit_bps"),
        "replicas": num("num_replicas"),
        "memoryStorage": flag("mem_storage"),
    });
    if c["opt_start_time"].is_string() {
        set(&mut config, "optStartTime", millis(&c["opt_start_time"]));
    }
    if c["backoff"].as_array().is_some_and(|b| !b.is_empty()) {
        set(&mut config, "backoff", c["backoff"].clone());
    }
    if c["metadata"].as_object().is_some_and(|m| !m.is_empty()) {
        set(&mut config, "metadata", c["metadata"].clone());
    }
    match &mut filters(c)[..] {
        [] => {}
        [one] => set(&mut config, "filterSubject", std::mem::take(one)),
        many => set(&mut config, "filterSubjects", many.to_vec()),
    }
    let seqs =
        |v: &Value| json!({ "consumerSeq": v["consumer_seq"], "streamSeq": v["stream_seq"] });
    json!({
        "name": ci["name"],
        "streamName": ci["stream_name"],
        "description": text(c, "description"),
        "created": whole_seconds(&ci["created"]),
        "config": config,
        "delivered": seqs(&ci["delivered"]),
        "ackFloor": seqs(&ci["ack_floor"]),
        "numAckPending": ci["num_ack_pending"],
        "numRedelivered": ci["num_redelivered"],
        "numWaiting": ci["num_waiting"],
        "numPending": ci["num_pending"],
        "push": c["deliver_subject"].is_string(),
        "paused": ci["paused"].as_bool().unwrap_or(false),
        "pauseRemaining": remaining(ci),
    })
}

fn remaining(v: &Value) -> i64 {
    v["pause_remaining"].as_i64().unwrap_or(0) / 1_000_000
}

type Shared = State<Arc<App>>;
type Names = Path<(String, String)>;

pub async fn list(State(app): Shared, Path(stream): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    js.stream_info(&stream).await.map_err(missing)?;
    let all = js.consumers(&stream).await.map_err(bad_gateway)?;
    answer(all.iter().map(describe).collect::<Vec<_>>())
}

pub async fn get(State(app): Shared, Path((stream, name)): Names, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let ci = js
        .consumer("INFO", &stream, &name, &Value::Null)
        .await
        .map_err(missing)?;
    answer(describe(&ci))
}

pub async fn create(
    State(app): Shared,
    Path(stream): Path<String>,
    q: Params,
    Body(b): Body<Settings>,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let name = if b.name.is_empty() {
        &b.durable_name
    } else {
        &b.name
    };
    if name.is_empty() {
        return Err(bad_request("name required"));
    }
    let made = js.put_consumer(&stream, name, &b.create(name), "").await;
    answer(describe(&made.map_err(bad_gateway)?))
}

/// Changes what JetStream allows to change; the policies are fixed.
pub async fn update(
    State(app): Shared,
    Path((stream, name)): Names,
    q: Params,
    Body(b): Body<Settings>,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let mut ci = js
        .consumer("INFO", &stream, &name, &Value::Null)
        .await
        .map_err(missing)?;
    let mut cfg = ci["config"].take();
    if !b.deliver_policy.is_empty() && cfg["deliver_policy"] != *b.deliver_policy {
        return Err(bad_request(
            "the deliver policy cannot be changed on an existing consumer",
        ));
    }
    if !b.ack_policy.is_empty() && ack_name(&cfg) != b.ack_policy {
        return Err(bad_request(
            "the ack policy cannot be changed on an existing consumer",
        ));
    }
    b.apply(&mut cfg);
    let made = js.put_consumer(&stream, &name, &cfg, "update").await;
    answer(describe(&made.map_err(bad_gateway)?))
}

pub async fn delete(State(app): Shared, Path((stream, name)): Names, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    js.stream_info(&stream).await.map_err(missing)?;
    js.consumer("DELETE", &stream, &name, &Value::Null)
        .await
        .map_err(bad_gateway)?;
    success()
}

pub async fn step_down(State(app): Shared, Path((stream, name)): Names, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let done = js
        .consumer("LEADER.STEPDOWN", &stream, &name, &Value::Null)
        .await;
    done.map_err(bad_gateway)?;
    success()
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Pause {
    seconds: i64,
    until: String,
}

/// Stops deliveries until a deadline; the consumer resumes by itself.
pub async fn pause(
    State(app): Shared,
    Path((stream, name)): Names,
    q: Params,
    Body(b): Body<Pause>,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let until = if !b.until.is_empty() {
        let t = OffsetDateTime::parse(&b.until, &Rfc3339);
        let t = t.map_err(|_| bad_request("until must be an RFC 3339 time"))?;
        (t.unix_timestamp_nanos() / 1_000_000) as i64
    } else if b.seconds > 0 {
        now_ms().saturating_add(b.seconds.saturating_mul(1000))
    } else {
        return Err(bad_request("seconds or until is required"));
    };
    if until <= now_ms() {
        return Err(bad_request("the pause deadline is in the past"));
    }
    let body = json!({ "pause_until": rfc3339(until) });
    let done = js
        .consumer("PAUSE", &stream, &name, &body)
        .await
        .map_err(bad_gateway)?;
    answer(json!({
        "paused": done["paused"].as_bool().unwrap_or(false),
        "pauseUntil": whole_seconds(&done["pause_until"]),
        "pauseRemaining": remaining(&done),
    }))
}

pub async fn resume(State(app): Shared, Path((stream, name)): Names, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let done = js
        .consumer("PAUSE", &stream, &name, &json!({}))
        .await
        .map_err(bad_gateway)?;
    answer(json!({ "paused": done["paused"].as_bool().unwrap_or(false) }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Next {
    batch: i64,
    wait_ms: i64,
}

/// The next messages as a client would get them, not acknowledged: each
/// carries its ack subject for [`ack`], and comes back after the ack wait.
pub async fn next(
    State(app): Shared,
    Path((stream, name)): Names,
    q: Params,
    body: Bytes,
) -> ApiResult {
    let js = Js::of(&app, &q)?;
    // The body is optional.
    let b: Next = serde_json::from_slice(&body).unwrap_or_default();
    let ci = js
        .consumer("INFO", &stream, &name, &Value::Null)
        .await
        .map_err(missing)?;
    if ci["config"]["deliver_subject"].is_string() {
        return Err(bad_request(
            "a push consumer delivers by itself; only a pull consumer can be asked for its next messages",
        ));
    }
    let wait = (b.wait_ms > 0).then(|| Duration::from_millis(b.wait_ms.min(MAX_WAIT_MS) as u64));
    let batch = b.batch.clamp(1, MAX_BATCH) as usize;
    let got = js
        .next(&stream, &name, batch, wait)
        .await
        .map_err(bad_gateway)?;
    let describe = |m| {
        let mut out = describe_message(m);
        set(&mut out, "reply", m.reply.as_str());
        set(&mut out, "deliveries", m.deliveries);
        set(&mut out, "consumerSeq", m.consumer_seq);
        set(&mut out, "pending", m.pending);
        out
    };
    answer(json!({ "messages": got.iter().map(describe).collect::<Vec<_>>() }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Ack {
    reply: String,
    action: String,
    delay_ms: i64,
}

/// What a client would say about a message it was handed.
pub async fn ack(State(app): Shared, q: Params, Body(b): Body<Ack>) -> ApiResult {
    let client = app.store.client(q.conn()).map_err(bad_request)?;
    // This is not a general publish.
    if !b.reply.starts_with("$JS.")
        || !b.reply.contains(".ACK.") && !b.reply.starts_with("$JS.ACK.")
    {
        return Err(bad_request("reply is not an ack subject"));
    }
    let payload = match b.action.as_str() {
        "" | "ack" => "+ACK".into(),
        "nak" if b.delay_ms > 0 => format!(
            r#"-NAK {{"delay": {}}}"#,
            b.delay_ms.saturating_mul(1_000_000)
        ),
        "nak" => "-NAK".into(),
        "term" => "+TERM".into(),
        "progress" => "+WPI".into(),
        _ => return Err(bad_request("action must be ack, nak, term or progress")),
    };
    client
        .publish(b.reply, payload.into())
        .await
        .map_err(bad_gateway)?;
    super::publish::flush(&client).await.map_err(bad_gateway)?;
    success()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(v: Value) -> Settings {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_new_consumer() {
        let cfg = settings(json!({
            "deliverPolicy":"by_start_sequence","optStartSeq":5,"ackPolicy":"weird","maxDeliver":0,
            "filterSubjects":[" a.> "],"backoff":[0,5]
        }))
        .create("c");
        assert_eq!(
            cfg,
            json!({
                "name":"c","durable_name":"c","ack_policy":"explicit","deliver_policy":"by_start_sequence",
                "opt_start_seq":5,"replay_policy":"instant","num_replicas":0,"filter_subject":"a.>","backoff":[5]
            })
        );
    }

    #[test]
    fn a_change_keeps_the_rest() {
        let mut cfg =
            json!({"name":"c","filter_subject":"a","ack_wait":5,"unknown":1,"description":"x"});
        settings(json!({"filterSubjects":["a","b"],"ackWait":0,"description":""})).apply(&mut cfg);
        assert_eq!(
            cfg,
            json!({"name":"c","filter_subjects":["a","b"],"ack_wait":5,"unknown":1})
        );
        settings(json!({"filterSubject":""})).apply(&mut cfg);
        assert_eq!(cfg, json!({"name":"c","ack_wait":5,"unknown":1}));
    }
}
