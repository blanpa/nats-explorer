//! Watches a browser tab starts over its websocket: the changes of a bucket
//! and the new messages of a stream. They end with the tab.

use std::collections::HashMap;
use std::sync::Arc;

use async_nats::jetstream::consumer::{DeliverPolicy, pull};
use futures_util::StreamExt;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::task::AbortHandle;

use super::jetstream::Js;
use super::kv::describe_entry;
use super::streams::describe_message;
use crate::handlers::jetstream::Delivered;
use crate::server::App;
use crate::ws::Client;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Command {
    r#type: String,
    pub conn_id: String,
    bucket: String,
    stream: String,
    /// Overrides the JetStream domain of the connection.
    domain: String,
}

/// One watch per tab and target; a new one replaces the old.
#[derive(Default)]
pub struct Watches(Mutex<HashMap<u64, HashMap<String, AbortHandle>>>);

impl Watches {
    pub fn handle(&self, app: &Arc<App>, client: &Arc<Client>, cmd: Command) {
        let (kind, name, start) = match cmd.r#type.as_str() {
            "kv-watch" => ("kv", &cmd.bucket, true),
            "kv-unwatch" => ("kv", &cmd.bucket, false),
            "stream-tail" => ("stream", &cmd.stream, true),
            "stream-untail" => ("stream", &cmd.stream, false),
            _ => return,
        };
        let key = format!("{kind}:{}:{name}", cmd.conn_id);
        let mut all = self.0.lock();
        let mine = all.entry(client.id).or_default();
        if let Some(old) = mine.remove(&key) {
            old.abort();
        }
        if start {
            let (app, client) = (app.clone(), client.clone());
            let task = tokio::spawn(async move {
                let run = if kind == "kv" {
                    watch_bucket(&app, &client, &cmd).await
                } else {
                    tail_stream(&app, &client, &cmd).await
                };
                if let Err(e) = run {
                    let mut event =
                        json!({ "type": "live-error", "connId": cmd.conn_id, "error": e });
                    event[if kind == "kv" { "bucket" } else { "stream" }] =
                        if kind == "kv" { cmd.bucket } else { cmd.stream }.into();
                    app.hub.send(&client, &event);
                }
            });
            mine.insert(key, task.abort_handle());
        }
    }

    pub fn stop_all(&self, client: u64) {
        for (_, task) in self.0.lock().remove(&client).unwrap_or_default() {
            task.abort();
        }
    }
}

async fn watch_bucket(app: &App, client: &Client, cmd: &Command) -> Result<(), String> {
    let js = Js::open(app, &cmd.conn_id, &cmd.domain)?;
    let kv = js
        .context()
        .get_key_value(&cmd.bucket)
        .await
        .map_err(|e| e.to_string())?;
    let mut changes = kv.watch_all().await.map_err(|e| e.to_string())?;
    while let Some(entry) = changes.next().await {
        let entry = entry.map_err(|e| e.to_string())?;
        let event = json!({
            "type": "kv-update", "connId": cmd.conn_id, "bucket": cmd.bucket, "entry": describe_entry(&entry),
        });
        app.hub.send(client, &event);
    }
    Ok(())
}

/// Deletes a consumer when the watch that made it is gone.
struct Cleanup(Option<(Js, String, String)>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some((js, stream, name)) = self.0.take() {
            tokio::spawn(async move {
                let _ = js.consumer("DELETE", &stream, &name, &Value::Null).await;
            });
        }
    }
}

async fn tail_stream(app: &App, client: &Client, cmd: &Command) -> Result<(), String> {
    let js = Js::open(app, &cmd.conn_id, &cmd.domain)?;
    let context = js.context();
    let stream = context
        .get_stream(&cmd.stream)
        .await
        .map_err(|e| e.to_string())?;
    let config = pull::OrderedConfig {
        deliver_policy: DeliverPolicy::New,
        ..Default::default()
    };
    let consumer = stream
        .create_consumer(config)
        .await
        .map_err(|e| e.to_string())?;
    let name = consumer.cached_info().name.clone();
    let _cleanup = Cleanup(Some((js, cmd.stream.clone(), name)));
    let mut messages = consumer.messages().await.map_err(|e| e.to_string())?;
    while let Some(msg) = messages.next().await {
        let msg = match msg {
            Ok(m) => m,
            Err(e) => {
                crate::log!("stream tail {}/{}: {e}", cmd.conn_id, cmd.stream);
                continue;
            }
        };
        if let Some(m) = Delivered::of(msg.message, context.clone()) {
            let event = json!({
                "type": "stream-msg", "connId": cmd.conn_id, "stream": cmd.stream, "message": describe_message(&m),
            });
            app.hub.send(client, &event);
        }
    }
    Ok(())
}
