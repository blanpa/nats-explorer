//! The NATS connections of the explorer. Every saved connection opens up to
//! three: one for the API, one for the subscriptions, and one for the system
//! account when credentials for it are given.

mod drop;
mod log;
pub use log::{redact_url, scrub, scrubber};
mod policy;
mod ssh;
mod store;
mod tls;

use serde::{Deserialize, Deserializer, Serialize};

pub use drop::{Drop, HTTP, monitoring_base};
pub use ssh::SshConfig;
pub use store::{Managed, Store, is_connected, reconnects, round_trip};

/// Reads `null` as the default: the browser sends it for empty lists.
pub fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub id: String,
    pub name: String,
    #[serde(deserialize_with = "null_default")]
    pub servers: Vec<String>,
    pub auth_method: String,
    pub token: String,
    pub user: String,
    pub pass: String,
    pub nkey_seed: String,
    /// The content of a .creds file, not a path.
    pub creds: String,
    pub tls: bool,
    pub tls_ca: String,
    pub tls_cert: String,
    pub tls_key: String,
    pub tls_insecure: bool,
    /// TLS before the server's INFO, for servers with handshake_first.
    pub tls_first: bool,
    #[serde(deserialize_with = "null_default")]
    pub subscriptions: Vec<String>,
    pub monitoring_port: u16,
    pub monitoring_url: String,
    /// Routes JetStream API calls to a domain; the prefix wins when set.
    pub js_domain: String,
    pub js_api_prefix: String,
    pub ssh: Option<SshConfig>,
    /// Keeps trying a server that cannot be reached at the first attempt,
    /// for connections opened at start.
    #[serde(skip)]
    pub retry: bool,
    pub sys_auth_method: String,
    pub sys_token: String,
    pub sys_user: String,
    pub sys_pass: String,
    pub sys_nkey_seed: String,
    pub sys_creds: String,
}

/// What the browser sees of a connection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Status {
    pub id: String,
    pub name: String,
    pub connected: bool,
    pub reconnecting: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub server: String,
    pub color: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub servers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subscriptions: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub js_domain: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub js_api_prefix: String,
    pub sys_account: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub sys_error: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    pub reconnects: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_drop: Option<Drop>,
    #[serde(skip_serializing_if = "is_zero")]
    pub slow_consumer_drops: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub live_reconnecting: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub live_reconnects: u64,
    /// Why the subscriptions share the API's connection, when they do.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub live_error: String,
    /// How long the live connection still waits before it tries again. A
    /// duration: the browser's clock need not agree with the server's.
    #[serde(skip_serializing_if = "is_zero")]
    pub live_pause_ms: u64,
    #[serde(skip_serializing_if = "is_zero")]
    pub live_flaps: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<LinkStatus>,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub connected_at: i64,
    /// An imported support bundle: recorded messages, no server.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub bundle: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub ssh: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub ssh_host_key: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}
fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// One of the NATS connections behind a connection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LinkStatus {
    /// api, live or system.
    pub name: String,
    pub connected: bool,
    pub reconnecting: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub server: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub cid: u64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub since: i64,
    pub reconnects: u64,
}
