//! The HTTP monitoring endpoints of a connection's server.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{Uri, header};
use axum::response::IntoResponse;
use serde_json::{Map, Value};
use url::form_urlencoded;

use crate::connection::{HTTP, monitoring_base};
use crate::http::{ApiResult, bad_gateway, bad_request, not_found};
use crate::server::App;

const ENDPOINTS: [&str; 9] = [
    "varz", "connz", "routez", "subsz", "jsz", "healthz", "accountz", "gatewayz", "leafz",
];

pub async fn proxy(
    State(app): State<Arc<App>>,
    Path((conn, endpoint)): Path<(String, String)>,
    uri: Uri,
) -> ApiResult {
    if !ENDPOINTS.contains(&endpoint.as_str()) {
        return Err(bad_request(format!("Invalid endpoint: {endpoint}")));
    }
    let conn = app
        .store
        .get(&conn)
        .ok_or_else(|| not_found("Connection not found"))?;
    let base = monitoring_base(&conn.config()).map_err(bad_request)?;
    let query =
        form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()).filter(|(k, _)| k != "connId");
    let query = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query)
        .finish();
    let res = HTTP.get(format!("{base}/{endpoint}?{query}")).send().await;
    let res = res.map_err(|e| bad_gateway(format!("{base} unreachable: {e}")))?;
    let json = [(header::CONTENT_TYPE, "application/json")];
    Ok((res.status(), json, Body::from_stream(res.bytes_stream())).into_response())
}

/// Several endpoints as raw JSON. What fails is reported beside the rest: a
/// server without JetStream has no jsz.
pub async fn snapshot(app: &App, conn: &str, endpoints: &[&str]) -> Value {
    let base = match app.store.get(conn) {
        Some(c) => monitoring_base(&c.config()),
        None => Err("connection not found".into()),
    };
    let mut out = Map::new();
    let mut errors = Vec::new();
    match base {
        Err(e) => errors.push(e),
        Ok(base) => {
            for ep in endpoints {
                match super::cluster::fetch(&format!("{base}/{ep}")).await {
                    Ok(doc) => {
                        out.insert(ep.to_string(), doc);
                    }
                    Err(e) => errors.push(format!("{ep}: {e}")),
                }
            }
        }
    }
    if !errors.is_empty() {
        out.insert("errors".into(), errors.into());
    }
    out.into()
}
