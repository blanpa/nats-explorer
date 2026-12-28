//! GET /api/match: who would receive a message on one concrete subject.

use std::sync::Arc;

use axum::extract::State;
use serde_json::{Value, json};

use super::jetstream::{Js, text};
use crate::filter::check_schema;
use crate::http::{ApiResult, Params, bad_request, json as answer};
use crate::message::Kind;
use crate::server::App;
use crate::subject;

pub async fn find(State(app): State<Arc<App>>, q: Params) -> ApiResult {
    let subj = q.get("subject");
    if subj.is_empty() {
        return Err(bad_request("subject is required"));
    }
    if subj.contains([' ', '\t', '*', '>']) {
        return Err(bad_request("give one concrete subject, without wildcards"));
    }
    let mut out = json!({ "subject": subj, "streams": [], "jetStream": false });
    let (_, pattern) = check_schema(subj, Kind::Json, None);
    if !pattern.is_empty() {
        out["schemaPattern"] = pattern.into();
    }
    // No JetStream is an answer, not a failure: an empty list alone would
    // read as "no stream stores this".
    let js = match Js::of(&app, &q) {
        Ok(js) => js,
        Err(e) => {
            out["error"] = e.1.into();
            return answer(out);
        }
    };
    out["jetStream"] = true.into();
    let mut streams = Vec::new();
    for si in js.streams().await.unwrap_or_default() {
        let hit = matching(patterns(&si["config"]["subjects"]), subj);
        if hit.is_empty() {
            continue;
        }
        let name = text(&si["config"], "name");
        let (mut consumers, mut filtered) = (Vec::new(), 0);
        for ci in js.consumers(&name).await.unwrap_or_default() {
            let cfg = &ci["config"];
            let filters = filters(cfg);
            let unfiltered = filters.is_empty();
            let hit = matching(filters, subj);
            if hit.is_empty() && !unfiltered {
                filtered += 1;
                continue;
            }
            let mut c = json!({ "name": ci["name"], "subjects": (!unfiltered).then_some(hit) });
            if cfg["deliver_subject"].is_string() {
                c["push"] = true.into();
            }
            consumers.push(c);
        }
        streams.push(
            json!({ "name": name, "subjects": hit, "consumers": consumers, "filtered": filtered }),
        );
    }
    out["streams"] = streams.into();
    answer(out)
}

pub fn patterns(v: &Value) -> Vec<String> {
    let list = v.as_array().into_iter().flatten();
    list.filter_map(Value::as_str).map(Into::into).collect()
}

/// A consumer's filters, whichever of the two ways they were set.
pub fn filters(cfg: &Value) -> Vec<String> {
    let mut out = patterns(&cfg["filter_subjects"]);
    if out.is_empty() {
        out.extend(
            cfg["filter_subject"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(Into::into),
        );
    }
    out
}

fn matching(mut patterns: Vec<String>, subj: &str) -> Vec<String> {
    patterns.retain(|p| subject::matches(p, subj));
    patterns
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumer_filters() {
        assert!(filters(&json!({})).is_empty());
        assert!(filters(&json!({"filter_subject":""})).is_empty());
        assert_eq!(filters(&json!({"filter_subject":"a.*"})), ["a.*"]);
        let two = filters(&json!({"filter_subjects":["a.*","b.>"]}));
        assert_eq!(matching(two, "b.c.d"), ["b.>"]);
    }
}
