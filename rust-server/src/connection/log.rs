//! The connection log: what a user sends along with "it keeps disconnecting".

use std::collections::{HashSet, VecDeque};
use std::time::Duration;

use aho_corasick::{AhoCorasick, MatchKind};
use parking_lot::Mutex;
use serde::Serialize;

use crate::message::now_ms;

/// Enough for a day of a flaky link.
const LOG_SIZE: usize = 200;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Event {
    pub at: i64,
    /// api, live or system.
    pub link: &'static str,
    /// connected, disconnected, retrying, reconnected, reason, error,
    /// lameduck, closed or failed.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub server: String,
    #[serde(skip_serializing_if = "is_zero")]
    pub cid: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The last events of a connection id. It belongs to the store, so it
/// outlives a reconnect from the form and a disconnect.
#[derive(Default)]
pub struct EventLog(Mutex<VecDeque<Event>>);

impl EventLog {
    /// Adds an event here and to the process output.
    pub fn record(&self, name: &str, mut e: Event) {
        if e.at == 0 {
            e.at = now_ms();
        }
        let mut line = format!("connection {name} [{}] {}", e.link, e.kind);
        if !e.server.is_empty() {
            line += &format!(" {}", e.server);
        }
        if e.cid != 0 {
            line += &format!(" cid {}", e.cid);
        }
        if !e.detail.is_empty() {
            line += &format!(": {}", e.detail);
        }
        crate::log!("{line}");
        let mut events = self.0.lock();
        if events.len() == LOG_SIZE {
            events.pop_front();
        }
        events.push_back(e);
    }

    pub fn list(&self) -> Vec<Event> {
        self.0.lock().iter().cloned().collect()
    }

    pub fn last_at(&self) -> i64 {
        self.0.lock().back().map_or(0, |e| e.at)
    }
}

/// A server URL as it may be shown: a password or a token in it is replaced.
pub fn redact_url(raw: &str) -> String {
    if raw.contains(',') {
        return scrub(raw, &[raw.to_string()]);
    }
    // The scheme may be left out, see `normalize_servers`.
    if !raw.contains("://") {
        let shown = redact_url(&format!("nats://{raw}"));
        return shown.trim_start_matches("nats://").into();
    }
    match url::Url::parse(raw) {
        // An @ behind the host: the password has a slash in it, or the like,
        // and what was parsed is not what was meant. Nothing before it is shown.
        Ok(u) if u[url::Position::AfterPort..].contains('@') => {
            let (scheme, rest) = raw.split_once("://").unwrap_or(("nats", raw));
            let (_, shown) = rest.rsplit_once('@').unwrap_or_default();
            format!("{scheme}://xxxxx@{shown}")
        }
        Ok(mut u) if u.password().is_some() => {
            let _ = u.set_password(Some("xxxxx"));
            u.to_string()
        }
        Ok(mut u) if !u.username().is_empty() => {
            let _ = u.set_username("xxxxx");
            u.to_string()
        }
        Ok(_) => raw.to_string(),
        Err(_) => scrub(raw, &[raw.to_string()]),
    }
}

/// Removes the passwords and tokens of the server URLs from a text that may
/// quote one, such as the name of a connection that was called after its URL.
pub fn scrub(text: &str, servers: &[String]) -> String {
    scrubber(servers)(text)
}

/// `scrub` for several texts. It replaces in one pass, the longest secret
/// first: a secret that is part of another, or of what stands in for one,
/// changes nothing.
pub fn scrubber(servers: &[String]) -> impl Fn(&str) -> String {
    let secrets = |server| {
        let rest = str::split_once(server, "://").map_or(server, |(_, rest)| rest);
        let user = rest.rsplit_once('@').map_or("", |(user, _)| user);
        // Without a colon it is a token, also when another @ follows.
        let token = user.split('@').next().filter(|t| !t.contains(':'));
        let secret = user.split_once(':').map_or(user, |(_, pass)| pass);
        [secret.trim(), token.unwrap_or("").trim()]
    };
    // The server in Go takes several servers in one text, with commas, and may
    // read the same settings.
    let each = |raw| std::iter::once(raw).chain(str::split(raw, ','));
    let servers = servers.iter().flat_map(|raw| each(raw.as_str()));
    let mut secrets: HashSet<&str> = servers.flat_map(secrets).collect();
    secrets.remove("");
    let find = AhoCorasick::builder()
        .match_kind(MatchKind::LeftmostLongest)
        .build(secrets)
        .ok();
    move |text| {
        // Nothing rather than a text with its secrets.
        let Some(find) = &find else {
            return String::new();
        };
        let mut out = String::new();
        find.replace_all_with(text, &mut out, |_, _, out| {
            out.push_str("xxxxx");
            true
        });
        out
    }
}

pub fn fmt_bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut unit = "";
    for u in ["K", "M", "G", "T", "P", "E"] {
        if v < 1024.0 {
            break;
        }
        v /= 1024.0;
        unit = u;
    }
    format!("{v:.1} {unit}B")
}

/// Rounds a duration to what a reader needs.
pub fn fmt_duration(d: Duration) -> String {
    let step = if d < Duration::from_millis(1) {
        1_000
    } else if d < Duration::from_secs(1) {
        100_000
    } else if d < Duration::from_secs(60) {
        100_000_000
    } else {
        1_000_000_000
    };
    let ns = (d.as_nanos() as u64 + step / 2) / step * step;
    crate::godur::format(Duration::from_nanos(ns))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_stay_out() {
        assert_eq!(
            redact_url("nats://u:geheim@h:4222"),
            "nats://u:xxxxx@h:4222"
        );
        assert_eq!(redact_url("nats://h:4222"), "nats://h:4222");
        assert_eq!(redact_url("h:4222"), "h:4222");
        assert_eq!(redact_url("bob:hunter2@h"), "bob:xxxxx@h");
        assert_eq!(redact_url("nats://bob:hunter2@h:x"), "nats://bob:xxxxx@h:x");
        assert_eq!(redact_url("nats://t0ken@h:4222"), "nats://xxxxx@h:4222");
        let servers = ["nats://u:geheim@h:4222".to_string()];
        assert_eq!(
            scrub("cannot dial u:geheim@h", &servers),
            "cannot dial u:xxxxx@h"
        );
        for odd in [
            "nats://u:p@ss/word@h",
            "nats://u:one@h;nats://v:word@i",
            "u:p?a@word@h",
            "nats://u:p#word@h",
            "nats://word@h:4222/x@y",
        ] {
            let got = redact_url(odd);
            assert!(!got.contains("word") && !got.contains("one"), "{got}");
        }
        let odd = "nats://word@h:4222/x@y".to_string();
        assert!(!scrub("word at h", &[odd]).contains("word"));
        // Neither the order nor a secret inside of another one or of its
        // replacement changes the outcome.
        let mut many: Vec<_> = ["u:x@a", "u:xy@b", "u:xyz@c"].map(String::from).into();
        many.extend(std::iter::repeat_n("u:x@a".to_string(), 30));
        assert_eq!(scrub("x xy xyz", &many), "xxxxx xxxxx xxxxx");
        let several = redact_url("nats://u:one@a:4222, bob:two@b,three@c");
        assert!(["one", "two", "three"].iter().all(|s| !several.contains(s)));
    }

    #[test]
    fn keeps_the_last_events() {
        let l = EventLog::default();
        for i in 0..(LOG_SIZE as u64 + 5) {
            l.record(
                "t",
                Event {
                    cid: i + 1,
                    ..Default::default()
                },
            );
        }
        assert_eq!(l.list().len(), LOG_SIZE);
        assert_eq!(l.list()[0].cid, 6);
    }

    #[test]
    fn formats() {
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(12), "12 B");
        assert_eq!(fmt_duration(Duration::from_micros(1234)), "1.2ms");
        assert_eq!(fmt_duration(Duration::from_millis(61_400)), "1m1s");
    }
}
