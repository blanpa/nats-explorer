//! GET /metrics: the explorer's own counters in the Prometheus text format.

use std::fmt::{Display, Write};
use std::sync::Arc;

use axum::extract::State;
use axum::http::header;
use axum::response::IntoResponse;

use crate::server::App;

fn label(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[derive(Default)]
struct Text(String);

impl Text {
    /// One metric with its samples: the labels, braces included, and a value.
    fn metric<V: Display>(
        &mut self,
        name: &str,
        help: &str,
        kind: &str,
        rows: impl IntoIterator<Item = (String, V)>,
    ) {
        let name = format!("nats_explorer_{name}");
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
        for (labels, value) in rows {
            let _ = writeln!(self.0, "{name}{labels} {value}");
        }
    }
}

pub async fn metrics(State(app): State<Arc<App>>) -> impl IntoResponse {
    let mut statuses = app.store.statuses();
    statuses.sort_by(|a, b| a.id.cmp(&b.id));
    let connected = statuses.iter().filter(|s| s.connected).count();
    let stats: Vec<_> = statuses
        .iter()
        .filter_map(|s| {
            let labels = format!("{{conn=\"{}\",name=\"{}\"}}", label(&s.id), label(&s.name));
            Some((labels, app.manager(&s.id)?.stats()))
        })
        .collect();

    let mut t = Text::default();
    let version = format!("{{version=\"{}\"}}", label(crate::version::VERSION));
    t.metric("build_info", "Build information.", "gauge", [(version, 1)]);
    let states = [
        (r#"{state="connected"}"#.into(), connected),
        (
            r#"{state="disconnected"}"#.into(),
            statuses.len() - connected,
        ),
    ];
    t.metric("connections", "NATS connections by state.", "gauge", states);
    let tabs = [(String::new(), app.hub.count())];
    t.metric(
        "ws_clients",
        "Browser tabs connected to the websocket.",
        "gauge",
        tabs,
    );
    let mut each = |name, help, kind, value: &dyn Fn(&crate::subscription::Stats) -> f64| {
        t.metric(
            name,
            help,
            kind,
            stats.iter().map(|(l, s)| (l.clone(), value(s))),
        );
    };
    each(
        "messages_received_total",
        "Messages received per connection since it was opened.",
        "counter",
        &|s| s.received as f64,
    );
    each(
        "messages_throttled_total",
        "Focused messages that did not fit a tab's feed budget.",
        "counter",
        &|s| s.throttled as f64,
    );
    each(
        "message_rate",
        "Messages per second received, averaged over the last seconds.",
        "gauge",
        &|s| s.rate,
    );
    each(
        "subjects",
        "Distinct subjects seen per connection.",
        "gauge",
        &|s| s.subjects as f64,
    );
    each(
        "history_messages",
        "Messages held in the in-memory history.",
        "gauge",
        &|s| s.history.messages as f64,
    );
    each(
        "history_bytes",
        "Estimated bytes of the in-memory history.",
        "gauge",
        &|s| s.history.bytes as f64,
    );
    if let Some(db) = app.history.db() {
        let s = tokio::task::block_in_place(|| db.stats());
        let mut one =
            |name, help, kind, value: i64| t.metric(name, help, kind, [(String::new(), value)]);
        one(
            "history_db_messages",
            "Messages in the SQLite history.",
            "gauge",
            s.messages,
        );
        one(
            "history_db_bytes",
            "Size of the SQLite history on disk.",
            "gauge",
            s.bytes as i64,
        );
        one(
            "history_db_dropped_total",
            "Messages not persisted because the writer fell behind.",
            "counter",
            s.dropped,
        );
        one(
            "history_db_filtered_total",
            "Messages not persisted because the persist filter excluded them.",
            "counter",
            s.filtered,
        );
        one(
            "history_db_queued_bytes",
            "Bytes waiting to be written to the SQLite history.",
            "gauge",
            s.queued,
        );
    }
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        t.0,
    )
}
