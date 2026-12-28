//! Judging payloads against a pinned schema. Only types, required fields and
//! enumerations someone asked for are enforced: a rule on value ranges taken
//! from samples would fire on the first healthy outlier.

use std::collections::{HashMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{type_of, walk};
use crate::message::Kind;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExpectedField {
    pub path: String,
    /// The types the value may have; empty accepts anything.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
    /// The closed set of allowed strings, when set.
    #[serde(rename = "enum", skip_serializing_if = "Vec::is_empty")]
    pub allowed: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Expected {
    pub fields: Vec<ExpectedField>,
    /// Also reports paths the schema does not know.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub strict: bool,
}

#[derive(Debug, PartialEq)]
pub enum Violation {
    /// The payload as a whole is of another kind.
    Payload(&'static str),
    Missing(String),
    Unexpected(String),
    Differs {
        path: String,
        want: String,
        got: String,
    },
}

impl Violation {
    fn path(&self) -> &str {
        match self {
            Violation::Payload(_) => "",
            Violation::Missing(p)
            | Violation::Unexpected(p)
            | Violation::Differs { path: p, .. } => p,
        }
    }
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::Payload(what) => f.write_str(what),
            Violation::Missing(path) => write!(f, "{path}: missing"),
            Violation::Unexpected(path) => write!(f, "{path}: not in the schema"),
            Violation::Differs { path, want, got } => write!(f, "{path}: {got}, expected {want}"),
        }
    }
}

impl Expected {
    /// How a payload differs. One that is not JSON is one violation, not a
    /// list of missing fields.
    pub fn check(&self, kind: Kind, payload: &[u8]) -> Vec<Violation> {
        if self.fields.is_empty() {
            return Vec::new();
        }
        if kind != Kind::Json {
            return vec![Violation::Payload("payload is not JSON")];
        }
        let Ok(doc) = serde_json::from_slice::<Value>(payload) else {
            return vec![Violation::Payload("payload is not valid JSON")];
        };
        let by_path: HashMap<_, _> = self.fields.iter().map(|f| (f.path.as_str(), f)).collect();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        walk("", &doc, 0, &mut |path, v| {
            let Some((known, f)) = by_path.get_key_value(path) else {
                if self.strict {
                    out.push(Violation::Unexpected(path.into()));
                }
                // An unknown branch has no expectations below it either.
                return self.strict;
            };
            seen.insert(*known);
            let got = type_of(v);
            if !f.types.is_empty() && !accepts(&f.types, got) {
                out.push(differs(path, &f.types, got));
            }
            if let Value::String(s) = v
                && !f.allowed.is_empty()
                && !f.allowed.contains(s)
            {
                out.push(differs(path, &f.allowed, s));
            }
            true
        });
        for f in &self.fields {
            if f.required && !seen.contains(f.path.as_str()) {
                out.push(Violation::Missing(f.path.clone()));
            }
        }
        out.sort_by(|a, b| a.path().cmp(b.path()));
        out
    }
}

fn differs(path: &str, want: &[String], got: &str) -> Violation {
    Violation::Differs {
        path: path.into(),
        want: want.join(" or "),
        got: got.into(),
    }
}

/// An integer is a whole number, so it satisfies "number" too.
fn accepts(want: &[String], got: &str) -> bool {
    want.iter()
        .any(|w| w == got || got == "integer" && w == "number")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(path: &str, types: &[&str], required: bool) -> ExpectedField {
        ExpectedField {
            path: path.into(),
            types: types.iter().map(|t| t.to_string()).collect(),
            required,
            ..Default::default()
        }
    }

    fn check(e: &Expected, payload: &str) -> Vec<String> {
        let out = e.check(Kind::Json, payload.as_bytes());
        out.iter().map(Violation::to_string).collect()
    }

    #[test]
    fn types_and_required_fields() {
        let e = Expected {
            fields: vec![
                field("temp", &["number"], true),
                field("unit", &["string"], false),
            ],
            strict: false,
        };
        assert!(check(&e, r#"{"temp":21.5}"#).is_empty());
        assert!(
            check(&e, r#"{"temp":21,"extra":1}"#).is_empty(),
            "integers are numbers"
        );
        assert_eq!(check(&e, r#"{"unit":"C"}"#), ["temp: missing"]);
        assert_eq!(
            check(&e, r#"{"temp":"hot"}"#),
            ["temp: string, expected number"]
        );
        assert_eq!(
            e.check(Kind::String, b"x"),
            [Violation::Payload("payload is not JSON")]
        );
        assert_eq!(check(&e, "{"), ["payload is not valid JSON"]);
    }

    #[test]
    fn enumerations_strictness_and_arrays() {
        let mut state = field("state", &["string"], false);
        state.allowed = vec!["on".into(), "off".into()];
        let mut e = Expected {
            fields: vec![
                state,
                field("xs", &["array"], false),
                field("xs[].n", &["integer"], false),
            ],
            strict: true,
        };
        assert_eq!(
            check(&e, r#"{"state":"broken"}"#),
            ["state: broken, expected on or off"]
        );
        assert_eq!(
            check(&e, r#"{"xs":[{"n":1.5}],"new":{"a":1}}"#),
            [
                "new: not in the schema",
                "new.a: not in the schema",
                "xs[]: not in the schema",
                "xs[].n: number, expected integer"
            ]
        );
        e.strict = false;
        // `xs[]` itself is not known, so nothing below it is judged.
        assert!(check(&e, r#"{"xs":[{"n":1.5}],"new":1}"#).is_empty());
        e.fields.clear();
        assert!(check(&e, "nonsense").is_empty(), "no fields expect nothing");
    }
}
