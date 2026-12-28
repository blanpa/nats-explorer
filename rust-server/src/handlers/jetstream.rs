//! The JetStream API as plain requests. Configurations stay JSON, so a field
//! this version does not know survives being read, changed and written.

use std::fmt;
use std::time::Duration;

use async_nats::Client;
use async_nats::client::RequestErrorKind;
use async_nats::jetstream;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::http::{ApiError, ApiResult, Params, bad_gateway, bad_request, not_found};
use crate::server::App;

pub const TIMEOUT: Duration = Duration::from_secs(10);
const SECOND: f64 = 1e9;

#[derive(Debug, Clone, PartialEq)]
pub enum JsError {
    /// The server's own answer.
    Api {
        code: u64,
        err_code: u64,
        description: String,
    },
    Other(String),
}

impl fmt::Display for JsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsError::Api {
                code,
                err_code,
                description,
            } => write!(
                f,
                "nats: API error: code={code} err_code={err_code} description={description}"
            ),
            JsError::Other(e) => f.write_str(e),
        }
    }
}

impl JsError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, JsError::Api { code: 404, .. })
    }

    /// The failure in the server's answer, if it is one.
    pub fn of(answer: &Value) -> Result<(), JsError> {
        match answer.get("error") {
            None | Some(Value::Null) => Ok(()),
            Some(e) => Err(JsError::Api {
                code: e["code"].as_u64().unwrap_or_default(),
                err_code: e["err_code"].as_u64().unwrap_or_default(),
                description: e["description"].as_str().unwrap_or_default().into(),
            }),
        }
    }
}

/// A missing stream, consumer or message is a 404, the rest a bad gateway.
impl From<JsError> for ApiError {
    fn from(e: JsError) -> Self {
        if e.is_not_found() {
            not_found(e)
        } else {
            bad_gateway(e)
        }
    }
}

pub type JsResult<T = Value> = Result<T, JsError>;

pub fn request_error(e: &async_nats::client::RequestError) -> String {
    match e.kind() {
        RequestErrorKind::TimedOut => "nats: timeout".into(),
        RequestErrorKind::NoResponders => "nats: no responders available for request".into(),
        _ => format!("nats: {e}"),
    }
}

#[derive(Clone)]
pub struct Js {
    pub client: Client,
    prefix: String,
}

impl Js {
    /// JetStream of the connection a request names. `domain` overrides the
    /// configured one, so a hub connection can browse every leaf.
    pub fn of(app: &App, q: &Params) -> ApiResult<Js> {
        Js::open(app, q.conn(), q.get("domain")).map_err(bad_request)
    }

    pub fn open(app: &App, conn: &str, domain: &str) -> Result<Js, String> {
        let client = app.store.client(conn)?;
        let cfg = app.store.get(conn).ok_or("connection not found")?.config();
        let prefix = match (
            domain.trim(),
            cfg.js_api_prefix.as_str(),
            cfg.js_domain.as_str(),
        ) {
            ("", "", "") => "$JS.API".into(),
            ("", "", d) | (d, _, _) if !d.is_empty() => format!("$JS.{d}.API"),
            (_, prefix, _) => prefix.trim_end_matches('.').into(),
        };
        Ok(Js { client, prefix })
    }

    pub fn subject(&self, api: &str) -> String {
        format!("{}.{api}", self.prefix)
    }

    /// The library's own view, for KV, object stores and consuming.
    pub fn context(&self) -> jetstream::Context {
        let mut cx = jetstream::with_prefix(self.client.clone(), &self.prefix);
        cx.set_timeout(TIMEOUT);
        cx
    }

    pub async fn raw(
        &self,
        api: &str,
        body: Bytes,
        timeout: Duration,
    ) -> JsResult<async_nats::Message> {
        let req = async_nats::Request::new()
            .payload(body)
            .timeout(Some(timeout));
        let sent = self.client.send_request(self.subject(api), req).await;
        sent.map_err(|e| match e.kind() {
            RequestErrorKind::NoResponders => JsError::Api {
                code: 503,
                err_code: 10076,
                description: "jetstream not enabled".into(),
            },
            _ => JsError::Other(request_error(&e)),
        })
    }

    pub async fn call(&self, api: &str, body: &Value) -> JsResult {
        let body = if body.is_null() {
            Bytes::new()
        } else {
            body.to_string().into()
        };
        let msg = self.raw(api, body, TIMEOUT).await?;
        let answer =
            serde_json::from_slice(&msg.payload).map_err(|e| JsError::Other(e.to_string()))?;
        JsError::of(&answer)?;
        Ok(answer)
    }

    /// Every page of a listing.
    async fn pages(&self, api: &str, key: &str, mut body: Value) -> JsResult<Vec<Value>> {
        let mut out = Vec::new();
        loop {
            body["offset"] = out.len().into();
            let mut page = self.call(api, &body).await?;
            let total = page["total"].as_u64().unwrap_or_default() as usize;
            let Value::Array(items) = page[key].take() else {
                return Ok(out);
            };
            let done = items.is_empty();
            out.extend(items);
            if done || out.len() >= total {
                return Ok(out);
            }
        }
    }

    pub async fn account(&self) -> JsResult {
        self.call("INFO", &Value::Null).await
    }

    pub async fn streams(&self) -> JsResult<Vec<Value>> {
        self.pages("STREAM.LIST", "streams", json!({})).await
    }

    pub async fn consumers(&self, stream: &str) -> JsResult<Vec<Value>> {
        valid_name(stream)?;
        self.pages(&format!("CONSUMER.LIST.{stream}"), "consumers", json!({}))
            .await
    }

    /// STREAM.<verb>.<name>
    pub async fn stream(&self, verb: &str, name: &str, body: &Value) -> JsResult {
        valid_name(name)?;
        self.call(&format!("STREAM.{verb}.{name}"), body).await
    }

    pub async fn stream_info(&self, name: &str) -> JsResult {
        self.stream("INFO", name, &Value::Null).await
    }

    /// CONSUMER.<verb>.<stream>.<consumer>
    pub async fn consumer(&self, verb: &str, stream: &str, name: &str, body: &Value) -> JsResult {
        valid_name(stream)?;
        valid_name(name)?;
        self.call(&format!("CONSUMER.{verb}.{stream}.{name}"), body)
            .await
    }

    /// Creates or updates; `action` tells the server which one is meant.
    pub async fn put_consumer(
        &self,
        stream: &str,
        name: &str,
        cfg: &Value,
        action: &str,
    ) -> JsResult {
        let body = json!({ "stream_name": stream, "config": cfg, "action": action });
        self.consumer("CREATE", stream, name, &body).await
    }

    /// One stored message, by `{"seq": n}` or `{"last_by_subj": s}`.
    pub async fn message(&self, stream: &str, by: Value) -> JsResult<Stored> {
        let answer = self.stream("MSG.GET", stream, &by).await?;
        Ok(Stored::of(&answer["message"]))
    }
}

/// A message as a consumer hands it over.
pub struct Delivered {
    pub subject: String,
    pub data: Bytes,
    pub headers: crate::message::Headers,
    /// Where it is acknowledged.
    pub reply: String,
    pub seq: u64,
    pub timestamp: i64,
    pub consumer_seq: u64,
    pub deliveries: i64,
    /// Matching messages the consumer has not delivered yet.
    pub pending: u64,
}

impl Delivered {
    pub fn of(msg: async_nats::Message, cx: jetstream::Context) -> Option<Delivered> {
        let msg = jetstream::Message {
            message: msg,
            context: cx,
        };
        let info = msg.info().ok()?;
        Some(Delivered {
            seq: info.stream_sequence,
            timestamp: (info.published.unix_timestamp_nanos() / 1_000_000) as i64,
            consumer_seq: info.consumer_sequence,
            deliveries: info.delivered,
            pending: info.pending,
            subject: msg.subject.to_string(),
            headers: crate::message::headers_of(msg.headers.as_ref()),
            reply: msg.reply.as_deref().unwrap_or_default().into(),
            data: msg.payload.clone(),
        })
    }
}

impl Js {
    /// The next messages of a pull consumer. Without `wait` only what is
    /// there already.
    pub async fn next(
        &self,
        stream: &str,
        consumer: &str,
        batch: usize,
        wait: Option<Duration>,
    ) -> JsResult<Vec<Delivered>> {
        let other = |e: &dyn fmt::Display| JsError::Other(format!("nats: {e}"));
        let inbox = self.client.new_inbox();
        let mut sub = self
            .client
            .subscribe(inbox.clone())
            .await
            .map_err(|e| other(&e))?;
        let body = match wait {
            Some(w) => json!({ "batch": batch, "expires": w.as_nanos() as u64 }),
            None => json!({ "batch": batch, "no_wait": true }),
        };
        let subject = self.subject(&format!("CONSUMER.MSG.NEXT.{stream}.{consumer}"));
        let asked = self
            .client
            .publish_with_reply(subject, inbox, body.to_string().into())
            .await;
        asked.map_err(|e| other(&e))?;

        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + wait.unwrap_or_default() + TIMEOUT;
        while out.len() < batch {
            let next = tokio::time::timeout_at(deadline, sub.next()).await;
            let Some(msg) = next.map_err(|_| JsError::Other("nats: timeout".into()))? else {
                return Err(JsError::Other("nats: connection closed".into()));
            };
            match msg.status.map(|s| s.as_u16()) {
                None => {
                    let Some(m) = Delivered::of(msg, self.context()) else {
                        continue;
                    };
                    let last = m.pending == 0 && wait.is_none();
                    out.push(m);
                    if last {
                        break;
                    }
                }
                Some(100) => {}
                // Nothing there, or the wait is over.
                Some(404 | 408) => break,
                Some(503) => return Err(other(&"no responders available for request")),
                // A limit of the consumer ended the request early.
                Some(409) if !out.is_empty() => break,
                Some(code) => {
                    return Err(other(
                        &msg.description.unwrap_or_else(|| format!("status {code}")),
                    ));
                }
            }
        }
        Ok(out)
    }

    /// Reads a stream from where `start` says, through a consumer that goes
    /// away afterwards, until `visit` has seen enough.
    pub async fn scan(
        &self,
        stream: &str,
        start: Value,
        batch: usize,
        mut visit: impl FnMut(Delivered) -> bool,
    ) -> JsResult<()> {
        valid_name(stream)?;
        let mut cfg = json!({
            "ack_policy": "none",
            "replay_policy": "instant",
            "inactive_threshold": nanos(30.0),
            "mem_storage": true,
            "num_replicas": 1,
        });
        for (k, v) in object(start) {
            set(&mut cfg, &k, v);
        }
        let body = json!({ "stream_name": stream, "config": cfg });
        let info = self
            .call(&format!("CONSUMER.CREATE.{stream}"), &body)
            .await?;
        let name = text(&info, "name");
        let result = async {
            loop {
                let msgs = self.next(stream, &name, batch, None).await?;
                let done = msgs.last().is_none_or(|m| m.pending == 0);
                if !msgs.into_iter().all(&mut visit) || done {
                    return Ok(());
                }
            }
        };
        let result = result.await;
        let _ = self.consumer("DELETE", stream, &name, &Value::Null).await;
        result
    }
}

/// Names become part of a subject, so they must not reach into another one.
fn valid_name(name: &str) -> JsResult<()> {
    let bad =
        |c: char| c.is_whitespace() || c.is_control() || matches!(c, '.' | '*' | '>' | '/' | '\\');
    if name.is_empty() || name.contains(bad) {
        return Err(JsError::Other(format!(
            "nats: invalid stream or consumer name {name:?}"
        )));
    }
    Ok(())
}

/// A message as a stream holds it.
#[derive(Debug, Default)]
pub struct Stored {
    pub seq: u64,
    pub subject: String,
    pub data: Vec<u8>,
    pub headers: crate::message::Headers,
    pub time: String,
}

impl Stored {
    fn of(m: &Value) -> Stored {
        use base64::Engine;
        use base64::engine::general_purpose::STANDARD;
        let bytes = |k: &str| {
            STANDARD
                .decode(m[k].as_str().unwrap_or(""))
                .unwrap_or_default()
        };
        Stored {
            seq: m["seq"].as_u64().unwrap_or_default(),
            subject: text(m, "subject"),
            data: bytes("data"),
            headers: parse_headers(&String::from_utf8_lossy(&bytes("hdrs"))),
            time: text(m, "time"),
        }
    }
}

fn parse_headers(raw: &str) -> crate::message::Headers {
    let mut out = crate::message::Headers::new();
    for (name, value) in raw.lines().skip(1).filter_map(|l| l.split_once(':')) {
        out.entry(name.into())
            .or_default()
            .push(value.trim().into());
    }
    out
}

pub fn text(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().into()
}

pub fn nanos(seconds: f64) -> Value {
    Value::from((seconds * SECOND) as i64)
}

/// An RFC 3339 time in unix milliseconds; 0 for none and for Go's zero time.
pub fn millis(v: &Value) -> i64 {
    let t = v
        .as_str()
        .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok());
    t.map_or(0, |t| (t.unix_timestamp_nanos() / 1_000_000) as i64)
        .max(0)
}

/// Drops the members an answer leaves out when they say nothing.
pub fn without_nulls(mut v: Value) -> Value {
    if let Value::Object(m) = &mut v {
        m.retain(|_, v| !v.is_null());
    }
    v
}

pub fn set(cfg: &mut Value, key: &str, v: impl Into<Value>) {
    if let Value::Object(m) = cfg {
        m.insert(key.into(), v.into());
    }
}

/// Sets a member, or removes it when there is nothing to say.
pub fn set_or_remove(cfg: &mut Value, key: &str, v: Option<Value>) {
    if let Value::Object(m) = cfg {
        match v {
            Some(v) => m.insert(key.into(), v),
            None => m.remove(key),
        };
    }
}

pub fn object(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_messages_and_errors() {
        let m = Stored::of(&json!({
            "subject":"a.b","seq":7,"data":"aGk=","time":"2026-01-02T03:04:05.123456789Z",
            "hdrs":"TkFUUy8xLjANClgtQTogMQ0KWC1BOiAyDQoNCg=="
        }));
        assert_eq!(
            (m.seq, m.subject.as_str(), m.data.as_slice()),
            (7, "a.b", b"hi".as_slice())
        );
        assert_eq!(m.headers["X-A"], ["1", "2"]);
        let e = JsError::of(
            &json!({"error":{"code":404,"err_code":10059,"description":"stream not found"}}),
        );
        let e = e.unwrap_err();
        assert!(e.is_not_found());
        assert_eq!(
            e.to_string(),
            "nats: API error: code=404 err_code=10059 description=stream not found"
        );
        assert!(JsError::of(&json!({"success":true})).is_ok());
    }

    #[test]
    fn names_stay_inside_their_token() {
        assert!(valid_name("ORDERS-1").is_ok());
        for bad in ["", "a.b", "a b", "*", ">", "a\r\nPUB x"] {
            assert!(valid_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn times() {
        assert_eq!(
            millis(&json!("2026-01-02T03:04:05.123456789Z")),
            1767323045123
        );
        assert_eq!(millis(&json!("0001-01-01T00:00:00Z")), 0);
        assert_eq!(millis(&Value::Null), 0);
        assert_eq!(nanos(1.5), json!(1_500_000_000));
    }
}
