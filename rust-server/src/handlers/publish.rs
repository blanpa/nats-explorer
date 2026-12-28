//! Sending one message, and asking one question.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_nats::client::RequestErrorKind;
use async_nats::{Client, HeaderMap};
use axum::extract::State;
use axum::http::StatusCode;
use bytes::Bytes;
use serde::Deserialize;
use serde_json::json;

use super::jetstream::request_error;
use super::run::{Expect, Judge, Template, Verdict};
use crate::http::{
    ApiError, ApiResult, Body, Params, bad_gateway, bad_request, json as answer, success,
};
use crate::message::{encode_payload, headers_of};
use crate::server::App;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Publish {
    pub conn_id: String,
    pub subject: String,
    pub payload: String,
    pub headers: BTreeMap<String, Vec<String>>,
    /// Milliseconds, for a request.
    pub timeout: i64,
    /// "binary" means the payload is base64 and its bytes are sent.
    pub payload_type: String,
    pub expect: Option<Expect>,
}

/// A message with its placeholders filled in.
pub struct Outgoing {
    pub subject: String,
    pub payload: Bytes,
    pub headers: HeaderMap,
}

impl Publish {
    /// The client to send with, for a body or query that names a connection.
    pub fn client(&self, app: &App, q: &Params) -> ApiResult<Client> {
        let conn = if self.conn_id.is_empty() {
            q.conn()
        } else {
            &self.conn_id
        };
        if conn.is_empty() {
            return Err(bad_request("connId required"));
        }
        if self.subject.is_empty() {
            return Err(bad_request("subject required"));
        }
        app.store.client(conn).map_err(bad_request)
    }

    pub fn template(&self) -> ApiResult<Template> {
        Template::new(
            &self.subject,
            &self.payload,
            &self.payload_type,
            &self.headers,
        )
        .map_err(bad_request)
    }
}

/// Waits until the server has taken what was sent.
pub async fn flush(client: &Client) -> Result<(), String> {
    match tokio::time::timeout(Duration::from_secs(2), client.flush()).await {
        Ok(r) => r.map_err(|e| format!("nats: {e}")),
        Err(_) => Err("nats: timeout".into()),
    }
}

pub async fn publish(State(app): State<Arc<App>>, q: Params, Body(b): Body<Publish>) -> ApiResult {
    let client = b.client(&app, &q)?;
    let m = b.template()?.fill(1);
    let sent = client
        .publish_with_headers(m.subject, m.headers, m.payload)
        .await;
    sent.map_err(|e| bad_gateway(format!("nats: {e}")))?;
    flush(&client).await.map_err(bad_gateway)?;
    success()
}

pub async fn request(State(app): State<Arc<App>>, q: Params, Body(b): Body<Publish>) -> ApiResult {
    let client = b.client(&app, &q)?;
    let m = b.template()?.fill(1);
    let judge = Judge::new(b.expect.clone().unwrap_or_default()).map_err(bad_request)?;
    let req = async_nats::Request::new()
        .payload(m.payload)
        .headers(m.headers)
        .timeout(Some(reply_timeout(b.timeout)));
    let started = Instant::now();
    let reply = client.send_request(m.subject, req).await.map_err(|e| {
        let status = match e.kind() {
            RequestErrorKind::TimedOut => StatusCode::GATEWAY_TIMEOUT,
            RequestErrorKind::NoResponders => StatusCode::NOT_FOUND,
            _ => StatusCode::BAD_GATEWAY,
        };
        ApiError(status, request_error(&e))
    })?;
    let elapsed = started.elapsed().as_micros() as f64 / 1e3;
    let (payload, kind) = encode_payload(&reply.payload);
    let mut out = json!({
        "subject": reply.subject.as_str(),
        "payload": payload,
        "payloadType": kind,
        "reply": reply.reply.as_deref().unwrap_or(""),
        "size": reply.payload.len(),
        "durationMs": elapsed,
    });
    let headers = headers_of(reply.headers.as_ref());
    if !headers.is_empty() {
        out["headers"] = json!(headers);
    }
    if b.expect.is_some() {
        let mut reasons = Vec::new();
        if !judge.accepts(&reply) {
            reasons.push(format!("the reply does not satisfy {}", judge.expect.expr));
        }
        let max = judge.expect.max_latency_ms;
        if max > 0.0 && elapsed > max {
            reasons.push(format!("{elapsed:.1} ms over the {max:.0} ms allowed"));
        }
        out["verdict"] = json!(Verdict {
            passed: reasons.is_empty(),
            checked: 1,
            failed: reasons.len(),
            reasons,
        });
    }
    answer(out)
}

/// 5 s unless asked for, at most a minute.
pub fn reply_timeout(ms: i64) -> Duration {
    match ms {
        ..=0 => Duration::from_secs(5),
        ms => Duration::from_millis(ms as u64).min(Duration::from_secs(60)),
    }
}
