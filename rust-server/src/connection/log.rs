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
/// It goes by the text alone. A URL that a parser reads another way than it was
/// meant -- a password with a slash or an @ in it -- shows nothing in front of
/// its last @.
pub fn redact_url(raw: &str) -> String {
    let (scheme, rest) = cut_scheme(raw);
    let Some((login, host)) = rest.rsplit_once('@') else {
        return raw.to_string();
    };
    match login.split_once(':') {
        Some((user, pass))
            if !pass.is_empty() && !login.contains(['@', '/', '?', '#', ',', ';', ' ']) =>
        {
            format!("{scheme}{user}:xxxxx@{host}")
        }
        _ => format!("{scheme}xxxxx@{host}"),
    }
}

/// Parts "nats://" from the rest. The scheme may be left out, see
/// `normalize_servers`.
fn cut_scheme(raw: &str) -> (&str, &str) {
    match raw.find("://") {
        Some(i) if !raw[..i].contains([':', '@']) => raw.split_at(i + 3),
        _ => ("", raw),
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
    // Without a password the name is a token.
    let secret = |login| match str::split_once(login, ':') {
        Some((token, "")) => token,
        Some((_, pass)) => pass,
        None => login,
    };
    let secrets = |server| {
        let (_, rest) = cut_scheme(str::trim(server));
        // The login ends at the last @ or, if the path has one, at the first.
        let last = rest.rsplit_once('@').map_or("", |(login, _)| login);
        let first = rest.split_once('@').map_or("", |(login, _)| login);
        [secret(last).trim(), secret(first).trim()]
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
            "nats://u:word@h:4222/x@y",
            "u:word@c://d",
            "nats://word:@h",
            "@",
            "://@",
        ] {
            let got = redact_url(odd);
            assert!(!got.contains("word") && !got.contains("one"), "{got}");
        }
        for odd in [
            "nats://word:@h",
            "nats://word@h:4222/x@y",
            "nats://u:word@h:4222/x@y",
        ] {
            assert!(!scrub("word at h", &[odd.into()]).contains("word"));
        }
        for plain in ["nats://h:4222/%40", "nats://h:4222/#%40", "h", ""] {
            assert_eq!(redact_url(plain), plain);
        }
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
