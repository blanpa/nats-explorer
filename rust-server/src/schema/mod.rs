//! The structure of a subject's JSON payloads: derived from what was
//! recorded, and pinned as the reference messages are judged against.

pub mod api;
pub mod expect;
pub mod infer;
pub mod pinned;

use serde_json::Value;

/// Deeper levels are counted as their container type only.
const MAX_DEPTH: usize = 6;

/// Visits every path of a document (`a.b`, `xs[]`, `xs[].n`), members in name
/// order. Deriving and judging walk the same way, so they cannot disagree
/// about what a path is called. `visit` answers whether to go below.
fn walk(path: &str, v: &Value, depth: usize, visit: &mut impl FnMut(&str, &Value) -> bool) {
    if !path.is_empty() && !visit(path, v) || depth >= MAX_DEPTH {
        return;
    }
    match v {
        Value::Object(m) => {
            let mut members: Vec<_> = m.iter().collect();
            members.sort_by_key(|(k, _)| *k);
            for (k, v) in members {
                let p = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                walk(&p, v, depth + 1, visit);
            }
        }
        Value::Array(items) => {
            let p = format!("{path}[]");
            for item in items {
                walk(&p, item, depth + 1, visit);
            }
        }
        _ => {}
    }
}

/// `21` and `21.0` are not the same statement about a field: only a number
/// written without a fraction or an exponent is an integer.
fn type_of(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "number",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Object(_) => "object",
        Value::Array(_) => "array",
    }
}
