//! Why a connection was lost. The client only sees the socket close; the
//! server knows the reason and is asked for it once the connection is back.

use std::sync::LazyLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::Config;
use super::log::{fmt_bytes, fmt_duration};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Drop {
    pub at: i64,
    pub reason: String,
    /// The explorer did not take the messages as fast as they came.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub slow_consumer: bool,
    /// It was the subscriptions' connection; the API's stayed up.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,
}

const DEFAULT_MONITORING_PORT: u16 = 8222;

/// For the monitoring port and the like: plain requests, no redirects needed.
pub static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    crate::install_crypto();
    reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .expect("HTTP client")
});

/// The HTTP monitoring endpoint: an explicit URL, then an explicit port, then
/// 8222 on the host of the first server.
pub fn monitoring_base(cfg: &Config) -> Result<String, String> {
    if !cfg.monitoring_url.is_empty() {
        return Ok(cfg.monitoring_url.trim_end_matches('/').to_string());
    }
    let raw = cfg.servers.first().ok_or("no server configured")?;
    let full = if raw.contains("://") {
        raw.clone()
    } else {
        format!("nats://{raw}")
    };
    let u = url::Url::parse(&full).map_err(|e| format!("cannot parse server url: {e}"))?;
    let host = u.host_str().filter(|h| !h.is_empty()).ok_or_else(|| {
        format!(
            "cannot determine host from {:?}",
            super::log::redact_url(raw)
        )
    })?;
    let port = match cfg.monitoring_port {
        0 => DEFAULT_MONITORING_PORT,
        p => p,
    };
    Ok(format!("http://{host}:{port}"))
}

/// What the server remembers of a connection it closed.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ClosedConn {
    pub cid: u64,
    pub reason: String,
    uptime: String,
    rtt: String,
    pending_bytes: u64,
    out_msgs: u64,
    out_bytes: u64,
}

impl ClosedConn {
    /// Why it was closed and what the server had sent; what it sent and the
    /// explorer never read is what a drop costs.
    pub fn describe(&self, received: u64) -> String {
        let mut parts = vec![self.reason.clone()];
        if self.out_msgs > 0 {
            let mut sent = format!(
                "the server sent {} msgs, {}",
                self.out_msgs,
                fmt_bytes(self.out_bytes)
            );
            if !self.uptime.is_empty() && self.uptime != "0s" {
                sent += &format!(" in {}", self.uptime);
            }
            parts.push(sent);
        }
        if self.pending_bytes > 0 {
            parts.push(format!(
                "{} still queued for the explorer",
                fmt_bytes(self.pending_bytes)
            ));
        }
        if received > 0 && self.out_msgs > received {
            parts.push(format!("≈{} msgs never arrived", self.out_msgs - received));
        }
        if let Some(rtt) = crate::godur::parse(&self.rtt).filter(|d| !d.is_zero()) {
            parts.push(format!("rtt {}", fmt_duration(rtt)));
        }
        parts.join(" · ")
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Connz {
    server_id: String,
    connections: Vec<ClosedConn>,
}

impl Connz {
    fn find(self, server_id: &str, cid: u64) -> Option<ClosedConn> {
        if !self.server_id.is_empty() && self.server_id != server_id {
            return None;
        }
        self.connections
            .into_iter()
            .find(|c| c.cid == cid && !c.reason.is_empty())
    }
}

/// Looks a closed connection up on the server it was on: over the system
/// account when there is one, otherwise on the monitoring port. Neither is
/// required; without them the reason stays what the client saw.
pub async fn closed_reason(
    system: Option<async_nats::Client>,
    cfg: &Config,
    server_id: &str,
    cid: u64,
) -> Option<ClosedConn> {
    const WAIT: Duration = Duration::from_secs(3);
    if let Some(sys) = system {
        #[derive(Deserialize)]
        struct Reply {
            data: Connz,
        }
        let body = serde_json::json!({"cid": cid, "state": 1}).to_string();
        let ask = sys.request(format!("$SYS.REQ.SERVER.{server_id}.CONNZ"), body.into());
        if let Ok(Ok(msg)) = tokio::time::timeout(WAIT, ask).await
            && let Ok(r) = serde_json::from_slice::<Reply>(&msg.payload)
            && let Some(c) = r.data.find(server_id, cid)
        {
            return Some(c);
        }
    }
    let base = monitoring_base(cfg).ok()?;
    let res = HTTP
        .get(format!("{base}/connz?state=closed&cid={cid}"))
        .timeout(WAIT)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    res.json::<Connz>().await.ok()?.find(server_id, cid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitoring_endpoint() {
        let mut c = Config {
            servers: vec!["nats://u:p@host:4222".into()],
            ..Default::default()
        };
        assert_eq!(monitoring_base(&c).unwrap(), "http://host:8222");
        c.monitoring_port = 9000;
        assert_eq!(monitoring_base(&c).unwrap(), "http://host:9000");
        c.monitoring_url = "https://m/x/".into();
        assert_eq!(monitoring_base(&c).unwrap(), "https://m/x");
        assert!(monitoring_base(&Config::default()).is_err());
    }

    #[test]
    fn describes_the_loss() {
        let c = ClosedConn {
            reason: "Slow Consumer (Pending Bytes)".into(),
            uptime: "3s".into(),
            out_msgs: 100,
            out_bytes: 2048,
            ..Default::default()
        };
        assert_eq!(
            c.describe(60),
            "Slow Consumer (Pending Bytes) · the server sent 100 msgs, 2.0 KB in 3s · ≈40 msgs never arrived"
        );
    }
}
