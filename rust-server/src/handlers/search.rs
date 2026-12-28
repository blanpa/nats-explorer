//! GET /api/search: finds subjects, streams, buckets, keys, stores and
//! objects by name while someone types.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use futures_util::StreamExt;
use serde::Serialize;

use super::jetstream::{Js, text};
use super::matching::patterns;
use crate::http::{ApiResult, Params, json as answer};
use crate::server::App;

/// The keys and objects are read bucket by bucket, as far as the time goes.
const BUDGET: Duration = Duration::from_secs(3);
const PER_KIND: usize = 20;
const MAX_QUERY: usize = 200;

#[derive(Debug, Serialize)]
struct Hit {
    kind: &'static str,
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    item: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    detail: String,
}

#[derive(Default, Serialize)]
struct Found {
    hits: Vec<Hit>,
    /// The time ran out, or a kind was cut at its limit.
    partial: bool,
    errors: Vec<String>,
    #[serde(skip)]
    count: HashMap<&'static str, usize>,
}

impl Found {
    /// False once the kind has enough.
    fn add(&mut self, kind: &'static str, name: &str, item: &str, detail: &str) -> bool {
        let n = self.count.entry(kind).or_default();
        if *n == PER_KIND {
            self.partial = true;
            return false;
        }
        *n += 1;
        self.hits.push(Hit {
            kind,
            name: name.into(),
            item: item.into(),
            detail: detail.into(),
        });
        true
    }
}

pub async fn search(State(app): State<Arc<App>>, q: Params) -> ApiResult {
    let needle = q.get("q").trim().to_lowercase();
    let mut found = Found::default();
    if needle.is_empty() || needle.len() > MAX_QUERY {
        return answer(found);
    }
    if let Some(m) = app.manager(q.conn()) {
        for s in m.find_subjects(&needle, PER_KIND + 1) {
            found.add("subject", &s, "", "");
        }
    }
    match Js::of(&app, &q) {
        // The subjects are still worth an answer.
        Err(e) => found.errors.push(e.1),
        Ok(js) => {
            if tokio::time::timeout(BUDGET, look(&js, &needle, &mut found))
                .await
                .is_err()
            {
                found.partial = true;
            }
        }
    }
    answer(found)
}

async fn look(js: &Js, needle: &str, found: &mut Found) {
    let streams = js.streams().await.unwrap_or_else(|e| {
        found.errors.push(format!("streams: {e}"));
        Vec::new()
    });
    let hit = |s: &str| s.to_lowercase().contains(needle);
    let (mut buckets, mut stores) = (Vec::new(), Vec::new());
    for si in &streams {
        let name = text(&si["config"], "name");
        if let Some(b) = name.strip_prefix("KV_") {
            if hit(b) {
                found.add("bucket", b, "", "");
            }
            buckets.push(b.to_string());
        } else if let Some(s) = name.strip_prefix("OBJ_") {
            if hit(s) {
                found.add("store", s, "", "");
            }
            stores.push(s.to_string());
        } else if hit(&name) {
            found.add("stream", &name, "", "");
        } else if let Some(s) = patterns(&si["config"]["subjects"]).iter().find(|s| hit(s)) {
            found.add("stream", &name, "", s);
        }
    }
    buckets.sort();
    stores.sort();
    let cx = js.context();
    'buckets: for b in &buckets {
        let Ok(kv) = cx.get_key_value(b).await else {
            continue;
        };
        let Ok(mut keys) = kv.keys().await else {
            continue;
        };
        while let Some(Ok(k)) = keys.next().await {
            if hit(&k) && !found.add("key", b, &k, "") {
                break 'buckets;
            }
        }
    }
    'stores: for s in &stores {
        let Ok(store) = cx.get_object_store(s).await else {
            continue;
        };
        let Ok(mut objects) = store.list().await else {
            continue;
        };
        while let Some(Ok(o)) = objects.next().await {
            if hit(&o.name) && !found.add("object", s, &o.name, "") {
                break 'stores;
            }
        }
    }
}
