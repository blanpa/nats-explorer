//! Deriving a subject's schema from its messages: the fields, their types,
//! how often they appear, their ranges, and whether the newer half of the
//! messages looks different from the older one (drift).

use std::collections::{BTreeMap, BTreeSet, HashSet};

use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

use super::{type_of, walk};
use crate::message::{Kind, NatsMessage};

const MAX_FIELDS: usize = 200;
const MAX_EXAMPLE: usize = 80;
/// The most distinct strings a field may have to count as an enumeration, and
/// the fewest samples before one is reported.
const ENUM_MAX: usize = 8;
const ENUM_MIN_SAMPLES: usize = 10;
/// The presence a field needs in one half to count as established there.
const DRIFT_PRESENCE: f64 = 0.8;
/// Fewer messages than this in a half say nothing about a trend.
const DRIFT_MIN_SAMPLES: usize = 5;

#[derive(Debug, Serialize)]
pub struct TypeCount {
    #[serde(rename = "type")]
    pub name: &'static str,
    pub count: usize,
}

#[derive(Debug, Serialize)]
pub struct Field {
    pub path: String,
    pub types: Vec<TypeCount>,
    pub presence: f64,
    pub example: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(rename = "enum", skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    /// "date-time" when every string seen was an RFC 3339 timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct Drift {
    pub path: String,
    /// type-changed, field-gone or field-new.
    pub kind: &'static str,
    pub before: &'static str,
    pub after: &'static str,
    /// When the newer half begins.
    pub since: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct Schema {
    /// How many messages were looked at, JSON or not.
    pub samples: usize,
    pub kinds: BTreeMap<&'static str, usize>,
    pub fields: Vec<Field>,
    pub drift: Vec<Drift>,
    /// The payloads have more paths than are listed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    pub from: i64,
    pub to: i64,
}

pub fn infer(msgs: &[NatsMessage]) -> Schema {
    let mut sorted: Vec<_> = msgs.iter().collect();
    sorted.sort_by_key(|m| m.timestamp);
    let (Some(first), Some(last)) = (sorted.first(), sorted.last()) else {
        return Schema::default();
    };
    let mut out = Schema {
        samples: msgs.len(),
        from: first.timestamp,
        to: last.timestamp,
        ..Default::default()
    };
    let (mut all, mut older, mut newer) = (
        Collector::default(),
        Collector::default(),
        Collector::default(),
    );
    let half = sorted.len() / 2;
    for (i, m) in sorted.iter().enumerate() {
        let doc = (m.payload_type == Kind::Json)
            .then(|| serde_json::from_str::<Value>(&m.payload).ok())
            .flatten();
        let kind = match (&doc, m.payload_type) {
            (None, Kind::Json) => Kind::String,
            (_, kind) => kind,
        };
        *out.kinds.entry(kind.as_str()).or_default() += 1;
        if let Some(doc) = doc {
            all.add(&doc);
            if i < half { &mut older } else { &mut newer }.add(&doc);
        }
    }
    out.truncated = all.dropped;
    out.drift = drift(&older, &newer, sorted[half].timestamp);
    out.fields = all.fields();
    out
}

/// One path across the samples.
#[derive(Default)]
struct Stat {
    types: BTreeMap<&'static str, usize>,
    present: usize,
    example: String,
    range: Option<(f64, f64)>,
    /// The distinct strings; None once there were too many.
    strings: Option<BTreeSet<String>>,
    string_count: usize,
    dates: usize,
}

#[derive(Default)]
struct Collector {
    /// In the order the paths were met.
    paths: IndexMap<String, Stat>,
    samples: usize,
    dropped: bool,
}

impl Collector {
    fn add(&mut self, doc: &Value) {
        self.samples += 1;
        let mut seen = HashSet::new();
        walk("", doc, 0, &mut |path, v| {
            if self.paths.len() >= MAX_FIELDS && !self.paths.contains_key(path) {
                self.dropped = true;
                return false;
            }
            let st = self.paths.entry(path.to_string()).or_insert_with(|| Stat {
                strings: Some(BTreeSet::new()),
                ..Default::default()
            });
            if seen.insert(path.to_string()) {
                st.present += 1;
            }
            st.observe(v);
            true
        });
    }

    fn presence(&self, st: &Stat) -> f64 {
        st.present as f64 / self.samples.max(1) as f64
    }

    fn fields(self) -> Vec<Field> {
        let samples = self.samples.max(1) as f64;
        let field = |(path, st): (String, Stat)| {
            let presence = st.present as f64 / samples;
            let mut types = st.types;
            // A field with 21 in one message and 21.5 in the next is a number
            // field, not one with two types.
            if types.contains_key("number")
                && let Some(n) = types.remove("integer")
            {
                *types.entry("number").or_default() += n;
            }
            let mut types: Vec<_> = types
                .into_iter()
                .map(|(name, count)| TypeCount { name, count })
                .collect();
            types.sort_by_key(|t| std::cmp::Reverse(t.count));
            let enough = st.string_count >= ENUM_MIN_SAMPLES;
            Field {
                path,
                types,
                presence,
                example: st.example,
                min: st.range.map(|r| r.0),
                max: st.range.map(|r| r.1),
                values: st
                    .strings
                    .filter(|_| enough)
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
                format: (st.string_count > 0 && st.dates == st.string_count).then_some("date-time"),
            }
        };
        self.paths.into_iter().map(field).collect()
    }
}

impl Stat {
    fn observe(&mut self, v: &Value) {
        *self.types.entry(type_of(v)).or_default() += 1;
        if self.example.is_empty() {
            self.example = example(v);
        }
        if let Some(f) = v.as_f64() {
            let (min, max) = self.range.unwrap_or((f, f));
            self.range = Some((min.min(f), max.max(f)));
        }
        if let Value::String(s) = v {
            self.string_count += 1;
            if is_rfc3339(s) {
                self.dates += 1;
            }
            if let Some(set) = &mut self.strings {
                if !set.contains(s) {
                    set.insert(s.clone());
                }
                if set.len() > ENUM_MAX {
                    self.strings = None;
                }
            }
        }
    }

    /// The most frequent type. Null stands for "no value yet" and only wins
    /// when nothing else was seen.
    fn dominant(&self) -> &'static str {
        let mut best = ("null", 0);
        for (&t, &n) in &self.types {
            if t != "null" && n > best.1 {
                best = (t, n);
            }
        }
        best.0
    }
}

fn is_rfc3339(s: &str) -> bool {
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).is_ok()
}

fn example(v: &Value) -> String {
    let mut s = v.to_string();
    if s.len() > MAX_EXAMPLE {
        s.truncate(s.floor_char_boundary(MAX_EXAMPLE - 1));
        s.push('…');
    }
    s
}

/// Established fields that are gone, new ones that are established, and
/// changed types. A field that is optional in both halves is no change.
fn drift(older: &Collector, newer: &Collector, since: i64) -> Vec<Drift> {
    if older.samples.min(newer.samples) < DRIFT_MIN_SAMPLES {
        return Vec::new();
    }
    // 21 and 21.5 are the same field, not a type change.
    let comparable = |t| if t == "integer" { "number" } else { t };
    let paths: BTreeSet<_> = older.paths.keys().chain(newer.paths.keys()).collect();
    let judge = |path: &String| {
        let (kind, before, after) = match (older.paths.get(path), newer.paths.get(path)) {
            (Some(b), None) if older.presence(b) >= DRIFT_PRESENCE => {
                ("field-gone", b.dominant(), "")
            }
            (None, Some(a)) if newer.presence(a) >= DRIFT_PRESENCE => {
                ("field-new", "", a.dominant())
            }
            (Some(b), Some(a)) => {
                let (b, a) = (b.dominant(), a.dominant());
                if b == "null" || a == "null" || comparable(b) == comparable(a) {
                    return None;
                }
                ("type-changed", b, a)
            }
            _ => return None,
        };
        Some(Drift {
            path: path.clone(),
            kind,
            before,
            after,
            since,
        })
    };
    paths.into_iter().filter_map(judge).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs(payloads: impl IntoIterator<Item = String>) -> Vec<NatsMessage> {
        let msg = |(i, payload): (usize, String)| NatsMessage {
            payload_type: Kind::of(payload.as_bytes()),
            payload,
            timestamp: 1000 + i as i64,
            ..Default::default()
        };
        payloads.into_iter().enumerate().map(msg).collect()
    }

    fn field<'a>(s: &'a Schema, path: &str) -> &'a Field {
        s.fields.iter().find(|f| f.path == path).unwrap()
    }

    #[test]
    fn fields_types_and_ranges() {
        let s = infer(&msgs([
            r#"{"b":{"c":1},"t":21,"xs":[{"n":1},{"n":2}],"at":"2026-01-02T03:04:05Z"}"#.into(),
            r#"{"t":21.5,"xs":[]}"#.into(),
            "plain".into(),
        ]));
        assert_eq!(s.samples, 3);
        assert_eq!(s.kinds, BTreeMap::from([("json", 2), ("string", 1)]));
        assert_eq!((s.from, s.to), (1000, 1002));
        let t = field(&s, "t");
        assert_eq!(
            (t.types.len(), t.types[0].name, t.types[0].count),
            (1, "number", 2)
        );
        assert_eq!((t.min, t.max, t.presence), (Some(21.0), Some(21.5), 1.0));
        assert_eq!(field(&s, "b.c").types[0].name, "integer");
        assert_eq!(field(&s, "b").presence, 0.5);
        assert_eq!(field(&s, "xs[].n").max, Some(2.0));
        assert_eq!(field(&s, "at").format, Some("date-time"));
        assert!(!s.truncated);
    }

    #[test]
    fn enumerations_need_samples() {
        let states = |n| msgs((0..n).map(|i| format!(r#"{{"s":"{}"}}"#, ["on", "off"][i % 2])));
        assert_eq!(field(&infer(&states(10)), "s").values, ["off", "on"]);
        assert!(field(&infer(&states(9)), "s").values.is_empty());
        let many = infer(&msgs((0..20).map(|i| format!(r#"{{"s":"v{i}"}}"#))));
        assert!(field(&many, "s").values.is_empty());
    }

    #[test]
    fn drift_between_the_halves() {
        let older = (0..5).map(|_| r#"{"t":1,"gone":1,"opt":null,"n":1}"#.to_string());
        let newer = (0..5).map(|_| r#"{"t":"1","new":true,"opt":1,"n":1.5}"#.to_string());
        let s = infer(&msgs(older.clone().chain(newer)));
        let got: Vec<_> = s
            .drift
            .iter()
            .map(|d| (d.path.as_str(), d.kind, d.before, d.after))
            .collect();
        assert_eq!(
            got,
            [
                ("gone", "field-gone", "integer", ""),
                ("new", "field-new", "", "bool"),
                ("t", "type-changed", "integer", "string"),
            ]
        );
        assert_eq!(s.drift[0].since, 1005);
        assert!(
            infer(&msgs(older.take(4).chain(["{}".to_string()])))
                .drift
                .is_empty(),
            "too few"
        );
    }

    #[test]
    fn truncation_is_reported_and_examples_cut_on_characters() {
        let wide = (0..300)
            .map(|i| format!(r#""k{i}":1"#))
            .collect::<Vec<_>>()
            .join(",");
        let s = infer(&msgs([format!("{{{wide}}}")]));
        assert_eq!(s.fields.len(), MAX_FIELDS);
        assert!(s.truncated);
        let e = example(&Value::from("ü".repeat(100)));
        assert!(e.ends_with("ü…") && e.len() <= MAX_EXAMPLE + 2);
    }
}
