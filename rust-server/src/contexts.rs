//! The nats CLI keeps its connections as contexts, one JSON file each. The
//! connection dialog offers those of NATS_CONTEXTS_DIR. Without that opt-in
//! a server offers nothing: a context can name any file to be read.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::State;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::http::{ApiResult, internal, json as answer};
use crate::server::App;

#[derive(Deserialize, Default)]
#[serde(default)]
struct CliContext {
    description: String,
    url: String,
    token: String,
    user: String,
    password: String,
    creds: String,
    nkey: String,
    cert: String,
    key: String,
    ca: String,
    jetstream_domain: String,
    jetstream_api_prefix: String,
    user_jwt: String,
    user_seed: String,
    tls_first: bool,
}

/// The fields of a saved connection, filled from a context.
#[derive(Debug, Serialize, Default)]
#[serde(rename_all = "camelCase")]
struct Imported {
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    description: String,
    servers: Vec<String>,
    auth_method: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    token: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    user: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pass: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    nkey_seed: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    creds: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    tls: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    tls_ca: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    tls_cert: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    tls_key: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    tls_first: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    js_domain: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    js_api_prefix: String,
    /// What could not be read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    problems: Vec<String>,
}

pub async fn list(State(app): State<Arc<App>>) -> ApiResult {
    let Some(dir) = &app.cfg.contexts_dir else {
        return answer(json!({ "available": false, "contexts": [] }));
    };
    let contexts = tokio::task::block_in_place(|| read_dir(dir)).map_err(internal)?;
    answer(json!({ "available": true, "dir": dir, "contexts": contexts }))
}

fn read_dir(dir: &PathBuf) -> std::io::Result<Vec<Imported>> {
    let entries = match std::fs::read_dir(dir) {
        // No directory is no contexts: the CLI was never used here.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let context = |path: PathBuf| {
        path.extension().filter(|e| *e == "json")?;
        let c = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
        Some(import(path.file_stem()?.to_string_lossy().into(), c, dir))
    };
    let mut out: Vec<_> = entries.filter_map(|e| context(e.ok()?.path())).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Files a context names are read relative to the directory, which is where
/// the CLI puts a credentials file it copied in.
fn import(name: String, c: CliContext, dir: &Path) -> Imported {
    let mut out = Imported {
        name,
        description: c.description,
        auth_method: "none",
        js_domain: c.jetstream_domain,
        js_api_prefix: c.jetstream_api_prefix,
        tls_first: c.tls_first,
        ..Default::default()
    };
    let url = if c.url.trim().is_empty() {
        "nats://localhost:4222"
    } else {
        &c.url
    };
    out.servers = crate::auth::split_list(url);
    out.tls = out
        .servers
        .iter()
        .any(|s| s.starts_with("tls://") || s.starts_with("wss://"));

    let mut problems = Vec::new();
    let mut read = |path: &str, what: &str| {
        if path.is_empty() {
            return String::new();
        }
        std::fs::read_to_string(dir.join(path)).unwrap_or_else(|e| {
            problems.push(format!("{what}: {path}: {e}"));
            String::new()
        })
    };
    if !c.creds.is_empty() {
        out.creds = read(&c.creds, "credentials file");
    } else if !c.user_jwt.is_empty() && !c.user_seed.is_empty() {
        out.creds = format!(
            "-----BEGIN NATS USER JWT-----\n{}\n------END NATS USER JWT------\n\n-----BEGIN USER NKEY SEED-----\n{}\n------END USER NKEY SEED------\n",
            c.user_jwt, c.user_seed
        );
    } else if !c.nkey.is_empty() {
        // The seed alone, or the commented form of the CLI.
        let content = read(&c.nkey, "nkey seed file");
        let seed = content.lines().map(str::trim).find(|l| l.starts_with("SU"));
        out.nkey_seed = seed.unwrap_or_default().into();
    } else if !c.token.is_empty() {
        out.token = c.token;
    } else if !c.user.is_empty() {
        (out.user, out.pass) = (c.user, c.password);
    }
    out.tls_ca = read(&c.ca, "CA certificate");
    if !c.cert.is_empty() {
        out.tls_cert = read(&c.cert, "client certificate");
        out.tls_key = read(&c.key, "client key");
    }
    if !c.nkey.is_empty() && out.nkey_seed.is_empty() && out.creds.is_empty() && problems.is_empty()
    {
        problems.push("nkey seed file: no seed in it".into());
    }
    out.problems = problems;
    out.tls |= !out.tls_ca.is_empty() || !out.tls_cert.is_empty();
    out.auth_method = match () {
        _ if !out.creds.is_empty() => "jwt",
        _ if !out.nkey_seed.is_empty() => "nkey",
        _ if !out.token.is_empty() => "token",
        _ if !out.user.is_empty() => "userpass",
        _ => "none",
    };
    out
}
