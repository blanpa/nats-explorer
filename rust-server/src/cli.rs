//! The commands beside the server: `hash-password` for the users file, and
//! `run`, which sends the templates of an exported collection the way the
//! Requests module does and judges them, so the same checks can fail a build.

use std::collections::BTreeMap;
use std::io::Read;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use serde::{Deserialize, Serialize};

use crate::connection::{Config, Store, null_default, redact_url};
use crate::handlers::publish::Publish;
use crate::handlers::run::{Expect, Run, Spec, Summary};

/// Exit codes: a template failed, or nothing could be run.
const FAILED: i32 = 1;
const USAGE: i32 = 2;

pub fn hash_password(args: &[String]) -> Result<(), String> {
    let password = match args.first() {
        Some(p) => p.clone(),
        None => {
            eprint!("Password: ");
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .map_err(|e| format!("read password: {e}"))?;
            line.trim_end_matches(['\r', '\n']).into()
        }
    };
    if password.is_empty() {
        return Err("empty password".into());
    }
    println!("{}", crate::auth::hash_password(&password)?);
    Ok(())
}

/// A flag that takes a value: its name, the variable behind it, and its help.
const FLAGS: [(&str, &str, &str); 11] = [
    ("server", "NATS_URL", "NATS server URL(s), comma separated"),
    ("user", "NATS_USER", "user name"),
    ("password", "NATS_PASSWORD", "password"),
    ("token", "NATS_TOKEN", "token"),
    ("creds", "NATS_CREDS", "credentials file"),
    ("nkey", "NATS_NKEY", "NKey seed file"),
    ("tls-ca", "NATS_CA", "CA certificate file"),
    ("tls-cert", "NATS_CERT", "client certificate file"),
    ("tls-key", "NATS_KEY", "client key file"),
    (
        "only",
        "",
        "run only the templates whose name contains this",
    ),
    (
        "json",
        "",
        "write every result as JSON to this file ('-' for stdout)",
    ),
];

#[derive(Debug, Default)]
struct Options {
    values: BTreeMap<&'static str, String>,
    quiet: bool,
    file: String,
}

impl Options {
    /// Takes -flag value, -flag=value and the same with two dashes.
    fn parse(args: &[String], env: impl Fn(&str) -> String) -> Result<Self, String> {
        let from_env = |(name, var, _): &(&'static str, &str, &str)| (*name, env(var));
        let mut o = Options {
            values: FLAGS
                .iter()
                .filter(|f| !f.1.is_empty())
                .map(from_env)
                .collect(),
            ..Default::default()
        };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let flag = arg
                .strip_prefix("--")
                .or(arg.strip_prefix('-'))
                .filter(|f| !f.is_empty());
            let Some(flag) = flag else {
                if !o.file.is_empty() {
                    return Err("one collection at a time".into());
                }
                o.file = arg.clone();
                continue;
            };
            let (name, value) = match flag.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (flag, None),
            };
            if name == "quiet" {
                o.quiet = value.is_none_or(|v| v != "false");
                continue;
            }
            let known = FLAGS.iter().find(|f| f.0 == name);
            let (name, ..) = known.ok_or_else(|| format!("unknown flag {arg}"))?;
            let value = value.or_else(|| args.next().cloned());
            o.values
                .insert(name, value.ok_or_else(|| format!("{arg} needs a value"))?);
        }
        if o.file.is_empty() {
            return Err("name a collection".into());
        }
        Ok(o)
    }

    fn get(&self, name: &str) -> &str {
        self.values.get(name).map_or("", String::as_str)
    }

    fn connection(&self) -> Result<Config, String> {
        let read = |name: &str| match self.get(name) {
            "" => Ok(String::new()),
            path => std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}")),
        };
        let given = |name: &str| !self.get(name).is_empty();
        let method = [
            ("creds", "jwt"),
            ("nkey", "nkey"),
            ("token", "token"),
            ("user", "userpass"),
        ];
        let method = method
            .iter()
            .find(|(flag, _)| given(flag))
            .map_or("none", |(_, m)| m);
        let seed = read("nkey")?;
        let seed = seed
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with('S'))
            .unwrap_or("");
        let server = if given("server") {
            self.get("server")
        } else {
            "nats://127.0.0.1:4222"
        };
        Ok(Config {
            id: "run".into(),
            name: "nats-explorer run".into(),
            servers: crate::auth::split_list(server),
            auth_method: method.into(),
            token: self.get("token").into(),
            user: self.get("user").into(),
            pass: self.get("password").into(),
            nkey_seed: seed.into(),
            creds: read("creds")?,
            tls_ca: read("tls-ca")?,
            tls_cert: read("tls-cert")?,
            tls_key: read("tls-key")?,
            ..Default::default()
        })
    }
}

/// One template of an exported collection.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Item {
    name: String,
    mode: String,
    subject: String,
    payload: String,
    format: String,
    #[serde(deserialize_with = "null_default")]
    headers: Vec<Header>,
    timeout: i64,
    count: i64,
    concurrency: i64,
    interval_ms: i64,
    expect: Option<Expect>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Header {
    key: String,
    value: String,
}

/// Reads the export, or a bare list of templates.
fn parse_collection(data: &[u8]) -> Result<Vec<Item>, String> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Collection {
        Export { items: Vec<Item> },
        List(Vec<Item>),
    }
    match serde_json::from_slice(data) {
        Ok(Collection::Export { items } | Collection::List(items)) => Ok(items),
        Err(_) => {
            Err("not a collection: expected {\"items\": [...]} or a list of templates".into())
        }
    }
}

impl Item {
    /// Hex and base64 become bytes here, as the browser makes them.
    fn spec(&self) -> Result<Spec, String> {
        let (payload, payload_type) = match self.format.as_str() {
            "hex" => {
                let digits = self
                    .payload
                    .replace("0x", "")
                    .replace([' ', '\n', '\t', ':'], "");
                let bytes = hex::decode(digits).map_err(|e| format!("hex payload: {e}"))?;
                (BASE64_STANDARD.encode(bytes), "binary")
            }
            "base64" => {
                let clean: String = self.payload.split_whitespace().collect();
                BASE64_STANDARD
                    .decode(&clean)
                    .map_err(|e| format!("base64 payload: {e}"))?;
                (clean, "binary")
            }
            "protobuf" => {
                return Err(
                    "a protobuf payload is encoded with the browser's decoder rules; run it from the module".into(),
                );
            }
            _ => (self.payload.clone(), ""),
        };
        let mut headers: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for h in self.headers.iter().filter(|h| !h.key.trim().is_empty()) {
            headers
                .entry(h.key.trim().into())
                .or_default()
                .push(h.value.clone());
        }
        Run {
            message: Publish {
                subject: self.subject.trim().into(),
                payload,
                payload_type: payload_type.into(),
                headers,
                timeout: self.timeout,
                expect: self.expect.clone(),
                ..Default::default()
            },
            mode: self.mode.clone(),
            count: self.count,
            concurrency: self.concurrency,
            interval_ms: self.interval_ms,
        }
        .spec()
    }
}

#[derive(Serialize)]
struct Outcome {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Summary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Outcome {
    fn passed(&self) -> bool {
        self.result.as_ref().is_some_and(|r| r.verdict.passed)
    }

    /// One line, and the reasons below it.
    fn report(&self) -> String {
        let Some(r) = &self.result else {
            return format!(
                "FAIL  {:<32} {}",
                self.name,
                self.error.as_deref().unwrap_or("")
            );
        };
        let status = if self.passed() { "PASS" } else { "FAIL" };
        let mut line = format!(
            "{status}  {:<32} {} sent, {} ok, {} errors",
            self.name, r.sent, r.ok, r.errors
        );
        if let Some(l) = &r.latency {
            line += &format!(", p95 {:.1} ms", l.p95);
        }
        for reason in &r.verdict.reasons {
            line += &format!("\n      {reason}");
        }
        line
    }
}

fn usage(problem: &str) -> i32 {
    eprintln!("{problem}\n\nUsage: nats-explorer run [flags] collection.json\n");
    eprintln!(
        "Runs the request templates of a collection exported from the Requests module and judges each one. Exit code 1 when a template fails.\n"
    );
    for (name, var, help) in FLAGS {
        let var = if var.is_empty() {
            String::new()
        } else {
            format!(" ({var})")
        };
        eprintln!("  -{name:<10} {help}{var}");
    }
    eprintln!("  -{:<10} print only the failures", "quiet");
    USAGE
}

/// Returns the exit code.
pub async fn run(args: &[String]) -> i32 {
    let options = match Options::parse(args, |v| std::env::var(v).unwrap_or_default()) {
        Ok(o) => o,
        Err(e) => return usage(&e),
    };
    run_collection(&options).await.unwrap_or_else(|e| {
        eprintln!("{e}");
        USAGE
    })
}

async fn run_collection(o: &Options) -> Result<i32, String> {
    let at = |e: String| format!("{}: {e}", o.file);
    let data = if o.file == "-" {
        let mut data = Vec::new();
        std::io::stdin().read_to_end(&mut data).map(|_| data)
    } else {
        std::fs::read(&o.file)
    };
    let mut items = parse_collection(&data.map_err(|e| at(e.to_string()))?).map_err(at)?;
    let only = o.get("only").to_lowercase();
    items.retain(|i| i.name.to_lowercase().contains(&only));
    if items.is_empty() {
        return Err("nothing to run".into());
    }

    let config = o.connection()?;
    let servers = config
        .servers
        .iter()
        .map(|s| redact_url(s))
        .collect::<Vec<_>>()
        .join(",");
    let store = Store::new();
    let connected = store.connect(config).await;
    connected.map_err(|e| format!("connect {servers}: {}", e.message))?;
    let client = store.client("run")?;
    let mut outcomes = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let name = match item.name.as_str() {
            "" => format!("#{} {}", i + 1, item.subject),
            n => n.into(),
        };
        let (result, error) = match item.spec() {
            Ok(spec) => (Some(spec.execute(&client).await), None),
            Err(e) => (None, Some(e)),
        };
        let outcome = Outcome {
            name,
            result,
            error,
        };
        if !(o.quiet && outcome.passed()) {
            println!("{}", outcome.report());
        }
        outcomes.push(outcome);
    }
    store.disconnect_all();

    let json = || serde_json::to_string_pretty(&outcomes).map_err(|e| e.to_string());
    match o.get("json") {
        "" => {}
        "-" => println!("{}", json()?),
        file => std::fs::write(file, json()?).map_err(|e| format!("{file}: {e}"))?,
    }
    let passed = outcomes.iter().filter(|o| o.passed()).count();
    println!("{passed} of {} passed", outcomes.len());
    Ok(if passed < outcomes.len() { FAILED } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags() {
        let parse = |args: &[&str]| {
            let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
            Options::parse(&args, |v| {
                if v == "NATS_USER" {
                    "env".into()
                } else {
                    String::new()
                }
            })
        };
        let o = parse(&["-server", "a:1", "--token=t", "-quiet", "c.json"]).unwrap();
        assert_eq!(
            (o.get("server"), o.get("token"), o.get("user")),
            ("a:1", "t", "env")
        );
        assert!(o.quiet && o.file == "c.json");
        assert_eq!(o.connection().unwrap().auth_method, "token");
        for bad in [&["-nope", "c"][..], &["-server"], &[], &["a", "b"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn collections() {
        let export = br#"{"format":1,"items":[{"name":"a","subject":" s ","headers":[{"key":"X","value":"1"}]}]}"#;
        let items = parse_collection(export).unwrap();
        let sent = items[0].spec().unwrap().template.fill(1);
        assert_eq!(
            (
                sent.subject.as_str(),
                sent.headers.get("X").unwrap().as_str()
            ),
            ("s", "1")
        );
        assert_eq!(
            parse_collection(br#"[{"name":"a"},{"name":"b"}]"#)
                .unwrap()
                .len(),
            2
        );
        assert!(parse_collection(br#"{"x":1}"#).is_err());
    }

    #[test]
    fn payload_formats() {
        let payload = |format: &str, payload: &str| {
            let item = Item {
                subject: "s".into(),
                format: format.into(),
                payload: payload.into(),
                ..Default::default()
            };
            item.spec().map(|s| s.template.fill(1).payload.to_vec())
        };
        assert_eq!(payload("hex", "0x01 ff:0a").unwrap(), [1, 255, 10]);
        assert_eq!(payload("base64", "AQ\n==").unwrap(), [1]);
        assert_eq!(payload("text", "{{i}}").unwrap(), b"1");
        for bad in [("hex", "xyz"), ("base64", "!"), ("protobuf", "{}")] {
            assert!(payload(bad.0, bad.1).is_err(), "{bad:?}");
        }
    }
}
