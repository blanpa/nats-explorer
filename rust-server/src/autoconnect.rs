//! Opens the saved connections marked "connect at start", and those the desktop
//! app had open before it restarted into another version.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use serde::Deserialize;

use crate::auth::Identity;
use crate::connection::{Config, scrub};
use crate::server::App;
use crate::settings::CONNECTIONS_KEY;

/// A connection as the UI stores it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    #[serde(flatten)]
    config: Config,
    #[serde(default)]
    auto_connect: bool,
    #[serde(default, deserialize_with = "crate::connection::null_default")]
    sys_topics: BTreeMap<String, bool>,
}

/// SYSTEM_TOPICS of the client.
fn system_topic(key: &str) -> Option<&'static str> {
    Some(match key {
        "sys" => "$SYS.>",
        "js" => "$JS.>",
        "kv" => "$KV.>",
        "srv" => "$SRV.>",
        _ => return None,
    })
}

pub async fn open_saved(app: Arc<App>) {
    let Some(settings) = &app.settings else {
        return;
    };
    let saved = tokio::task::block_in_place(|| settings.all());
    let saved = saved.and_then(|mut all| match all.remove(CONNECTIONS_KEY) {
        None => Ok(Vec::new()),
        Some(v) => serde_json::from_value::<Vec<Saved>>(v).map_err(|e| e.to_string()),
    });
    let saved = match saved {
        Ok(s) => s,
        Err(e) => return crate::log!("auto-connect: saved connections unreadable: {e}"),
    };
    let wanted = |s: &Saved| s.auto_connect || app.cfg.reopen.contains(&s.config.id);
    let owner = Identity::default();
    for s in saved.into_iter().filter(wanted) {
        let mut cfg = s.config;
        if cfg.subscriptions.is_empty() {
            cfg.subscriptions.push(">".into());
        }
        let topics = s.sys_topics.iter().filter(|(_, on)| **on);
        cfg.subscriptions
            .extend(topics.filter_map(|(k, _)| system_topic(k)).map(Into::into));
        let (id, name) = (cfg.id.clone(), cfg.name.clone());
        let shown = scrub(&name, &[std::slice::from_ref(&name), &cfg.servers].concat());
        if let Err(e) = tokio::task::block_in_place(|| app.take(&owner, &id, &shown)) {
            crate::log!("auto-connect {name:?}: {e}");
        }
        let started = Instant::now();
        let mut opened = app.store.connect(cfg.clone()).await;
        // The explorer may start before NATS does. A server that answers and
        // says no is not waited for: that would hide the answer.
        if let Err(e) = &opened
            && e.unreachable
        {
            crate::log!(
                "auto-connect {name:?}: {}; trying in the background until it answers",
                e.message
            );
            cfg.retry = true;
            opened = app.store.connect(cfg).await;
        }
        match opened {
            Ok(_) => {
                app.connected(&id).await;
                crate::log!(
                    "auto-connect {name:?}: opened in {} ms",
                    started.elapsed().as_millis()
                );
            }
            Err(e) => crate::log!("auto-connect {name:?}: {}", e.message),
        }
    }
}
