//! Backing a stream up and restoring it, as a zip laid out the way the nats
//! CLI lays a backup out, so either tool can read it.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::header;
use axum::response::IntoResponse;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::task::block_in_place;
use tokio_util::io::ReaderStream;
use zip::write::SimpleFileOptions;
use zip::{ZipArchive, ZipWriter};

use super::jetstream::{Js, JsError, request_error};
use super::streams::describe;
use crate::http::{
    ApiResult, Params, bad_gateway, bad_request, internal, json as answer, not_found,
};
use crate::server::App;

const META: &str = "backup.json";
const DATA: &str = "stream.arc.s2";
const LEGACY_DATA: &str = "stream.tar.s2";
const BACKUP_CHUNK: usize = 128 * 1024;
const RESTORE_CHUNK: usize = 64 * 1024;
/// A snapshot is the stream's storage, so an upload can be large.
const MAX_UPLOAD: u64 = 8 << 30;
const STALLED: Duration = Duration::from_secs(60);
/// The server answers the end of an upload once it has rebuilt the stream.
const REBUILD: Duration = Duration::from_secs(2 * 3600);

/// Servers from 2.15 send an archive format of their own, older ones a tar.
fn data_name(version: &str) -> &'static str {
    let mut parts = version
        .trim_start_matches('v')
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    let version = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    if version >= (2, 15) {
        DATA
    } else {
        LEGACY_DATA
    }
}

fn plain(e: JsError) -> String {
    match e {
        JsError::Api {
            code, description, ..
        } => format!("{description} ({code})"),
        JsError::Other(e) => e,
    }
}

/// GET /api/streams/{name}/backup. The snapshot goes to a file first: an
/// error halfway must not become a truncated download that looks whole.
pub async fn backup(State(app): State<Arc<App>>, Path(name): Path<String>, q: Params) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let snapshot = snapshot(&js, &name, q.is_on("consumers")).await;
    let mut file = snapshot.map_err(|e| match e.contains("not found") {
        true => not_found(e),
        false => bad_gateway(e),
    })?;
    let size = file.stream_position().map_err(internal)?;
    file.rewind().map_err(internal)?;
    let headers = [
        (header::CONTENT_TYPE, "application/zip".to_string()),
        (
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{name}-backup.zip\""),
        ),
        (header::CONTENT_LENGTH, size.to_string()),
    ];
    let body = Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file)));
    Ok((headers, body).into_response())
}

/// The chunks arrive on an inbox; each is acknowledged so the next is sent,
/// and an empty one ends it.
async fn snapshot(js: &Js, name: &str, consumers: bool) -> Result<File, String> {
    let io = |e: std::io::Error| e.to_string();
    let inbox = js.client.new_inbox();
    let mut chunks = js
        .client
        .subscribe(inbox.clone())
        .await
        .map_err(|e| e.to_string())?;
    let body =
        json!({ "deliver_subject": inbox, "no_consumers": !consumers, "chunk_size": BACKUP_CHUNK });
    let started = js.stream("SNAPSHOT", name, &body).await;
    let meta = started.map_err(|e| format!("snapshot: {}", plain(e)))?;
    let meta = json!({ "config": meta["config"], "state": meta["state"] });

    let mut zip = ZipWriter::new(tempfile::tempfile().map_err(io)?);
    let options = SimpleFileOptions::default().large_file(true);
    zip.start_file(META, options).map_err(|e| e.to_string())?;
    zip.write_all(format!("{meta:#}").as_bytes()).map_err(io)?;
    let data = data_name(&js.client.server_info().version);
    zip.start_file(data, options).map_err(|e| e.to_string())?;
    loop {
        let next = tokio::time::timeout(STALLED, chunks.next()).await;
        let msg = next
            .ok()
            .flatten()
            .ok_or("snapshot: the server stopped sending chunks")?;
        if msg.payload.is_empty() {
            match msg.status.map(|s| s.as_u16()) {
                None | Some(204) => break,
                Some(s) => {
                    return Err(format!(
                        "snapshot: {s} {}",
                        msg.description.unwrap_or_default()
                    ));
                }
            }
        }
        if let Some(reply) = msg.reply {
            js.client
                .publish(reply, Bytes::new())
                .await
                .map_err(|e| e.to_string())?;
        }
        block_in_place(|| zip.write_all(&msg.payload)).map_err(io)?;
    }
    zip.finish().map_err(|e| e.to_string())
}

/// POST /api/streams-restore, with a backup as the body. The stream keeps its
/// name, and must not exist yet.
pub async fn restore(State(app): State<Arc<App>>, q: Params, body: Body) -> ApiResult {
    let js = Js::of(&app, &q)?;
    let mut file = tempfile::tempfile().map_err(internal)?;
    let mut upload = body.into_data_stream();
    let mut size = 0;
    while let Some(chunk) = upload.next().await {
        let chunk = chunk.map_err(bad_request)?;
        size += chunk.len() as u64;
        if size > MAX_UPLOAD {
            return Err(bad_request("the backup is too large"));
        }
        block_in_place(|| file.write_all(&chunk)).map_err(internal)?;
    }
    let mut zip = ZipArchive::new(file).map_err(|e| bad_request(format!("not a zip file: {e}")))?;
    let (meta, data) = contents(&mut zip).map_err(bad_request)?;
    let name = meta["config"]["name"].as_str().filter(|n| !n.is_empty());
    let name = name.ok_or_else(|| bad_request(format!("{META} names no stream")))?;

    let failed = |e: String| bad_gateway(format!("restore: {e}"));
    let started = js
        .stream("RESTORE", name, &meta)
        .await
        .map_err(|e| failed(plain(e)))?;
    let to = started["deliver_subject"]
        .as_str()
        .filter(|s| !s.is_empty());
    let to = to.ok_or_else(|| failed("the server named no subject for the chunks".into()))?;
    let send = async |chunk: Bytes, timeout| {
        let req = async_nats::Request::new()
            .payload(chunk)
            .timeout(Some(timeout));
        let reply = js
            .client
            .send_request(to.to_string(), req)
            .await
            .map_err(|e| request_error(&e))?;
        let reply = serde_json::from_slice(&reply.payload).unwrap_or(Value::Null);
        JsError::of(&reply).map_err(plain)
    };
    let mut data = zip.by_name(data).map_err(bad_request)?;
    loop {
        let mut chunk = Vec::with_capacity(RESTORE_CHUNK);
        let read = block_in_place(|| {
            data.by_ref()
                .take(RESTORE_CHUNK as u64)
                .read_to_end(&mut chunk)
        });
        if read.map_err(bad_request)? == 0 {
            break;
        }
        send(chunk.into(), STALLED).await.map_err(failed)?;
    }
    send(Bytes::new(), REBUILD).await.map_err(failed)?;
    let si = js.stream_info(name).await.map_err(bad_gateway)?;
    answer(describe(&si))
}

/// The description in a backup, and the name of its archive.
fn contents(zip: &mut ZipArchive<File>) -> Result<(Value, &'static str), String> {
    let has = |n: &str| zip.index_for_name(n).is_some();
    let data = match (has(META), has(DATA), has(LEGACY_DATA)) {
        (_, true, true) => return Err(format!("the backup holds both {DATA} and {LEGACY_DATA}")),
        (true, true, _) => DATA,
        (true, _, true) => LEGACY_DATA,
        _ => {
            return Err(format!(
                "a backup is a zip with {META} and {DATA} or {LEGACY_DATA}"
            ));
        }
    };
    let meta = zip.by_name(META).map_err(|e| e.to_string())?;
    let meta = serde_json::from_reader(meta.take(1 << 20)).map_err(|e| format!("{META}: {e}"))?;
    Ok((meta, data))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archive_names_follow_the_server() {
        for (version, want) in [
            ("2.10.4", LEGACY_DATA),
            ("v2.15.0", DATA),
            ("3.0.0", DATA),
            ("", LEGACY_DATA),
        ] {
            assert_eq!(data_name(version), want, "{version}");
        }
    }
}
