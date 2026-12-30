//! Opening, closing and describing connections.

use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::task::block_in_place;

use super::jetstream::Js;
use crate::connection::{Config, redact_url, round_trip, scrub};
use crate::http::{
    ApiResult, Body, Caller, Params, bad_gateway, bad_request, error, internal, json as answer,
    not_found, success,
};
use crate::server::App;

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Subscriptions {
    subscriptions: Vec<String>,
}

/// PUT /api/connections/{id}/subscriptions: switches the live feed to other
/// patterns without reconnecting.
pub async fn set_subscriptions(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Body(b): Body<Subscriptions>,
) -> ApiResult {
    let subs = normalize_subjects(&b.subscriptions).map_err(bad_request)?;
    let known = app.store.set_subscriptions(&id, subs);
    let cfg = known.ok_or_else(|| not_found("connection not found"))?;
    app.subscriptions_changed(&id, &cfg.subscriptions).await;
    answer(json!({ "success": true, "status": app.store.status(&id) }))
}

/// Trims, de-duplicates and validates patterns. An empty list stays empty: a
/// connection that listens to nothing can still publish and browse.
fn normalize_subjects(list: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for s in list.iter().map(|s| s.trim()) {
        if s.is_empty() || out.iter().any(|o| o == s) {
            continue;
        }
        if s.contains(char::is_whitespace) {
            return Err(format!("subject {s:?} must not contain whitespace"));
        }
        if s.split('.').any(str::is_empty) {
            return Err(format!("subject {s:?} has an empty token"));
        }
        if s.find('>').is_some_and(|i| i != s.len() - 1) {
            return Err(format!(
                "subject {s:?}: > is only allowed as the last token"
            ));
        }
        out.push(s.into());
    }
    Ok(out)
}

pub async fn connect(
    State(app): State<Arc<App>>,
    Caller(caller): Caller,
    Body(mut cfg): Body<Config>,
) -> ApiResult {
    if cfg.id.is_empty() {
        cfg.id = hex::encode(rand::random::<[u8; 16]>());
    }
    if cfg.name.is_empty() {
        cfg.name = cfg.servers.first().cloned().unwrap_or_default();
    }
    // Everyone who may see the connection reads its name, which may be its URL.
    let name = std::slice::from_ref(&cfg.name);
    cfg.name = scrub(&cfg.name, &[name, &cfg.servers].concat());
    let id = cfg.id.clone();
    if !block_in_place(|| app.take(&caller, &id, &cfg.name)).map_err(internal)? {
        return error(
            StatusCode::FORBIDDEN,
            format!(
                "this account may not open a connection with the id {id}: it belongs to another one"
            ),
        );
    }
    if app.store.get(&id).is_some() {
        app.disconnected(&id).await;
    }
    app.store
        .connect(cfg)
        .await
        .map_err(|e| bad_gateway(e.message))?;
    app.connected(&id).await;
    answer(json!({ "success": true, "id": id, "status": app.store.status(&id) }))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Disconnect {
    conn_id: String,
}

pub async fn disconnect(State(app): State<Arc<App>>, Body(b): Body<Disconnect>) -> ApiResult {
    if b.conn_id.is_empty() {
        return Err(bad_request("connId required"));
    }
    app.disconnected(&b.conn_id).await;
    if !app.store.disconnect(&b.conn_id) {
        return Err(not_found("connection not found"));
    }
    success()
}

pub async fn disconnect_all(State(app): State<Arc<App>>) -> ApiResult {
    app.stop_managers().await;
    app.store.disconnect_all();
    success()
}

/// What happened to a connection, also after it was closed.
pub async fn log(State(app): State<Arc<App>>, Path(id): Path<String>) -> ApiResult {
    answer(app.store.log(&id))
}

pub async fn list(State(app): State<Arc<App>>, Caller(id): Caller) -> ApiResult {
    answer(app.visible(&id))
}

pub async fn status(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    match q.conn() {
        "" => answer(app.visible(&id)),
        conn => answer(app.store.status(conn)),
    }
}

/// What the client library knows about its server, and whether JetStream is on.
pub async fn server_info(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    q: Params,
) -> ApiResult {
    let client = app.store.client(&id).map_err(not_found)?;
    let conn = app
        .store
        .get(&id)
        .ok_or_else(|| not_found("connection not found"))?;
    let info = client.server_info();
    let rtt = round_trip(&client).await.unwrap_or_default();
    let (mut account, mut js_error) = (Value::Null, String::new());
    if let Ok(js) = Js::open(&app, &id, q.get("domain")) {
        match js.account().await {
            Ok(a) => {
                account = json!({
                    "memory": a["memory"],
                    "storage": a["storage"],
                    "streams": a["streams"],
                    "consumers": a["consumers"],
                    "maxMemory": a["limits"]["max_memory"],
                    "maxStorage": a["limits"]["max_storage"],
                    "domain": a["domain"].as_str().unwrap_or(""),
                });
            }
            Err(e) => js_error = e.to_string(),
        }
    }
    let url = conn.connected_url();
    let stats = client.statistics();
    let body = json!({
        "connId": id,
        "serverName": info.server_name,
        "serverId": info.server_id,
        "version": info.version,
        "cluster": info.cluster.unwrap_or_default(),
        "addr": url.rsplit_once("://").map_or(url.as_str(), |(_, a)| a),
        "url": url,
        "maxPayload": info.max_payload,
        "clientId": info.client_id,
        "clientIp": info.client_ip,
        "headers": info.headers,
        "authRequired": info.auth_required,
        "tlsRequired": info.tls_required,
        "rttMs": rtt.as_micros() as f64 / 1e3,
        "jetstream": !account.is_null(),
        "jetstreamErr": js_error,
        "jsAccount": account,
        "connectUrls": info.connect_urls,
        "servers": conn.config().servers.iter().map(|s| redact_url(s)).collect::<Vec<_>>(),
        "stats": {
            "inMsgs": stats.in_messages.load(Relaxed),
            "outMsgs": stats.out_messages.load(Relaxed),
            "inBytes": stats.in_bytes.load(Relaxed),
            "outBytes": stats.out_bytes.load(Relaxed),
            "reconnects": crate::connection::reconnects(&client),
        },
    });
    Ok(axum::Json(body).into_response())
}

#[cfg(test)]
mod tests {
    use super::normalize_subjects;

    #[test]
    fn subjects() {
        let ok =
            |l: &[&str]| normalize_subjects(&l.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(ok(&[" a.> ", "a.>", "", "b"]).unwrap(), ["a.>", "b"]);
        assert!(ok(&[]).unwrap().is_empty());
        for bad in ["a b", "a..b", ">.a", "a."] {
            assert!(ok(&[bad]).is_err(), "{bad}");
        }
    }
}
