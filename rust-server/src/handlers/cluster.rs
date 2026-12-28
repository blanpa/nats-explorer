//! The whole cluster at a glance. With a system account every server is
//! asked; without one only the monitoring port of the connected server.

use std::sync::Arc;
use std::time::Duration;

use async_nats::Client;
use axum::extract::{Path, State};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use super::jetstream::{JsError, request_error, set, text};
use crate::connection::{HTTP, Managed, is_connected, monitoring_base};
use crate::http::{ApiResult, Body, bad_gateway, bad_request, json as answer, not_found, success};
use crate::server::App;

/// Answers are collected until the servers go quiet, or this long.
const PING_LIMIT: Duration = Duration::from_secs(2);
const PING_QUIET: Duration = Duration::from_millis(300);
const JSZ: &str = "jsz?accounts=true&streams=true&config=true";

pub fn num(v: &Value, key: &str) -> i64 {
    let v = &v[key];
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .unwrap_or(0)
}

/// One system request, and the answer of every server.
pub async fn ping_all(client: &Client, kind: &str, body: &str) -> Result<Vec<Value>, String> {
    let inbox = client.new_inbox();
    let mut replies = client
        .subscribe(inbox.clone())
        .await
        .map_err(|e| e.to_string())?;
    let subject = format!("$SYS.REQ.SERVER.PING.{kind}");
    let asked = client
        .publish_with_reply(subject, inbox, body.to_owned().into())
        .await;
    asked.map_err(|e| e.to_string())?;
    let limit = Instant::now() + PING_LIMIT;
    let mut deadline = limit;
    let mut out = Vec::new();
    while let Ok(Some(msg)) = timeout_at(deadline, replies.next()).await {
        if msg.status.is_none() {
            out.extend(serde_json::from_slice::<Value>(&msg.payload));
            deadline = limit.min(Instant::now() + PING_QUIET);
        }
    }
    Ok(out)
}

pub async fn fetch(url: &str) -> Result<Value, String> {
    let res = HTTP.get(url).send().await.map_err(|e| e.to_string())?;
    if res.status() != 200 {
        return Err(format!("{url}: HTTP {}", res.status().as_u16()));
    }
    res.json().await.map_err(|e| e.to_string())
}

/// The system connection when it is up, else why there is none, if one was
/// asked for.
pub fn system(conn: &Managed) -> Result<Client, Option<String>> {
    match conn.system_client().filter(is_connected) {
        Some(c) => Ok(c),
        None => Err(conn.system_error().map(|e| format!("system account: {e}"))),
    }
}

#[derive(Default)]
struct Overview {
    servers: Vec<Value>,
    meta: Value,
    streams: Vec<Value>,
    errors: Vec<String>,
}

pub async fn overview(State(app): State<Arc<App>>, Path(conn): Path<String>) -> ApiResult {
    let conn = app
        .store
        .get(&conn)
        .ok_or_else(|| not_found("connection not found"))?;
    let mut o = Overview::default();
    let source = match system(&conn) {
        Ok(client) => {
            o.ask_servers(&client).await;
            "system"
        }
        Err(why) => {
            o.errors.extend(why);
            o.ask_monitoring(&conn).await;
            "monitoring"
        }
    };
    o.servers.sort_by_key(|s| text(s, "name"));
    o.streams
        .sort_by_key(|s| (text(s, "account"), text(s, "name")));
    answer(json!({
        "source": source, "servers": o.servers, "meta": o.meta, "streams": o.streams, "errors": o.errors,
    }))
}

fn peers(list: &Value) -> Vec<Value> {
    let peer = |p: &Value| {
        json!({
            "name": text(p, "name"), "current": p["current"] == true, "offline": p["offline"] == true,
            "active": num(p, "active"), "lag": num(p, "lag"),
        })
    };
    list.as_array().into_iter().flatten().map(peer).collect()
}

fn describe_meta(m: &Value) -> Value {
    if !m.is_object() {
        return Value::Null;
    }
    json!({
        "name": text(m, "name"), "leader": text(m, "leader"), "cluster_size": num(m, "cluster_size"),
        "replicas": peers(&m["replicas"]),
    })
}

fn usage(js: &Value) -> Value {
    json!({
        "memory": num(js, "memory"), "storage": num(js, "storage"), "streams": num(js, "streams"),
        "consumers": num(js, "consumers"),
        "api": { "total": num(&js["api"], "total"), "errors": num(&js["api"], "errors") },
    })
}

fn streams_of(jsz: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for account in jsz["account_details"].as_array().into_iter().flatten() {
        for s in account["stream_detail"].as_array().into_iter().flatten() {
            let mut v = json!({
                "account": text(account, "name"),
                "name": text(s, "name"),
                "messages": num(&s["state"], "messages"),
                "bytes": num(&s["state"], "bytes"),
                "consumers": num(&s["state"], "consumer_count"),
                "replicas": num(&s["config"], "num_replicas"),
                "storage": text(&s["config"], "storage").to_lowercase(),
                "peers": peers(&s["cluster"]["replicas"]),
            });
            let more = [
                ("created", &s["created"]),
                ("cluster", &s["cluster"]["name"]),
                ("leader", &s["cluster"]["leader"]),
            ];
            for (k, part) in more {
                if let Some(t) = part.as_str().filter(|t| !t.is_empty()) {
                    set(&mut v, k, t);
                }
            }
            out.push(v);
        }
    }
    out
}

impl Overview {
    async fn ask_servers(&mut self, client: &Client) {
        let replies = match ping_all(client, "STATSZ", "").await {
            Ok(r) => r,
            Err(e) => return self.errors.push(format!("STATSZ: {e}")),
        };
        if replies.is_empty() {
            return self.errors.push(
                "no server answered $SYS.REQ.SERVER.PING.STATSZ: the system-account user probably lacks permission"
                    .into(),
            );
        }
        for r in &replies {
            let (server, stats) = (&r["server"], &r["statsz"]);
            let js = &stats["jetstream"];
            let count = |k: &str| stats[k].as_array().map_or(0, Vec::len);
            let mut out = json!({
                "name": text(server, "name"),
                "id": text(server, "id"),
                "host": text(server, "host"),
                "version": text(server, "ver"),
                "cluster": text(server, "cluster"),
                "jetstream": server["jetstream"] == true,
                "start": text(stats, "start"),
                "cpu": stats["cpu"].as_f64().unwrap_or(0.0),
                "cores": num(stats, "cores"),
                "mem": num(stats, "mem"),
                "connections": num(stats, "connections"),
                "subscriptions": num(stats, "subscriptions"),
                "slowConsumers": num(stats, "slow_consumers"),
                "inMsgs": num(&stats["received"], "msgs"),
                "outMsgs": num(&stats["sent"], "msgs"),
                "inBytes": num(&stats["received"], "bytes"),
                "outBytes": num(&stats["sent"], "bytes"),
                "routes": count("routes"),
                "gateways": count("gateways"),
            });
            if js["stats"].is_object() {
                set(&mut out, "js", usage(&js["stats"]));
            }
            if self.meta.is_null() {
                self.meta = describe_meta(&js["meta"]);
            }
            self.servers.push(out);
        }
        let leader = text(&self.meta, "leader");
        for s in &mut self.servers {
            let leads = !leader.is_empty() && s["name"] == *leader;
            set(s, "metaLeader", leads);
        }

        // Every server reports the streams it holds; what the leader says of
        // one counts.
        let body = r#"{"accounts":true,"streams":true,"config":true}"#;
        let replies = match ping_all(client, "JSZ", body).await {
            Ok(r) => r,
            Err(e) => return self.errors.push(format!("JSZ: {e}")),
        };
        for r in &replies {
            let (name, data) = (text(&r["server"], "name"), &r["data"]);
            let peers = self.meta["replicas"].as_array().map_or(0, Vec::len);
            if data["meta_cluster"].is_object() && peers == 0 {
                self.meta = describe_meta(&data["meta_cluster"]);
            }
            // STATSZ only has the system account's view of JetStream.
            for s in self.servers.iter_mut().filter(|s| s["name"] == *name) {
                set(s, "js", usage(data));
            }
            for s in streams_of(data) {
                let same = |o: &&mut Value| o["account"] == s["account"] && o["name"] == s["name"];
                match self.streams.iter_mut().find(same) {
                    Some(old) if leader.is_empty() || name == leader => *old = s,
                    Some(_) => {}
                    None => self.streams.push(s),
                }
            }
        }
    }

    async fn ask_monitoring(&mut self, conn: &Managed) {
        let base = match monitoring_base(&conn.config()) {
            Ok(b) => b,
            Err(e) => return self.errors.push(e),
        };
        let varz = match fetch(&format!("{base}/varz")).await {
            Ok(v) => v,
            Err(e) => return self.errors.push(format!("varz: {e}")),
        };
        let name = text(&varz, "server_name");
        let cluster = text(&varz["cluster"], "name");
        let mut out = json!({
            "name": name,
            "id": text(&varz, "server_id"),
            "host": text(&varz, "host"),
            "version": text(&varz, "version"),
            "cluster": cluster,
            "jetstream": !varz["jetstream"].is_null(),
            "metaLeader": false,
            "start": text(&varz, "start"),
            "cpu": varz["cpu"].as_f64().unwrap_or(0.0),
            "cores": num(&varz, "cores"),
            "mem": num(&varz, "mem"),
            "connections": num(&varz, "connections"),
            "subscriptions": num(&varz, "subscriptions"),
            "slowConsumers": num(&varz, "slow_consumers"),
            "inMsgs": num(&varz, "in_msgs"),
            "outMsgs": num(&varz, "out_msgs"),
            "inBytes": num(&varz, "in_bytes"),
            "outBytes": num(&varz, "out_bytes"),
            "routes": num(&varz, "routes"),
            "gateways": num(&varz, "gateways"),
        });
        match fetch(&format!("{base}/{JSZ}")).await {
            Ok(jsz) => {
                set(&mut out, "js", usage(&jsz));
                self.meta = describe_meta(&jsz["meta_cluster"]);
                set(&mut out, "metaLeader", self.meta["leader"] == *name);
                self.streams = streams_of(&jsz);
            }
            Err(e) => self.errors.push(format!("jsz: {e}")),
        }
        self.servers.push(out);
        if !cluster.is_empty() {
            self.errors.push(format!(
                "only {name} is visible: add system-account credentials to the connection to see every node of cluster {cluster}"
            ));
        }
    }
}

/// A request only the system account may make.
async fn system_request(app: &App, conn: &str, subject: String, body: &'static str) -> ApiResult {
    let conn = app
        .store
        .get(conn)
        .ok_or_else(|| not_found("connection not found"))?;
    let client = conn.system_client().filter(is_connected);
    let client = client.ok_or_else(|| {
        bad_request("this needs the system account: add its credentials to the connection")
    })?;
    let reply = client.request(subject, body.into()).await;
    let reply = reply.map_err(|e| bad_gateway(request_error(&e)))?;
    // Not every answer is JSON; only an error in one counts.
    let doc = serde_json::from_slice(&reply.payload).unwrap_or(Value::Null);
    JsError::of(&doc).map_err(bad_gateway)?;
    success()
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Reload {
    server_id: String,
}

/// Has a server read its configuration file again.
pub async fn reload(
    State(app): State<Arc<App>>,
    Path(conn): Path<String>,
    Body(b): Body<Reload>,
) -> ApiResult {
    let id = b.server_id.trim();
    // The id becomes part of a subject.
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(bad_request("serverId required"));
    }
    system_request(&app, &conn, format!("$SYS.REQ.SERVER.{id}.RELOAD"), "").await
}

pub async fn meta_step_down(State(app): State<Arc<App>>, Path(conn): Path<String>) -> ApiResult {
    system_request(&app, &conn, "$JS.API.META.LEADER.STEPDOWN".into(), "{}").await
}
