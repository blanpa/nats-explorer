//! Finding NATS micro services by asking all of them at once.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;

use crate::http::{ApiResult, Params, bad_request, internal, json as answer};
use crate::server::App;

const MAX_RESULTS: usize = 500;

/// Every description that arrives within the wait.
async fn discover(app: &App, q: &Params, subject: &'static str) -> ApiResult {
    let client = app.store.client(q.conn()).map_err(bad_request)?;
    let wait = Duration::from_millis(q.limit("waitMs", 1200, 10_000) as u64);
    let inbox = client.new_inbox();
    let mut replies = client.subscribe(inbox.clone()).await.map_err(internal)?;
    let asked = client
        .publish_with_reply(subject, inbox, Bytes::new())
        .await;
    asked.map_err(internal)?;
    let mut out: Vec<Value> = Vec::new();
    let collect = async {
        while let Some(msg) = replies.next().await {
            // Without a responder the server itself answers, with a status.
            if msg.status.is_none()
                && let Ok(doc @ Value::Object(_)) = serde_json::from_slice(&msg.payload)
            {
                out.push(doc);
                if out.len() == MAX_RESULTS {
                    return;
                }
            }
        }
    };
    let _ = tokio::time::timeout(wait, collect).await;
    answer(out)
}

pub async fn info(State(app): State<Arc<App>>, q: Params) -> ApiResult {
    discover(&app, &q, "$SRV.INFO").await
}

pub async fn stats(State(app): State<Arc<App>>, q: Params) -> ApiResult {
    discover(&app, &q, "$SRV.STATS").await
}

pub async fn ping(State(app): State<Arc<App>>, q: Params) -> ApiResult {
    discover(&app, &q, "$SRV.PING").await
}
