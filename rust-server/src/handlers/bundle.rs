//! Support bundles: a zip with what a connection received and what its
//! server says about itself, which another explorer opens as a connection
//! that has no server.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, Write};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::multipart::MultipartRejection;
use axum::extract::{Multipart, Path, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::task::block_in_place;
use tokio_util::io::ReaderStream;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use super::jetstream::{Js, text};
use super::monitoring::snapshot;
use crate::auth::Identity;
use crate::connection::{Status, null_default, redact_url};
use crate::history::db::{Page, Scope};
use crate::http::{ApiResult, Caller, Params, bad_request, internal, json as answer, not_found};
use crate::message::{NatsMessage, now_ms};
use crate::server::App;

const FORMAT: u32 = 1;
const DEFAULT_MESSAGES: usize = 100_000;
const MAX_MESSAGES: usize = 1_000_000;
pub const MAX_UPLOAD: usize = 200 << 20;
/// What a file in a bundle may unpack to.
const MAX_UNPACKED: u64 = 4 << 30;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Manifest {
    format: u32,
    created_at: i64,
    explorer_version: String,
    connection: Source,
    from: i64,
    to: i64,
    subject: String,
    messages: usize,
    subjects: usize,
    #[serde(
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_default"
    )]
    errors: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Source {
    id: String,
    name: String,
    #[serde(deserialize_with = "null_default")]
    servers: Vec<String>,
    #[serde(deserialize_with = "null_default")]
    subscriptions: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    js_domain: String,
}

/// An opened bundle: what has no live source to be read from.
#[derive(Default, Serialize)]
pub struct Bundle {
    manifest: Manifest,
    #[serde(skip_serializing_if = "Value::is_null")]
    server: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    streams: Value,
    #[serde(skip_serializing_if = "Value::is_null")]
    kv: Value,
}

pub async fn export(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    let status = match q.conn() {
        "" => app.visible(&id).into_iter().next().unwrap_or_default(),
        conn => app.store.status(conn),
    };
    if status.id.is_empty() || status.name.is_empty() && !status.connected && !status.bundle {
        return Err(bad_request("connId is required"));
    }
    let conn = status.id.as_str();
    let subject = q.get("subject");
    let from = q.num("from");
    let to = Some(q.num("to")).filter(|t| *t != 0).unwrap_or_else(now_ms);
    let limit = q.limit("limit", DEFAULT_MESSAGES, MAX_MESSAGES);

    let mut errors = Vec::new();
    let mut messages = block_in_place(|| {
        if let Some(db) = app.history.db().filter(|_| from > 0) {
            let page = Page {
                from,
                to,
                limit,
                ..Default::default()
            };
            let found = match subject {
                "" => db.range_all(conn, from, to, limit),
                s => db.range(conn, s, Scope::WithBelow, page),
            };
            match found {
                Ok(m) => return m,
                Err(e) => errors.push(format!("history db: {e}")),
            }
        }
        match subject {
            "" => app.history.dump(conn, limit),
            s => app.history.branch(conn, s, limit, 0),
        }
    });
    messages.sort_by_key(|m| (m.timestamp, m.sequence));

    let subjects: HashSet<_> = messages.iter().map(|m| &m.subject).collect();
    let manifest = Manifest {
        format: FORMAT,
        created_at: now_ms(),
        explorer_version: crate::version::VERSION.into(),
        connection: Source {
            id: conn.into(),
            name: status.name.clone(),
            servers: status.servers.clone(),
            subscriptions: status.subscriptions.clone(),
            js_domain: status.js_domain.clone(),
        },
        from,
        to,
        subject: subject.into(),
        messages: messages.len(),
        subjects: subjects.len(),
        errors,
    };
    let endpoints = [
        "varz", "jsz", "connz", "subsz", "routez", "leafz", "healthz",
    ];
    let server = snapshot(&app, conn, &endpoints).await;
    let (streams, kv) = match Js::open(&app, conn, "") {
        Ok(js) => jetstream_parts(&js).await,
        Err(_) => Default::default(),
    };
    let write = || -> zip::result::ZipResult<std::fs::File> {
        let mut zip = ZipWriter::new(tempfile::tempfile()?);
        let options = SimpleFileOptions::default().large_file(true);
        zip.start_file("messages.jsonl", options)?;
        for m in &messages {
            serde_json::to_writer(&mut zip, m).map_err(std::io::Error::from)?;
            zip.write_all(b"\n")?;
        }
        let parts = [
            ("manifest.json", json!(manifest)),
            ("server.json", server),
            ("streams.json", streams.into()),
            ("kv.json", kv.into()),
            // Answers "it keeps disconnecting" before anyone asks.
            ("connection-log.json", json!(app.store.log(conn))),
        ];
        for (name, part) in parts {
            zip.start_file(name, options)?;
            write!(zip, "{part:#}")?;
        }
        let mut file = zip.finish()?;
        file.rewind()?;
        Ok(file)
    };
    let file = block_in_place(write).map_err(internal)?;

    let now = OffsetDateTime::now_utc();
    let (y, m, d) = now.to_calendar_date();
    let stamp = format!(
        "{y}{:02}{d:02}-{:02}{:02}",
        u8::from(m),
        now.hour(),
        now.minute()
    );
    let name = format!("nats-explorer-{}-{stamp}.zip", safe_name(&status.name));
    let headers = [
        (header::CONTENT_TYPE, "application/zip".to_string()),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}\""),
        ),
    ];
    let body = Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file)));
    Ok((headers, body).into_response())
}

/// The streams with their consumers, and the buckets among them.
async fn jetstream_parts(js: &Js) -> (Vec<Value>, Vec<Value>) {
    let (mut streams, mut kv) = (Vec::new(), Vec::new());
    for si in js.streams().await.unwrap_or_default() {
        let name = text(&si["config"], "name");
        let state = &si["state"];
        let consumers = js.consumers(&name).await.unwrap_or_default();
        let consumers: Vec<_> = consumers
            .iter()
            .map(|c| {
                json!({
                    "name": c["name"], "pending": c["num_pending"], "ackPending": c["num_ack_pending"],
                    "redelivered": c["num_redelivered"],
                })
            })
            .collect();
        streams.push(json!({
            "name": name, "subjects": si["config"]["subjects"], "messages": state["messages"],
            "bytes": state["bytes"], "consumers": consumers,
        }));
        if let Some(bucket) = name.strip_prefix(super::kv::PREFIX) {
            kv.push(json!({
                "bucket": bucket, "values": state["messages"], "bytes": state["bytes"],
                "history": si["config"]["max_msgs_per_subject"],
            }));
        }
    }
    (streams, kv)
}

/// Keeps a connection name usable in a file name.
fn safe_name(name: &str) -> String {
    let keep = |c: char| match c {
        'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' => Some(c.to_ascii_lowercase()),
        ' ' | '.' => Some('-'),
        _ => None,
    };
    let out: String = name.chars().filter_map(keep).collect();
    if out.is_empty() {
        "connection".into()
    } else {
        out
    }
}

/// Opens an uploaded bundle as a read-only connection.
pub async fn import(
    State(app): State<Arc<App>>,
    form: Result<Multipart, MultipartRejection>,
) -> ApiResult {
    const NO_FILE: &str = "a zip file is required in the `file` field";
    let mut form = form.map_err(|_| bad_request(NO_FILE))?;
    let (mut data, mut file_name) = (None, String::new());
    while let Some(field) = form.next_field().await.map_err(bad_request)? {
        if field.name() == Some("file") {
            file_name = field.file_name().unwrap_or("").into();
            data = Some(field.bytes().await.map_err(bad_request)?);
            break;
        }
    }
    let data = data.ok_or_else(|| bad_request(NO_FILE))?;
    let (mut bundle, messages) = block_in_place(|| read(&data)).map_err(bad_request)?;
    // Bundles of older versions carry the URLs as they were typed.
    for url in &mut bundle.manifest.connection.servers {
        *url = redact_url(url);
    }

    let id = format!("bundle-{}", hex::encode(&Sha256::digest(&data)[..4]));
    let source = &bundle.manifest.connection;
    let name = match source.name.as_str() {
        "" => file_name.trim_end_matches(".zip"),
        n => n,
    };
    let name = format!("Bundle: {name}");
    let count = messages.len();
    let mut subscriptions = source.subscriptions.clone();
    if subscriptions.is_empty() {
        subscriptions.push(">".into());
    }

    // A second import of the same file replaces the first.
    app.disconnected(&id).await;
    app.history.drop_conn(&id);
    let manager = app.new_manager(&id);
    manager
        .start(None, "", &subscriptions)
        .await
        .map_err(internal)?;
    block_in_place(|| manager.ingest(messages));
    app.add_manager(manager);
    app.store.add_virtual(Status {
        id: id.clone(),
        name: name.clone(),
        subscriptions,
        servers: source.servers.clone(),
        ..Default::default()
    });
    let manifest = bundle.manifest.clone();
    app.bundles.lock().insert(id.clone(), Arc::new(bundle));
    answer(json!({ "id": id, "name": name, "messages": count, "manifest": manifest }))
}

fn read(data: &[u8]) -> Result<(Bundle, Vec<NatsMessage>), String> {
    let zip = ZipArchive::new(Cursor::new(data));
    let mut zip = zip.map_err(|e| format!("not a readable zip: {e}"))?;
    /// A part that is missing or broken is left out.
    fn part<T: DeserializeOwned + Default>(zip: &mut ZipArchive<Cursor<&[u8]>>, name: &str) -> T {
        let file = zip.by_name(name).ok();
        file.and_then(|f| serde_json::from_reader(f.take(MAX_UNPACKED)).ok())
            .unwrap_or_default()
    }
    let bundle = Bundle {
        manifest: part(&mut zip, "manifest.json"),
        server: part(&mut zip, "server.json"),
        streams: part(&mut zip, "streams.json"),
        kv: part(&mut zip, "kv.json"),
    };
    let mut messages: Vec<NatsMessage> = Vec::new();
    if let Ok(file) = zip.by_name("messages.jsonl") {
        let lines = BufReader::new(file.take(MAX_UNPACKED))
            .lines()
            .map_while(Result::ok);
        let parsed = lines.filter_map(|l| serde_json::from_str(&l).ok());
        messages.extend(
            parsed
                .filter(|m: &NatsMessage| !m.subject.is_empty())
                .take(MAX_MESSAGES),
        );
    }
    if bundle.manifest.format == 0 && messages.is_empty() {
        return Err("this zip carries no manifest and no messages".into());
    }
    Ok((bundle, messages))
}

/// A bundle is a connection too: one the caller may not use is not there.
fn visible(app: &App, caller: &Identity, id: &str) -> ApiResult<()> {
    if app.allows(caller, id) {
        return Ok(());
    }
    Err(not_found("no such bundle"))
}

pub async fn get(
    State(app): State<Arc<App>>,
    Caller(caller): Caller,
    Path(id): Path<String>,
) -> ApiResult {
    visible(&app, &caller, &id)?;
    let bundle = app.bundles.lock().get(&id).cloned();
    answer(bundle.ok_or_else(|| not_found("no such bundle"))?)
}

pub async fn delete(
    State(app): State<Arc<App>>,
    Caller(caller): Caller,
    Path(id): Path<String>,
) -> ApiResult {
    visible(&app, &caller, &id)?;
    if app.bundles.lock().remove(&id).is_none() {
        return Err(not_found("no such bundle"));
    }
    app.disconnected(&id).await;
    app.history.drop_conn(&id);
    app.store.remove_virtual(&id);
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        assert_eq!(safe_name("Prod EU.1 / ü"), "prod-eu-1--");
        assert_eq!(safe_name("ü"), "connection");
    }
}
