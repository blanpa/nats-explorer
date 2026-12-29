//! When the desktop app restarts into another version, the connections it had
//! open open again in the new one: their ids go into a small file next to the
//! settings, which the next start reads once. Only saved connections come back.
//! An unsaved one exists nowhere but in the process that closed, and its
//! credentials are not written to disk for this. The app in Go reads and writes
//! the same file.

#![cfg_attr(not(feature = "desktop"), allow(dead_code))]

use std::path::Path;

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};

const FILE: &str = "reopen.json";

/// How old the note may be. A restart that did not happen then -- the new
/// version was started by hand the next day -- opens nothing out of nowhere.
const FRESH: Duration = Duration::minutes(10);

#[derive(Serialize, Deserialize)]
struct Note {
    at: String,
    #[serde(deserialize_with = "crate::connection::null_default")]
    connections: Vec<String>,
}

/// Writes down the connections to open on the next start.
pub fn note(dir: &Path, connections: Vec<String>, now: OffsetDateTime) -> std::io::Result<()> {
    let at = now.format(&Rfc3339).map_err(std::io::Error::other)?;
    let note = serde_json::to_vec(&Note { at, connections })?;
    std::fs::write(dir.join(FILE), note)
}

/// Reads the note once and removes it.
pub fn take(dir: &Path, now: OffsetDateTime) -> Vec<String> {
    let path = dir.join(FILE);
    let Ok(data) = std::fs::read(&path) else {
        return Vec::new();
    };
    let _ = std::fs::remove_file(&path);
    let fresh = |n: &Note| {
        let at = OffsetDateTime::parse(&n.at, &Rfc3339);
        at.is_ok_and(|at| now - at <= FRESH && at - now <= Duration::minutes(1))
    };
    let note = serde_json::from_slice(&data).ok().filter(fresh);
    note.map_or_else(Vec::new, |n: Note| n.connections)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn once_and_only_when_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let now = OffsetDateTime::now_utc();
        let write = |at| note(dir.path(), vec!["a".into(), "b".into()], at).unwrap();
        write(now);
        assert_eq!(take(dir.path(), now + Duration::minutes(1)), ["a", "b"]);
        assert!(take(dir.path(), now).is_empty());
        write(now - Duration::minutes(11));
        assert!(take(dir.path(), now).is_empty());
        write(now + Duration::minutes(2));
        assert!(take(dir.path(), now).is_empty());
        // As the app in Go writes it.
        let go = r#"{"at":"2026-01-02T03:04:05.123456789+01:00","connections":["x"]}"#;
        std::fs::write(dir.path().join(FILE), go).unwrap();
        let then = OffsetDateTime::parse("2026-01-02T02:05:00Z", &Rfc3339).unwrap();
        assert_eq!(take(dir.path(), then), ["x"]);
        std::fs::write(dir.path().join(FILE), "not json").unwrap();
        assert!(take(dir.path(), now).is_empty());
    }
}
