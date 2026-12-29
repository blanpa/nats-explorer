//! The configuration, from the environment. A value that cannot be used stops
//! the start: carrying on without it would hide the mistake.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::alerts::notify::Smtp;
use crate::auth::{User, oidc, parse_users, split_list};
use crate::history::DEFAULT_MAX_BYTES;
use crate::history::persistence::{
    DEFAULT_RETENTION, MAX_QUEUE_BYTES, MIN_MAX_BYTES, MIN_QUEUE_BYTES,
};
use crate::settings::{Settings, secret_store};
use crate::update::Updater;
use crate::{filter, godur};

#[derive(Default)]
pub struct Config {
    pub port: u16,
    /// The one address to listen on; empty means every interface.
    pub bind_addr: String,
    pub public_path: Option<PathBuf>,
    /// "" or a prefix with a leading slash, for a proxy that keeps it.
    pub base_path: String,
    pub auth_token: String,
    pub users: Vec<User>,
    pub oidc: Option<oidc::Config>,
    pub settings: Option<Arc<Settings>>,
    pub contexts_dir: Option<PathBuf>,
    pub smtp: Smtp,
    pub source_url: String,
    pub history_bytes: usize,
    pub history: HistoryDb,
    /// Replaces the desktop app with the newest release; none for a server.
    pub updater: Option<Arc<Updater>>,
    /// Saved connections to open at start besides the flagged ones: those the
    /// desktop app had open when it restarted for an update.
    pub reopen: Vec<String>,
}

/// The database behind the history.
#[derive(Default)]
pub struct HistoryDb {
    /// Empty: there is nowhere to put one.
    pub path: String,
    /// HISTORY_DB chose the path, so the UI only reports it.
    pub managed: bool,
    /// Whether it records until someone chooses in the UI.
    pub on: bool,
    pub retention: Duration,
    pub full_text: bool,
    pub filter: String,
    pub queue_bytes: i64,
    pub max_bytes: i64,
}

/// "nats/" becomes "/nats", nothing stays nothing.
fn normalize_base(p: &str) -> String {
    match p.trim().trim_matches('/') {
        "" => String::new(),
        p => format!("/{p}"),
    }
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::read(|name| std::env::var(name).unwrap_or_default())
    }

    fn read(var: impl Fn(&str) -> String) -> Result<Self, String> {
        let path = |name: &str| Some(var(name)).filter(|v| !v.is_empty()).map(PathBuf::from);
        let size = |name: &str, valid: &dyn Fn(i64) -> bool, want: String| match var(name).as_str()
        {
            "" => Ok(0),
            v => {
                let n = v.parse().ok().filter(|n| valid(*n));
                n.ok_or_else(|| format!("{name}: {v:?} is not a size {want}"))
            }
        };
        let port = match var("PORT").as_str() {
            "" => 3002,
            p => p
                .parse()
                .map_err(|_| format!("PORT: {p:?} is not a port"))?,
        };
        let users = match path("AUTH_USERS") {
            None => Vec::new(),
            Some(p) => {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| format!("AUTH_USERS: {}: {e}", p.display()))?;
                let users = parse_users(&text).map_err(|e| format!("AUTH_USERS: {e}"))?;
                // An empty file would otherwise leave the server open.
                if users.is_empty() {
                    return Err(format!("AUTH_USERS: {} names no users", p.display()));
                }
                users
            }
        };
        let base_path = normalize_base(&var("BASE_PATH"));
        let oidc = match var("OIDC_ISSUER") {
            i if i.is_empty() => None,
            issuer => {
                let client_id = var("OIDC_CLIENT_ID");
                if client_id.is_empty() {
                    return Err("OIDC_ISSUER is set, OIDC_CLIENT_ID is not".into());
                }
                Some(oidc::Config {
                    issuer,
                    client_id,
                    client_secret: var("OIDC_CLIENT_SECRET"),
                    redirect_url: var("OIDC_REDIRECT_URL"),
                    role_claim: var("OIDC_ROLE_CLAIM"),
                    admin_values: split_list(&var("OIDC_ADMIN_VALUES")),
                    allowed_values: split_list(&var("OIDC_ALLOWED_VALUES")),
                    connections_claim: var("OIDC_CONNECTIONS_CLAIM"),
                    base_path: base_path.clone(),
                })
            }
        };
        let settings = match path("STORAGE_DIR") {
            None => None,
            Some(dir) => {
                let secrets = secret_store(&dir, var("NO_KEYRING").is_empty());
                let s = Settings::open(&dir, secrets).map_err(|e| format!("settings: {e}"))?;
                crate::log!(
                    "UI settings stored in {} (secrets: {})",
                    s.path().display(),
                    s.secrets_name()
                );
                Some(Arc::new(s))
            }
        };

        // "0" keeps every message.
        let retention = match var("HISTORY_RETENTION").as_str() {
            "" => DEFAULT_RETENTION,
            r => godur::parse(r)
                .ok_or_else(|| format!("HISTORY_RETENTION: {r:?} is not a duration"))?,
        };
        let filter = var("HISTORY_FILTER");
        filter::compile_opt(&filter).map_err(|e| format!("HISTORY_FILTER: {e}"))?;
        let queue = MIN_QUEUE_BYTES..=MAX_QUEUE_BYTES;
        let between = format!("between {MIN_QUEUE_BYTES} and {MAX_QUEUE_BYTES}");
        let min_mb = MIN_MAX_BYTES >> 20;
        let at_least = format!("of at least {min_mb} MB, or 0 for none");
        let capped = |n: i64| n == 0 || (min_mb..=i64::MAX >> 20).contains(&n);
        let managed = !var("HISTORY_DB").is_empty();
        let history = HistoryDb {
            // A server with a directory of its own has a place for one.
            path: match &settings {
                Some(s) if !managed => s.dir().join("history.db").to_string_lossy().into(),
                _ => var("HISTORY_DB"),
            },
            managed,
            on: managed,
            retention,
            full_text: var("HISTORY_FTS") != "0",
            filter,
            queue_bytes: size("HISTORY_QUEUE_BYTES", &|n| queue.contains(&n), between)?,
            max_bytes: size("HISTORY_MAX_MB", &capped, at_least)? << 20,
        };
        let mb = var("HISTORY_MB").parse::<usize>().ok().filter(|n| *n > 0);
        let smtp_from = var("SMTP_FROM");
        Ok(Config {
            port,
            bind_addr: var("BIND_ADDR"),
            public_path: path("PUBLIC_PATH"),
            base_path,
            auth_token: var("AUTH_TOKEN"),
            users,
            oidc,
            settings,
            contexts_dir: path("NATS_CONTEXTS_DIR"),
            smtp: Smtp {
                host: var("SMTP_HOST"),
                port: var("SMTP_PORT").parse().unwrap_or(0),
                user: var("SMTP_USER"),
                pass: var("SMTP_PASS"),
                from: if smtp_from.is_empty() {
                    var("SMTP_USER")
                } else {
                    smtp_from
                },
            },
            source_url: var("SOURCE_URL"),
            history_bytes: mb.map_or(DEFAULT_MAX_BYTES, |n| n.saturating_mul(1 << 20)),
            history,
            updater: None,
            reopen: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(vars: &[(&str, &str)]) -> Result<Config, String> {
        let find = |name: &str| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        };
        Config::read(|name| find(name).unwrap_or_default())
    }

    #[test]
    fn defaults_and_values() {
        let c = read(&[]).unwrap();
        assert_eq!(
            (c.port, c.base_path.as_str(), c.history_bytes),
            (3002, "", DEFAULT_MAX_BYTES)
        );
        assert!(c.history.full_text && !c.history.managed && c.history.path.is_empty());
        let c = read(&[
            ("BASE_PATH", "nats/"),
            ("HISTORY_RETENTION", "0"),
            ("HISTORY_MAX_MB", "16"),
        ])
        .unwrap();
        assert_eq!(
            (c.base_path.as_str(), c.history.max_bytes),
            ("/nats", 16 << 20)
        );
        assert!(c.history.retention.is_zero());
    }

    #[test]
    fn mistakes_stop_the_start() {
        for (name, value) in [
            ("PORT", "x"),
            ("HISTORY_RETENTION", "soon"),
            ("HISTORY_FILTER", "size >"),
            ("HISTORY_QUEUE_BYTES", "1"),
            ("HISTORY_MAX_MB", "1"),
            ("OIDC_ISSUER", "https://x"),
            ("AUTH_USERS", "/nowhere"),
        ] {
            let err = read(&[(name, value)]).err().unwrap_or_default();
            assert!(err.contains(name), "{name}: {err}");
        }
    }
}
