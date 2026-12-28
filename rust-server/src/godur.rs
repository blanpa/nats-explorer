//! Durations in Go's text form (`72h0m0s`, `1.5s`). Settings files, the
//! environment and the API carry them, and both servers must read what the
//! other wrote.

use std::fmt::Write;
use std::time::Duration;

const NS: f64 = 1.0;
const US: f64 = 1e3;
const MS: f64 = 1e6;
const S: f64 = 1e9;
const M: f64 = 60.0 * S;
const H: f64 = 3600.0 * S;

/// Parses a Go duration into nanoseconds.
pub fn parse_nanos(text: &str) -> Option<i64> {
    let (neg, mut s) = match text.as_bytes().first()? {
        b'-' => (true, &text[1..]),
        b'+' => (false, &text[1..]),
        _ => (false, text),
    };
    if s == "0" {
        return Some(0);
    }
    if s.is_empty() {
        return None;
    }
    let mut total = 0f64;
    while !s.is_empty() {
        let end = s.find(|c: char| !c.is_ascii_digit() && c != '.')?;
        let n: f64 = s[..end].parse().ok()?;
        s = &s[end..];
        let end = s
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(s.len());
        let unit = match &s[..end] {
            "ns" => NS,
            "us" | "µs" | "μs" => US,
            "ms" => MS,
            "s" => S,
            "m" => M,
            "h" => H,
            _ => return None,
        };
        s = &s[end..];
        total += n * unit;
    }
    if total >= i64::MAX as f64 {
        return None;
    }
    let n = total.round() as i64;
    Some(if neg { -n } else { n })
}

/// Parses a Go duration that may not be negative.
pub fn parse(text: &str) -> Option<Duration> {
    u64::try_from(parse_nanos(text)?)
        .ok()
        .map(Duration::from_nanos)
}

/// Formats a duration the way Go's `Duration.String` does.
pub fn format(d: Duration) -> String {
    let ns = d.as_nanos() as u64;
    if ns == 0 {
        return "0s".into();
    }
    if ns < 1_000_000_000 {
        let (div, digits, unit) = match ns {
            0..1_000 => (1, 0, "ns"),
            1_000..1_000_000 => (1_000, 3, "µs"),
            _ => (1_000_000, 6, "ms"),
        };
        return format!("{}{unit}", decimal(ns / div, ns % div, digits));
    }
    let secs = ns / 1_000_000_000;
    let (h, m) = (secs / 3600, secs / 60 % 60);
    let mut out = String::new();
    if h > 0 {
        let _ = write!(out, "{h}h");
    }
    if h > 0 || m > 0 {
        let _ = write!(out, "{m}m");
    }
    let _ = write!(out, "{}s", decimal(secs % 60, ns % 1_000_000_000, 9));
    out
}

fn decimal(whole: u64, frac: u64, digits: usize) -> String {
    if frac == 0 {
        return whole.to_string();
    }
    let f = format!("{frac:0digits$}");
    format!("{whole}.{}", f.trim_end_matches('0'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for (text, out) in [
            ("72h", "72h0m0s"),
            ("1.5s", "1.5s"),
            ("90m", "1h30m0s"),
            ("250ms", "250ms"),
            ("1500us", "1.5ms"),
            ("0", "0s"),
            ("0s", "0s"),
        ] {
            assert_eq!(format(parse(text).unwrap()), out, "{text}");
        }
        for bad in ["", "3", "abc", "1x", "-1h"] {
            assert!(parse(bad).is_none(), "{bad}");
        }
    }
}
