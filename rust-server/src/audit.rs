//! Who changed what: every request with a writing method, recorded after it
//! completed, with the object it touched. A JSON-lines file where there is a
//! settings directory, memory otherwise.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::{Identity, Role};
use crate::http::{ApiResult, Caller, Params, error, header, internal, json as answer};
use crate::message::now_ms;
use crate::server::App;

const MEMORY_ENTRIES: usize = 5000;
/// How much of a request's body the summary may look at.
const BODY_PEEK: usize = 8 << 10;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Entry {
    pub time: i64,
    pub user: String,
    pub role: String,
    pub ip: String,
    pub method: String,
    pub path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub conn_id: String,
    pub status: u16,
    pub summary: String,
}

pub enum Log {
    Memory(Mutex<VecDeque<Entry>>),
    File(Mutex<PathBuf>),
}

impl Log {
    pub fn new(file: Option<PathBuf>) -> Self {
        match file {
            Some(path) => Log::File(Mutex::new(path)),
            None => Log::Memory(Default::default()),
        }
    }

    fn append(&self, e: Entry) -> std::io::Result<()> {
        match self {
            Log::Memory(entries) => {
                let mut entries = entries.lock();
                if entries.len() == MEMORY_ENTRIES {
                    entries.pop_front();
                }
                entries.push_back(e);
                Ok(())
            }
            Log::File(path) => {
                let mut line = serde_json::to_vec(&e)?;
                line.push(b'\n');
                let path = path.lock();
                let mut open = std::fs::OpenOptions::new();
                open.create(true).append(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
                open.open(&*path)?.write_all(&line)
            }
        }
    }

    /// The newest `limit` entries `keep` accepts, newest first.
    fn query(&self, limit: usize, keep: impl Fn(&Entry) -> bool) -> std::io::Result<Vec<Entry>> {
        let mut out = VecDeque::new();
        let mut add = |e: Entry| {
            if keep(&e) {
                if out.len() == limit {
                    out.pop_back();
                }
                out.push_front(e);
            }
        };
        match self {
            Log::Memory(entries) => entries.lock().iter().cloned().for_each(add),
            Log::File(path) => {
                let path = path.lock();
                let file = match std::fs::File::open(&*path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                    f => f?,
                };
                for line in std::io::BufReader::new(file).split(b'\n') {
                    if let Ok(e) = serde_json::from_slice(&line?) {
                        add(e);
                    }
                }
            }
        }
        Ok(out.into())
    }
}

/// GET /api/audit. For admins: GET is not gated by role elsewhere.
pub async fn list(State(app): State<Arc<App>>, Caller(id): Caller, q: Params) -> ApiResult {
    if id.role != Role::Admin {
        return error(StatusCode::FORBIDDEN, "the audit log needs the admin role");
    }
    let (user, method, since) = (q.get("user"), q.get("method"), q.num::<i64>("since"));
    let entries = tokio::task::block_in_place(|| {
        app.audit.query(q.limit("limit", 200, 2000), |e| {
            (user.is_empty() || e.user.eq_ignore_ascii_case(user))
                && (method.is_empty() || e.method.eq_ignore_ascii_case(method))
                && e.time >= since
        })
    });
    answer(json!({ "entries": entries.map_err(internal)? }))
}

/// UI preferences saved through the settings endpoint are not worth an entry.
fn skip(path: &str) -> bool {
    path.strip_prefix("/api/settings/")
        .is_some_and(|key| !key.contains("connections") && !key.contains("alerts"))
}

/// Who sent a request. A proxy in front says it in a header, but so can anyone
/// who reaches the server directly: the address the request really came from
/// stays beside it.
fn client_ip(headers: &HeaderMap, peer: Option<&ConnectInfo<SocketAddr>>) -> String {
    let peer = peer.map(|p| p.0.ip().to_canonical().to_string());
    let peer = peer.unwrap_or_default();
    let told = match header(headers, "x-real-ip") {
        // The nearest proxy appends; what is before it came with the request.
        "" => headers
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok()?.rsplit(',').next())
            .unwrap_or(""),
        ip => ip,
    };
    match told.trim().parse::<IpAddr>() {
        Ok(ip) if ip.to_canonical().to_string() != peer => {
            format!("{} (via {peer})", ip.to_canonical())
        }
        _ => peer,
    }
}

pub async fn record(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    req: Request,
    next: Next,
) -> Response {
    let path = format!("/api{}", req.uri().path());
    if matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) || skip(&path) {
        return next.run(req).await;
    }
    let time = now_ms();
    let method = req.method().to_string();
    let query = Params::parse(req.uri().query());
    let ip = client_ip(req.headers(), req.extensions().get());
    let (parts, body) = req.into_parts();
    let (peek, body) = peek(body).await;
    let res = next.run(Request::from_parts(parts, body)).await;

    let (conn_id, summary) = summarize(&path, query.conn(), &peek);
    let Identity { name, role, .. } = id;
    let entry = Entry {
        time,
        user: name,
        role: role.as_str().into(),
        ip,
        method,
        path,
        conn_id,
        status: res.status().as_u16(),
        summary,
    };
    if let Err(e) = tokio::task::block_in_place(|| app.audit.append(entry)) {
        crate::log!("audit log: {e}");
    }
    res
}

/// The first bytes of a body, and the whole of it for the handler.
async fn peek(body: Body) -> (Vec<u8>, Body) {
    let mut stream = body.into_data_stream();
    let mut read: Vec<Result<Bytes, axum::Error>> = Vec::new();
    let mut head = Vec::new();
    while head.len() < BODY_PEEK {
        let Some(chunk) = stream.next().await else {
            break;
        };
        let failed = chunk.is_err();
        if let Ok(c) = &chunk {
            head.extend_from_slice(&c[..c.len().min(BODY_PEEK - head.len())]);
        }
        read.push(chunk);
        if failed {
            break;
        }
    }
    (head, Body::from_stream(stream::iter(read).chain(stream)))
}

/// Names the connection and the object a write touches: the subject of a
/// publish, the stream or bucket in the path, the settings key.
fn summarize(path: &str, conn: &str, body: &[u8]) -> (String, String) {
    // A cut-off body does not parse; the summary then comes from the path.
    let doc: Value = serde_json::from_slice(body).unwrap_or_default();
    let field = |keys: &[&str]| -> String {
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        };
        let mut found = keys.iter().filter_map(|k| doc.get(k)).map(text);
        found.find(|s| !s.is_empty()).unwrap_or_default()
    };
    let mut conn = if conn.is_empty() {
        field(&["connId"])
    } else {
        conn.to_string()
    };
    let rest = path.trim_start_matches("/api/").trim_end_matches('/');
    let seg: Vec<_> = rest.split('/').collect();
    let mut summary = match seg[..] {
        ["publish" | "request" | "run", ..] => field(&["subject"]),
        ["connect", ..] => {
            if conn.is_empty() {
                conn = field(&["id"]);
            }
            field(&["name", "id"])
        }
        ["disconnect" | "disconnect-all", ..] => conn.clone(),
        ["connections", id, ref more @ ..] => {
            if conn.is_empty() {
                conn = id.to_string();
            }
            match more {
                ["subscriptions", ..] => field(&["subscriptions"]),
                _ => String::new(),
            }
        }
        ["streams"] => field(&["name"]),
        ["streams", name, "consumers"] => format!("{name} / {}", field(&["name", "durable"])),
        ["streams", name, "consumers", consumer, ..] => format!("{name} / {consumer}"),
        ["streams", name, "messages", seq, ..] => format!("{name} #{seq}"),
        ["streams", name, ..] => name.to_string(),
        ["kv" | "objectstore"] => field(&["bucket", "name", "store"]),
        ["kv" | "objectstore", ref names @ ..] => names[..names.len().min(2)].join(" / "),
        ["settings", key, ..] => key.to_string(),
        ["history", ..] => "history".into(),
        ["alerts", ..] => field(&["name", "id"]),
        _ => field(&["name", "id", "subject"]),
    };
    if summary.is_empty() {
        summary = rest.to_string();
    }
    (conn, summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_a_request_came_from_stays() {
        let peer = ConnectInfo(SocketAddr::from(([10, 0, 0, 5], 4711)));
        let ip = |name: &'static str, value: &str| {
            let mut h = HeaderMap::new();
            h.insert(name, value.parse().unwrap());
            client_ip(&h, Some(&peer))
        };
        assert_eq!(ip("accept", "x"), "10.0.0.5");
        assert_eq!(ip("x-real-ip", "1.2.3.4"), "1.2.3.4 (via 10.0.0.5)");
        assert_eq!(
            ip("x-forwarded-for", "6.6.6.6, 1.2.3.4"),
            "1.2.3.4 (via 10.0.0.5)"
        );
        for untold in ["nonsense", "10.0.0.5"] {
            assert_eq!(ip("x-real-ip", untold), "10.0.0.5");
        }
        assert_eq!(ip("true-client-ip", "1.2.3.4"), "10.0.0.5");
    }
}
