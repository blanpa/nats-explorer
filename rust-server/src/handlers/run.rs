//! Repeating a publish or request, with a summary instead of every reply. The
//! endpoint and the command line both come here, so a collection run in CI
//! measures exactly what the UI shows.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use async_nats::{Client, HeaderMap, Message};
use axum::extract::State;
use base64::Engine;
use parking_lot::Mutex;
use regex::{Captures, Regex};
use serde::{Deserialize, Serialize};

use super::jetstream::request_error;
use super::publish::{Outgoing, Publish, flush, reply_timeout};
use crate::filter::{self, Program};
use crate::http::{ApiResult, Body, Params, bad_request, json as answer};
use crate::message::{Kind, Record, encode_payload, now_ms};
use crate::server::App;

const MAX_COUNT: usize = 10_000;
const MAX_CONCURRENCY: usize = 64;
const MAX_DURATION: Duration = Duration::from_secs(120);
const MAX_INTERVAL: Duration = Duration::from_secs(10);
const SAMPLES: usize = 5;

/// What the replies have to live up to.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Expect {
    /// An expression every reply must satisfy.
    pub expr: String,
    /// Bounds the p95 of a run, or the one reply of a request.
    pub max_latency_ms: f64,
}

pub struct Judge {
    pub expect: Expect,
    program: Option<Arc<Program>>,
}

impl Judge {
    pub fn new(expect: Expect) -> Result<Self, String> {
        let program =
            filter::compile_opt(expect.expr.trim()).map_err(|e| format!("expect: {e}"))?;
        Ok(Judge { expect, program })
    }

    pub fn accepts(&self, reply: &Message) -> bool {
        let matches = |p: &Arc<Program>| p.matches(&Record::from_nats(reply, 0, now_ms()));
        self.program.as_ref().is_none_or(matches)
    }
}

#[derive(Debug, Serialize)]
pub struct Verdict {
    pub passed: bool,
    pub checked: usize,
    pub failed: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

enum Payload {
    Text(String),
    /// Sent as it is: a {{uuid}} inside encoded bytes is no placeholder.
    Bytes(bytes::Bytes),
}

/// A message whose subject, text payload and header values may contain {{i}},
/// {{ts}}, {{uuid}} and {{rand:MIN-MAX}}.
pub struct Template {
    subject: String,
    payload: Payload,
    headers: BTreeMap<String, Vec<String>>,
}

impl Template {
    pub fn new(
        subject: &str,
        payload: &str,
        payload_type: &str,
        headers: &BTreeMap<String, Vec<String>>,
    ) -> Result<Self, String> {
        let payload = if payload_type == "binary" {
            let data = base64::engine::general_purpose::STANDARD.decode(payload);
            Payload::Bytes(
                data.map_err(|e| format!("payload is not base64: {e}"))?
                    .into(),
            )
        } else {
            Payload::Text(payload.into())
        };
        // The library refuses these by panicking.
        for (name, values) in headers {
            let bad_name =
                name.is_empty() || name.contains(|c: char| c == ':' || !c.is_ascii_graphic());
            if bad_name || values.iter().any(|v| v.contains(['\r', '\n'])) {
                return Err(format!("header {name:?} is not valid"));
            }
        }
        Ok(Template {
            subject: subject.into(),
            payload,
            headers: headers.clone(),
        })
    }

    /// The i-th message, counted from 1.
    pub fn fill(&self, i: usize) -> Outgoing {
        let mut headers = HeaderMap::new();
        for (name, values) in &self.headers {
            for v in values {
                headers.append(name.as_str(), expand(v, i).as_str());
            }
        }
        Outgoing {
            subject: expand(&self.subject, i),
            payload: match &self.payload {
                Payload::Text(s) => expand(s, i).into(),
                Payload::Bytes(b) => b.clone(),
            },
            headers,
        }
    }
}

fn expand(s: &str, i: usize) -> String {
    static VAR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\{\{\s*(?:(i)|(ts)|(uuid)|rand:(-?\d+)-(-?\d+))\s*\}\}")
            .expect("a constant pattern")
    });
    let value = |c: &Captures| {
        if c.get(1).is_some() {
            i.to_string()
        } else if c.get(2).is_some() {
            now_ms().to_string()
        } else if c.get(3).is_some() {
            uuid()
        } else {
            let [lo, hi] = [4, 5].map(|g| c[g].parse::<i64>().unwrap_or_default());
            rand::random_range(lo.min(hi)..=lo.max(hi)).to_string()
        }
    };
    VAR.replace_all(s, value).into_owned()
}

/// A random (version 4) UUID.
fn uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h = hex::encode(b);
    [&h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..]].join("-")
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Publish,
    Request,
}

/// A repeated send, within its limits.
pub struct Spec {
    pub mode: Mode,
    pub template: Template,
    pub timeout: Duration,
    pub count: usize,
    pub concurrency: usize,
    pub interval: Duration,
    pub judge: Judge,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Run {
    #[serde(flatten)]
    pub message: Publish,
    pub mode: String,
    pub count: i64,
    pub concurrency: i64,
    pub interval_ms: i64,
}

impl Run {
    pub fn spec(&self) -> Result<Spec, String> {
        let m = &self.message;
        if m.subject.is_empty() {
            return Err("subject required".into());
        }
        let count = self.count.max(1) as usize;
        if count > MAX_COUNT {
            return Err(format!("count must be at most {MAX_COUNT}"));
        }
        Ok(Spec {
            mode: if self.mode == "request" {
                Mode::Request
            } else {
                Mode::Publish
            },
            template: Template::new(&m.subject, &m.payload, &m.payload_type, &m.headers)?,
            timeout: reply_timeout(m.timeout),
            count,
            concurrency: (self.concurrency.max(1) as usize)
                .min(MAX_CONCURRENCY)
                .min(count),
            interval: Duration::from_millis(self.interval_ms.max(0) as u64).min(MAX_INTERVAL),
            judge: Judge::new(m.expect.clone().unwrap_or_default())?,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    i: usize,
    subject: String,
    payload: String,
    payload_type: Kind,
    size: usize,
    duration_ms: f64,
}

#[derive(Debug, Serialize)]
struct Failure {
    i: usize,
    error: String,
}

#[derive(Debug, Serialize)]
pub struct Latency {
    pub min: f64,
    pub avg: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    histogram: Vec<Bucket>,
}

/// How many replies took at most `le` milliseconds; 0 is "slower than all".
#[derive(Debug, PartialEq, Serialize)]
struct Bucket {
    le: f64,
    count: usize,
}

const BOUNDS: [f64; 12] = [
    0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 4000.0,
];

fn histogram(sorted: &[f64]) -> Vec<Bucket> {
    let mut below = 0;
    let bucket = |le| {
        let n = sorted.partition_point(|v| *v <= le);
        let count = n - std::mem::replace(&mut below, n);
        Bucket { le, count }
    };
    let mut out: Vec<_> = BOUNDS.into_iter().map(bucket).collect();
    if below < sorted.len() {
        out.push(Bucket {
            le: 0.0,
            count: sorted.len() - below,
        });
    }
    out
}

impl Latency {
    fn of(mut all: Vec<f64>) -> Option<Self> {
        all.sort_by(f64::total_cmp);
        let (min, max) = (*all.first()?, *all.last()?);
        // The nearest rank, rounded down: with ten samples p99 is the ninth.
        let p = |p: f64| all[((all.len() - 1) as f64 * p) as usize];
        Some(Latency {
            min,
            max,
            avg: all.iter().sum::<f64>() / all.len() as f64,
            p50: p(0.50),
            p95: p(0.95),
            p99: p(0.99),
            histogram: histogram(&all),
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    mode: Mode,
    pub sent: usize,
    pub ok: usize,
    pub errors: usize,
    pub duration_ms: f64,
    per_second: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency: Option<Latency>,
    replies: Vec<Reply>,
    error_samples: Vec<Failure>,
    error_counts: BTreeMap<String, usize>,
    stopped: bool,
    pub verdict: Verdict,
}

#[derive(Default)]
struct Tally {
    ok: usize,
    mismatched: usize,
    latencies: Vec<f64>,
    replies: Vec<Reply>,
    failures: Vec<Failure>,
    error_counts: BTreeMap<String, usize>,
}

impl Spec {
    pub async fn execute(&self, client: &Client) -> Summary {
        let next = AtomicUsize::new(1);
        let tally = Mutex::new(Tally::default());
        let started = Instant::now();
        let worker = || async {
            let mut first = true;
            loop {
                let i = next.fetch_add(1, Relaxed);
                if i > self.count {
                    return;
                }
                if !first {
                    tokio::time::sleep(self.interval).await;
                }
                first = false;
                self.send(client, i, &tally).await;
            }
        };
        let workers = futures_util::future::join_all((0..self.concurrency).map(|_| worker()));
        let stopped = tokio::time::timeout(MAX_DURATION, workers).await.is_err();
        if self.mode == Mode::Publish {
            let _ = flush(client).await;
        }
        let duration_ms = started.elapsed().as_micros() as f64 / 1e3;
        self.summarize(tally.into_inner(), duration_ms, stopped)
    }

    async fn send(&self, client: &Client, i: usize, tally: &Mutex<Tally>) {
        let m = self.template.fill(i);
        let started = Instant::now();
        let result = if self.mode == Mode::Request {
            let req = async_nats::Request::new()
                .payload(m.payload)
                .headers(m.headers)
                .timeout(Some(self.timeout));
            let reply = client.send_request(m.subject, req).await;
            reply.map(Some).map_err(|e| request_error(&e))
        } else {
            let sent = client
                .publish_with_headers(m.subject, m.headers, m.payload)
                .await;
            sent.map(|_| None).map_err(|e| format!("nats: {e}"))
        };
        let duration_ms = started.elapsed().as_micros() as f64 / 1e3;
        let mismatch = matches!(&result, Ok(Some(r)) if !self.judge.accepts(r));

        let mut t = tally.lock();
        match result {
            Err(error) => {
                *t.error_counts.entry(error.clone()).or_default() += 1;
                if t.failures.len() < SAMPLES {
                    t.failures.push(Failure { i, error });
                }
            }
            Ok(reply) => {
                t.ok += 1;
                t.mismatched += usize::from(mismatch);
                let Some(reply) = reply else { return };
                t.latencies.push(duration_ms);
                if t.replies.len() < SAMPLES {
                    let (payload, payload_type) = encode_payload(&reply.payload);
                    t.replies.push(Reply {
                        i,
                        subject: reply.subject.to_string(),
                        payload,
                        payload_type,
                        size: reply.payload.len(),
                        duration_ms,
                    });
                }
            }
        }
    }

    fn summarize(&self, t: Tally, duration_ms: f64, stopped: bool) -> Summary {
        let errors = t.error_counts.values().sum();
        let sent = t.ok + errors;
        let latency = Latency::of(t.latencies);
        let expect = &self.judge.expect;

        // Every error, every reply that was refused, and what the run as a
        // whole missed.
        let mut failed = errors + t.mismatched;
        let mut reasons: Vec<_> = t
            .error_counts
            .iter()
            .map(|(e, n)| format!("{n}× {e}"))
            .collect();
        if t.mismatched > 0 {
            reasons.push(format!(
                "{} of {} replies do not satisfy {}",
                t.mismatched, t.ok, expect.expr
            ));
        }
        let mut fail = |reason: String| {
            failed += 1;
            reasons.push(reason);
        };
        let max = expect.max_latency_ms;
        if let Some(l) = latency.as_ref().filter(|l| max > 0.0 && l.p95 > max) {
            fail(format!("p95 {:.1} ms over the {max:.0} ms allowed", l.p95));
        }
        if self.mode == Mode::Publish && !expect.expr.trim().is_empty() {
            fail("an expression judges replies, and a publish gets none".into());
        }
        if stopped {
            fail("the run was stopped before it was done".into());
        }
        reasons.truncate(SAMPLES);
        Summary {
            mode: self.mode,
            sent,
            ok: t.ok,
            errors,
            duration_ms,
            per_second: if duration_ms > 0.0 {
                sent as f64 / duration_ms * 1e3
            } else {
                0.0
            },
            latency,
            replies: t.replies,
            error_samples: t.failures,
            error_counts: t.error_counts,
            stopped,
            verdict: Verdict {
                passed: failed == 0,
                checked: sent,
                failed,
                reasons,
            },
        }
    }
}

pub async fn run(State(app): State<Arc<App>>, q: Params, Body(b): Body<Run>) -> ApiResult {
    let spec = b.spec().map_err(bad_request)?;
    let client = b.message.client(&app, &q)?;
    answer(spec.execute(&client).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders() {
        assert_eq!(expand("a.{{i}}.{{ i }}", 7), "a.7.7");
        assert_eq!(expand("{{x}} {i}", 1), "{{x}} {i}");
        assert!(expand("{{ts}}", 1).parse::<i64>().unwrap() > 1_700_000_000_000);
        let id = expand("{{uuid}}", 1);
        assert!(id.len() == 36 && &id[14..15] == "4", "{id}");
        for _ in 0..50 {
            let n: i64 = expand("{{rand:5--5}}", 1).parse().unwrap();
            assert!((-5..=5).contains(&n));
        }
    }

    #[test]
    fn binary_payloads_are_decoded_and_not_expanded() {
        let raw = base64::engine::general_purpose::STANDARD.encode("{{i}}\0");
        let t = Template::new("s", &raw, "binary", &BTreeMap::new()).unwrap();
        assert_eq!(&t.fill(3).payload[..], b"{{i}}\0");
        assert!(Template::new("s", "not base64!", "binary", &BTreeMap::new()).is_err());
        let bad = BTreeMap::from([("X".to_string(), vec!["a\r\nb".to_string()])]);
        assert!(Template::new("s", "", "", &bad).is_err());
    }

    #[test]
    fn limits() {
        let run = |count, concurrency| Run {
            message: Publish {
                subject: "s".into(),
                ..Default::default()
            },
            count,
            concurrency,
            interval_ms: 99_999,
            ..Default::default()
        };
        let s = run(0, 0).spec().unwrap();
        assert_eq!((s.count, s.concurrency, s.mode), (1, 1, Mode::Publish));
        assert_eq!(
            (s.timeout, s.interval),
            (Duration::from_secs(5), MAX_INTERVAL)
        );
        assert_eq!(run(5, 500).spec().unwrap().concurrency, 5);
        assert_eq!(run(500, 500).spec().unwrap().concurrency, MAX_CONCURRENCY);
        assert!(run(10_001, 1).spec().is_err());
        assert!(Run::default().spec().is_err());
    }

    #[test]
    fn latencies() {
        let l = Latency::of((1..=10).map(f64::from).collect()).unwrap();
        assert_eq!(
            (l.min, l.p50, l.p95, l.p99, l.max, l.avg),
            (1.0, 5.0, 9.0, 9.0, 10.0, 5.5)
        );
        assert!(Latency::of(vec![]).is_none());
        let h = histogram(&[0.4, 0.5, 3.0, 9000.0]);
        assert_eq!((h[0].count, h[3].count, h.len()), (2, 1, 13));
        assert_eq!(h[12], Bucket { le: 0.0, count: 1 });
    }
}
