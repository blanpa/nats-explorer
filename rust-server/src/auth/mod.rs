//! Who a request comes from and what it may do. Four modes, by configuration:
//! none (everyone is an admin, for a local tool), token (one shared
//! AUTH_TOKEN), users (a file of name:role:bcrypt lines) and oidc. A login
//! ends in an HttpOnly session cookie; scripts use bearer tokens or basic auth.

pub mod oidc;
pub mod tokens;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::task::block_in_place;

use crate::http::{
    ApiError, ApiResult, Body, Caller, Params, cookie, error, header, json as answer, set_cookie,
};
use crate::message::now_ms;
use crate::server::App;
use crate::settings::Settings;
use tokens::Token;

const COOKIE: &str = "ne_session";
const SESSION_TTL: Duration = Duration::from_secs(24 * 3600);
/// Begins the settings entries of this module. They hold session keys, so the
/// settings API neither shows nor takes them.
pub const SETTINGS_PREFIX: &str = "ne.auth.";
const SESSIONS_KEY: &str = "ne.auth.sessions.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Reads only.
    #[default]
    Viewer,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Admin => "admin",
        }
    }

    fn parse(s: &str) -> Option<Role> {
        [Role::Viewer, Role::Admin]
            .into_iter()
            .find(|r| r.as_str() == s)
    }
}

/// The caller of a request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Identity {
    #[serde(rename = "user")]
    pub name: String,
    pub role: Role,
    /// Narrows what the caller sees to connections whose id or name matches
    /// one of these patterns; empty is every connection.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub connections: Vec<String>,
}

impl Identity {
    pub fn is_restricted(&self) -> bool {
        !self.connections.is_empty()
    }

    /// Whether the identity decides what holds for every connection: an admin
    /// who is not narrowed to some of them.
    pub fn runs_server(&self) -> bool {
        self.role == Role::Admin && !self.is_restricted()
    }

    pub fn allows(&self, id: &str, name: &str) -> bool {
        let hit = |p: &String| glob(p, id) || !name.is_empty() && glob(p, name);
        self.connections.is_empty() || self.connections.iter().any(hit)
    }
}

/// Matches like a file name: `*` and `?` stop at a slash, `[a-z]` is a class
/// and `\` takes the next character as it is.
fn glob(pattern: &str, s: &str) -> bool {
    let mut p = pattern.chars();
    let mut rest = s.chars();
    match p.next() {
        None => s.is_empty(),
        Some('*') => {
            glob(p.as_str(), s)
                || rest
                    .next()
                    .is_some_and(|c| c != '/' && glob(pattern, rest.as_str()))
        }
        Some('?') => rest.next().is_some_and(|c| c != '/') && glob(p.as_str(), rest.as_str()),
        Some('[') => match (class(p.as_str()), rest.next()) {
            (Some((set, after)), Some(c)) => set.contains(c) && glob(after, rest.as_str()),
            _ => false,
        },
        Some('\\') => {
            p.next().is_some_and(|c| rest.next() == Some(c)) && glob(p.as_str(), rest.as_str())
        }
        Some(c) => rest.next() == Some(c) && glob(p.as_str(), rest.as_str()),
    }
}

struct Class {
    negated: bool,
    ranges: Vec<(char, char)>,
}

impl Class {
    fn contains(&self, c: char) -> bool {
        self.ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&c)) != self.negated
    }
}

/// Reads a class behind its `[`, and what follows it.
fn class(p: &str) -> Option<(Class, &str)> {
    let inner = p.strip_prefix('^');
    let negated = inner.is_some();
    let mut chars = inner.unwrap_or(p).chars();
    let literal = |chars: &mut std::str::Chars| match chars.next()? {
        '\\' => chars.next(),
        '-' | ']' => None,
        c => Some(c),
    };
    let mut ranges = Vec::new();
    loop {
        if let Some(after) = chars
            .as_str()
            .strip_prefix(']')
            .filter(|_| !ranges.is_empty())
        {
            return Some((Class { negated, ranges }, after));
        }
        let lo = literal(&mut chars)?;
        let hi = match chars.as_str().strip_prefix('-') {
            Some(after) => {
                chars = after.chars();
                literal(&mut chars)?
            }
            None => lo,
        };
        ranges.push((lo, hi));
    }
}

fn valid_glob(p: &str) -> bool {
    let mut chars = p.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.next().is_none() => return false,
            '[' => match class(chars.as_str()) {
                Some((_, after)) => chars = after.chars(),
                None => return false,
            },
            _ => {}
        }
    }
    true
}

pub fn split_list(s: &str) -> Vec<String> {
    let parts = s.split(',').map(str::trim).filter(|p| !p.is_empty());
    parts.map(str::to_string).collect()
}

/// One line of the users file.
#[derive(Debug)]
pub struct User {
    pub identity: Identity,
    hash: String,
}

/// Reads `name:role:bcrypt-hash[:connections]` lines, the last field a
/// comma-separated list of connection patterns.
pub fn parse_users(text: &str) -> Result<Vec<User>, String> {
    let mut users: Vec<User> = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let fail = |msg: String| Err(format!("line {}: {msg}", n + 1));
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<_> = line.splitn(4, ':').collect();
        let (name, role, hash) = match parts[..] {
            [name, role, hash, ..] if !name.is_empty() => (name, role, hash.trim()),
            _ => return fail("want name:role:bcrypt-hash[:connections]".into()),
        };
        let connections = split_list(parts.get(3).unwrap_or(&""));
        if let Some(p) = connections.iter().find(|p| !valid_glob(p)) {
            return fail(format!("connection pattern {p:?}: syntax error in pattern"));
        }
        let Some(parsed) = Role::parse(&role.trim().to_lowercase()) else {
            return fail(format!("role {role:?} is not admin or viewer"));
        };
        if hash.parse::<bcrypt::HashParts>().is_err() {
            return fail(
                "not a bcrypt hash (generate one with `nats-explorer hash-password`)".into(),
            );
        }
        if users.iter().any(|u| u.identity.name == name) {
            return fail(format!("user {name:?} listed twice"));
        }
        users.push(User {
            identity: Identity {
                name: name.into(),
                role: parsed,
                connections,
            },
            hash: hash.into(),
        });
    }
    Ok(users)
}

pub fn hash_password(password: &str) -> Result<String, String> {
    bcrypt::non_truncating_hash(password, 12).map_err(|e| e.to_string())
}

#[derive(Serialize, Deserialize)]
struct Session {
    #[serde(flatten)]
    identity: Identity,
    /// Unix milliseconds.
    expires: i64,
}

#[derive(Default)]
struct Kept {
    sessions: HashMap<String, Session>,
    tokens: Vec<Token>,
}

pub struct Auth {
    token: String,
    users: Vec<User>,
    /// Checked for unknown users, so a login takes the same time either way.
    dummy: String,
    oidc: Option<oidc::Provider>,
    /// Keeps sessions and tokens between restarts; None forgets them.
    settings: Option<Arc<Settings>>,
    kept: Mutex<Kept>,
}

impl Auth {
    pub fn new(
        token: String,
        users: Vec<User>,
        oidc: Option<oidc::Provider>,
        settings: Option<Arc<Settings>>,
    ) -> Self {
        fn load<T: serde::de::DeserializeOwned + Default>(
            s: &Option<Arc<Settings>>,
            key: &str,
        ) -> T {
            let raw = s.as_ref().and_then(|s| s.get(key));
            raw.and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default()
        }
        let mut kept = Kept {
            sessions: load(&settings, SESSIONS_KEY),
            tokens: load(&settings, tokens::SETTINGS_KEY),
        };
        kept.sessions.retain(|_, s| s.expires > now_ms());
        // As costly as the real ones, or the time would tell them apart.
        let cost = users.first().and_then(|u| u.hash.parse().ok());
        let cost = cost.map_or(4, |h: bcrypt::HashParts| h.get_cost());
        Auth {
            token,
            users,
            dummy: bcrypt::hash("dummy", cost).unwrap_or_default(),
            oidc,
            settings,
            kept: Mutex::new(kept),
        }
    }

    /// With single sign-on and a users file both, the login offers both.
    pub fn mode(&self) -> &'static str {
        if !self.users.is_empty() {
            "users"
        } else if self.oidc.is_some() {
            "oidc"
        } else if !self.token.is_empty() {
            "token"
        } else {
            "none"
        }
    }

    fn login(&self, name: &str, password: &str) -> Option<Identity> {
        let user = self.users.iter().find(|u| u.identity.name == name);
        let hash = user.map_or(&self.dummy, |u| &u.hash);
        let ok = block_in_place(|| bcrypt::verify(password, hash)).unwrap_or(false);
        user.filter(|_| ok).map(|u| u.identity.clone())
    }

    fn login_token(&self, token: &str) -> Option<Identity> {
        let ok =
            !self.token.is_empty() && bool::from(token.as_bytes().ct_eq(self.token.as_bytes()));
        ok.then(|| Identity {
            name: "token".into(),
            role: Role::Admin,
            ..Default::default()
        })
    }

    fn save(&self, key: &str, value: impl Serialize) {
        if let Some(s) = &self.settings
            && let Err(e) = s.set(key, json!(value))
        {
            crate::log!("auth: cannot save {key}: {e}");
        }
    }

    fn new_session(&self, identity: Identity) -> String {
        let key = hex::encode(rand::random::<[u8; 32]>());
        let expires = now_ms() + SESSION_TTL.as_millis() as i64;
        let mut kept = self.kept.lock();
        kept.sessions.retain(|_, s| s.expires > now_ms());
        kept.sessions
            .insert(key.clone(), Session { identity, expires });
        self.save(SESSIONS_KEY, &kept.sessions);
        key
    }

    fn session(&self, key: &str) -> Option<Identity> {
        let kept = self.kept.lock();
        let s = kept.sessions.get(key).filter(|s| s.expires > now_ms())?;
        Some(s.identity.clone())
    }

    fn revoke(&self, key: &str) {
        let mut kept = self.kept.lock();
        if kept.sessions.remove(key).is_some() {
            self.save(SESSIONS_KEY, &kept.sessions);
        }
    }

    /// The caller: by session cookie, then basic auth, then a bearer token in
    /// a header or the `token` query parameter.
    fn identify(&self, headers: &HeaderMap, query: &Params) -> Option<Identity> {
        if self.mode() == "none" {
            return Some(Identity {
                role: Role::Admin,
                ..Default::default()
            });
        }
        if let Some(id) = cookie(headers, COOKIE).and_then(|c| self.session(c)) {
            return Some(id);
        }
        let (scheme, value) = header(headers, "authorization")
            .split_once(' ')
            .unwrap_or_default();
        if scheme.eq_ignore_ascii_case("basic") {
            let raw = base64::engine::general_purpose::STANDARD
                .decode(value)
                .ok()?;
            let raw = String::from_utf8(raw).ok()?;
            let (name, password) = raw.split_once(':')?;
            return self.login(name, password);
        }
        let token = match (
            scheme.eq_ignore_ascii_case("bearer"),
            header(headers, "x-auth-token"),
        ) {
            (true, _) => value.trim(),
            (false, "") => query.get("token"),
            (false, t) => t,
        };
        self.login_token(token).or_else(|| self.personal(token))
    }
}

pub async fn require(
    State(app): State<Arc<App>>,
    q: Params,
    mut req: Request,
    next: Next,
) -> Response {
    let Some(id) = app.auth.identify(req.headers(), &q) else {
        return ApiError(StatusCode::UNAUTHORIZED, "authentication required".into())
            .into_response();
    };
    req.extensions_mut().insert(id);
    next.run(req).await
}

/// Lets viewers through on GET and HEAD only: every other method changes
/// something on the NATS side or in the explorer.
pub async fn admin_for_writes(
    Extension(id): Extension<Identity>,
    req: Request,
    next: Next,
) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD) && id.role != Role::Admin {
        let msg = "read-only account: this action needs the admin role";
        return ApiError(StatusCode::FORBIDDEN, msg.into()).into_response();
    }
    next.run(req).await
}

/// GET /api/auth: the mode and who the caller is.
pub async fn info(State(app): State<Arc<App>>, headers: HeaderMap, q: Params) -> ApiResult {
    let id = app.auth.identify(&headers, &q);
    answer(json!({
        "mode": app.auth.mode(),
        "authenticated": id.is_some(),
        "user": id.as_ref().map_or("", |i| &i.name),
        "role": id.as_ref().map_or("", |i| i.role.as_str()),
        "connections": id.as_ref().map(|i| &i.connections).filter(|c| !c.is_empty()),
        "oidc": app.auth.oidc.is_some(),
        // For older clients: a login is needed.
        "required": id.is_none(),
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Login {
    user: String,
    password: String,
    token: String,
}

pub async fn login(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Body(b): Body<Login>,
) -> ApiResult {
    let id = if b.token.is_empty() {
        app.auth.login(&b.user, &b.password)
    } else {
        app.auth.login_token(&b.token)
    };
    let Some(id) = id else {
        return error(StatusCode::UNAUTHORIZED, "wrong credentials");
    };
    Ok(([app.auth.session_cookie(&headers, id.clone())], answer(id)).into_response())
}

impl Auth {
    fn session_cookie(
        &self,
        headers: &HeaderMap,
        id: Identity,
    ) -> (axum::http::HeaderName, String) {
        set_cookie(
            headers,
            COOKIE,
            &self.new_session(id),
            SESSION_TTL.as_secs(),
        )
    }
}

pub async fn logout(State(app): State<Arc<App>>, headers: HeaderMap) -> Response {
    if let Some(key) = cookie(&headers, COOKIE) {
        app.auth.revoke(key);
    }
    (
        StatusCode::NO_CONTENT,
        [set_cookie(&headers, COOKIE, "", 0)],
    )
        .into_response()
}

/// Refuses an account narrowed to some connections when it names another one,
/// and the calls that act on every connection at once. The lists the API
/// answers with are narrowed in their handlers; this is the gate.
pub async fn restrict(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    q: Params,
    req: Request,
    next: Next,
) -> Response {
    if !id.is_restricted() {
        return next.run(req).await;
    }
    let refuse = |msg: String| ApiError(StatusCode::FORBIDDEN, msg).into_response();
    let path = req.uri().path().to_string();
    let mut named = vec![q.conn().to_string()];
    let segments: Vec<_> = path.trim_start_matches('/').splitn(3, '/').collect();
    if let [
        "cluster" | "server" | "monitoring" | "connections",
        conn,
        ..,
    ] = segments[..]
    {
        named.push(
            percent_encoding::percent_decode_str(conn)
                .decode_utf8_lossy()
                .into_owned(),
        );
    }
    let mut req = req;
    match path.as_str() {
        "/disconnect-all" => {
            return refuse(
                "this account may only disconnect its own connections, one at a time".into(),
            );
        }
        "/history/persistence" if req.method() != Method::GET => {
            return refuse(
                "this account may not change what the server records for every connection".into(),
            );
        }
        "/history" if req.method() == Method::DELETE && q.conn().is_empty() => {
            return refuse(
                "this account may only clear the history of its own connections: name one".into(),
            );
        }
        _ if *req.method() != Method::GET
            && !path.starts_with("/streams-restore")
            && !path.starts_with("/objectstore/") =>
        {
            let (parts, body) = req.into_parts();
            let data = match axum::body::to_bytes(body, crate::server::MAX_BODY).await {
                Ok(d) => d,
                Err(e) => {
                    return ApiError(StatusCode::PAYLOAD_TOO_LARGE, e.to_string()).into_response();
                }
            };
            let b = match Named::read(&data) {
                Ok(b) => b,
                Err(e) => return refuse(e),
            };
            if path == "/connect" {
                // A new connection is judged by the name it will have. Whether
                // the id is free for it, the handler asks when it takes it.
                if !id.allows(&b.id, &b.name) {
                    return refuse(format!(
                        "this account may not open a connection named {}",
                        b.name
                    ));
                }
            } else {
                named.push(b.conn_id);
                if path == "/disconnect" {
                    named.push(b.id);
                }
            }
            req = Request::from_parts(parts, data.into());
        }
        _ => {}
    }
    if let Some(conn) = named.iter().find(|c| !c.is_empty() && !app.allows(&id, c)) {
        return refuse(format!("this account may not use the connection {conn}"));
    }
    next.run(req).await
}

/// The connection a write names in its body.
#[derive(Debug, Default, PartialEq)]
struct Named {
    id: String,
    name: String,
    conn_id: String,
}

impl Named {
    /// Reads each field by itself, so nothing else in the body can hide the
    /// connection from the check that the handler would still find. A body
    /// that is no JSON (an upload) names none, and no handler reads one in it.
    fn read(data: &[u8]) -> Result<Self, String> {
        let v: Value = serde_json::from_slice(data).unwrap_or_default();
        let field = |key: &str| match &v[key] {
            Value::Null => Ok(String::new()),
            Value::String(s) => Ok(s.clone()),
            _ => Err(format!("{key} must be a string")),
        };
        Ok(Named {
            id: field("id")?,
            name: field("name")?,
            conn_id: field("connId")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_file() {
        let hash = bcrypt::hash("pw", 4).unwrap();
        let text = format!("# comment\n\nann:Admin:{hash}\nbob: viewer :{hash}:plant-*, lab\n");
        let users = parse_users(&text).unwrap();
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].identity.role, Role::Admin);
        assert_eq!(users[1].identity.connections, ["plant-*", "lab"]);
        for (bad, why) in [
            ("ann:admin", "want name"),
            (&format!("ann:root:{hash}"), "not admin or viewer"),
            ("ann:admin:plain", "not a bcrypt hash"),
            (&format!("a:admin:{hash}\na:admin:{hash}"), "listed twice"),
            (&format!("a:viewer:{hash}:[x"), "connection pattern"),
        ] {
            assert!(parse_users(bad).unwrap_err().contains(why), "{bad}");
        }
    }

    #[test]
    fn nothing_hides_the_connection_in_a_body() {
        let conn = |body: &str| Named::read(body.as_bytes()).map(|n| n.conn_id);
        for body in [
            r#"{"connId":"prod"}"#,
            r#"{"connId":"prod","name":null}"#,
            r#"{"connId":"lab","connId":"prod"}"#,
        ] {
            assert_eq!(conn(body).as_deref(), Ok("prod"), "{body}");
        }
        assert!(
            conn(r#"{"connId":["prod"]}"#).is_err() && conn(r#"{"connId":"a","id":1}"#).is_err()
        );
        assert_eq!(conn("--boundary").as_deref(), Ok(""));
    }

    #[test]
    fn connection_patterns() {
        for (p, s, want) in [
            ("plant-*", "plant-1", true),
            ("plant-*", "lab", false),
            ("*", "", true),
            ("*", "a/b", false),
            ("a?c", "abc", true),
            ("[a-c]x", "bx", true),
            ("[^a-c]x", "bx", false),
            (r"a\*", "a*", true),
            (r"a\*", "ab", false),
        ] {
            assert_eq!(glob(p, s), want, "{p} {s}");
            assert!(valid_glob(p));
        }
        assert!(!valid_glob("[") && !valid_glob("[]") && !valid_glob("a\\"));
        let id = Identity {
            connections: vec!["plant-*".into()],
            ..Default::default()
        };
        assert!(id.allows("x1", "plant-2") && !id.allows("x1", "lab"));
        assert!(Identity::default().allows("x", ""));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sessions_tokens_and_callers() {
        let dir = tempfile::tempdir().unwrap();
        let open = || {
            let secrets = crate::settings::secret_store(dir.path(), false);
            Some(Arc::new(Settings::open(dir.path(), secrets).unwrap()))
        };
        let users =
            || parse_users(&format!("ann:viewer:{}", bcrypt::hash("pw", 4).unwrap())).unwrap();
        let auth = Auth::new("shared".into(), users(), None, open());
        assert_eq!(auth.mode(), "users");
        assert!(auth.login("ann", "wrong").is_none() && auth.login("eve", "dummy").is_none());
        let key = auth.new_session(auth.login("ann", "pw").unwrap());
        let (plain, token) = auth
            .create_token("ci", Role::Admin, vec!["lab".into()])
            .unwrap();

        // Both survive a restart.
        let auth = Auth::new("shared".into(), users(), None, open());
        let who = |name: &'static str, value: &str, query: &str| {
            let headers = HeaderMap::from_iter([(name.parse().unwrap(), value.parse().unwrap())]);
            auth.identify(&headers, &Params::parse(Some(query)))
                .map(|id| id.name)
        };
        assert_eq!(
            who("cookie", &format!("a=b; ne_session={key}"), "").as_deref(),
            Some("ann")
        );
        assert_eq!(
            who("authorization", "Bearer shared", "").as_deref(),
            Some("token")
        );
        assert_eq!(who("x-auth-token", "shared", "").as_deref(), Some("token"));
        assert_eq!(who("x-other", "", "token=shared").as_deref(), Some("token"));
        assert_eq!(
            who("authorization", "Basic YW5uOnB3", "").as_deref(),
            Some("ann")
        );
        assert_eq!(
            who("authorization", &format!("bearer {plain}"), "").as_deref(),
            Some("token:ci")
        );
        assert_eq!(who("authorization", "Bearer ne_nope", ""), None);
        assert_eq!(who("x-other", "", ""), None);
        assert!(auth.delete_token(&token.id) && !auth.delete_token(&token.id));
        assert_eq!(who("authorization", &format!("Bearer {plain}"), ""), None);
        auth.revoke(&key);
        assert_eq!(who("cookie", &format!("ne_session={key}"), ""), None);
        assert!(
            Auth::new(String::new(), Vec::new(), None, None)
                .identify(&HeaderMap::new(), &Params::default())
                .is_some()
        );
    }
}
