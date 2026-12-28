//! Who is connected to whom: the routes inside a cluster, the gateways
//! between clusters, and the leaf nodes hanging off a server. Every server
//! describes its own side; both are kept, because they count different
//! directions and one can be missing.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;

use async_nats::Client;
use axum::extract::{Path, State};
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::Value;

use super::cluster::{fetch, num, ping_all, system};
use super::jetstream::text;
use crate::connection::{Managed, monitoring_base};
use crate::http::{ApiResult, json as answer, not_found};
use crate::server::App;

/// What one server said about itself and its connections.
#[derive(Default)]
struct Report {
    name: String,
    id: String,
    cluster: String,
    version: String,
    jetstream: bool,
    routes: Value,
    gateways: Value,
    leafs: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Server,
    /// Known only from the other side of a connection.
    Peer,
    Leaf,
}

#[derive(Debug, Serialize)]
struct Node {
    /// What the links refer to.
    id: String,
    name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    cluster: String,
    kind: Kind,
    #[serde(skip_serializing_if = "String::is_empty")]
    version: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    jetstream: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    account: String,
}

impl Node {
    fn new(name: &str, cluster: &str, kind: Kind) -> Self {
        Node {
            id: name.into(),
            name: name.into(),
            cluster: cluster.into(),
            kind,
            version: String::new(),
            jetstream: false,
            account: String::new(),
        }
    }
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Traffic {
    in_msgs: i64,
    out_msgs: i64,
    in_bytes: i64,
    out_bytes: i64,
}

impl Traffic {
    fn add(&mut self, c: &Value) {
        self.in_msgs += num(c, "in_msgs");
        self.out_msgs += num(c, "out_msgs");
        self.in_bytes += num(c, "in_bytes");
        self.out_bytes += num(c, "out_bytes");
    }

    fn of(c: &Value) -> Self {
        let mut t = Traffic::default();
        t.add(c);
        t
    }
}

#[derive(Debug, Default, Serialize)]
struct Route {
    server: String,
    remote: String,
    connections: usize,
    rtt: String,
    pending: i64,
    subscriptions: i64,
    configured: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    compression: String,
    #[serde(flatten)]
    traffic: Traffic,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Gateway {
    server: String,
    cluster: String,
    remote: String,
    direction: &'static str,
    configured: bool,
    connected: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    remote_server: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    address: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    rtt: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    uptime: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    idle: String,
    pending: i64,
    subscriptions: i64,
    #[serde(flatten)]
    traffic: Traffic,
}

#[derive(Debug, Serialize)]
struct Leaf {
    server: String,
    name: String,
    account: String,
    address: String,
    rtt: String,
    spoke: bool,
    subscriptions: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    compression: String,
    #[serde(flatten)]
    traffic: Traffic,
}

#[derive(Default, Serialize)]
struct Topology {
    source: &'static str,
    nodes: Vec<Node>,
    routes: Vec<Route>,
    gateways: Vec<Gateway>,
    leafs: Vec<Leaf>,
    errors: Vec<String>,
}

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v[key].as_array().into_iter().flatten()
}

fn address(c: &Value) -> String {
    match (text(c, "ip"), num(c, "port")) {
        (ip, 0) => ip,
        (ip, _) if ip.is_empty() => ip,
        (ip, port) => format!("{ip}:{port}"),
    }
}

fn build(reports: &[Report]) -> Topology {
    let mut out = Topology::default();
    let mut nodes: BTreeMap<String, Node> = BTreeMap::new();
    let name_of = |id: String| {
        reports
            .iter()
            .find(|r| r.id == id)
            .map_or(id, |r| r.name.clone())
    };
    // What a server says about itself comes first and stays.
    for r in reports {
        let node = Node {
            version: r.version.clone(),
            jetstream: r.jetstream,
            ..Node::new(&r.name, &r.cluster, Kind::Server)
        };
        nodes.entry(r.name.clone()).or_insert(node);
    }
    let mut add = |n: Node| {
        let cluster = n.cluster.clone();
        let known = nodes.entry(n.id.clone()).or_insert(n);
        if known.cluster.is_empty() {
            known.cluster = cluster;
        }
    };
    for r in reports {
        // A route can be a pool of connections; they are one link.
        let mut routes: BTreeMap<String, Route> = BTreeMap::new();
        for c in list(&r.routes, "routes") {
            let remote = match text(c, "remote_name") {
                n if n.is_empty() => name_of(text(c, "remote_id")),
                n => n,
            };
            add(Node::new(&remote, &r.cluster, Kind::Peer));
            let route = routes.entry(remote.clone()).or_insert_with(|| Route {
                server: r.name.clone(),
                remote,
                rtt: text(c, "rtt"),
                compression: text(c, "compression"),
                ..Default::default()
            });
            route.connections += 1;
            route.configured |= c["is_configured"] == true;
            route.pending += num(c, "pending_size");
            route.subscriptions += num(c, "subscriptions");
            route.traffic.add(c);
        }
        out.routes.extend(routes.into_values());

        let outbound = r.gateways["outbound_gateways"]
            .as_object()
            .into_iter()
            .flatten();
        let outbound = outbound.map(|(remote, g)| (remote, "outbound", g));
        let inbound = r.gateways["inbound_gateways"]
            .as_object()
            .into_iter()
            .flatten();
        let inbound = inbound.flat_map(|(remote, l)| {
            l.as_array()
                .into_iter()
                .flatten()
                .map(move |g| (remote, "inbound", g))
        });
        for (remote, direction, g) in outbound.chain(inbound) {
            let c = &g["connection"];
            let mut gateway = Gateway {
                server: r.name.clone(),
                cluster: text(&r.gateways, "name"),
                remote: remote.clone(),
                direction,
                configured: g["configured"] == true,
                connected: c.is_object(),
                ..Default::default()
            };
            if gateway.connected {
                gateway.remote_server = name_of(text(c, "name"));
                gateway.address = address(c);
                gateway.rtt = text(c, "rtt");
                gateway.uptime = text(c, "uptime");
                gateway.idle = text(c, "idle");
                gateway.pending = num(c, "pending_bytes");
                gateway.subscriptions = num(c, "subscriptions");
                gateway.traffic = Traffic::of(c);
                add(Node::new(&gateway.remote_server, remote, Kind::Peer));
            }
            out.gateways.push(gateway);
        }

        for c in list(&r.leafs, "leafs") {
            let name = match text(c, "name") {
                n if n.is_empty() => address(c),
                n => n,
            };
            let account = text(c, "account");
            add(Node {
                account: account.clone(),
                ..Node::new(&name, "", Kind::Leaf)
            });
            out.leafs.push(Leaf {
                server: r.name.clone(),
                name,
                account,
                address: address(c),
                rtt: text(c, "rtt"),
                spoke: c["is_spoke"] == true,
                subscriptions: num(c, "subscriptions"),
                compression: text(c, "compression"),
                traffic: Traffic::of(c),
            });
        }
    }
    out.nodes = nodes.into_values().collect();
    out.nodes
        .sort_by(|a, b| (&a.cluster, &a.id).cmp(&(&b.cluster, &b.id)));
    out.routes
        .sort_by(|a, b| (&a.server, &a.remote).cmp(&(&b.server, &b.remote)));
    // Outbound first.
    out.gateways.sort_by(|a, b| {
        (&a.server, &a.remote, Reverse(a.direction)).cmp(&(
            &b.server,
            &b.remote,
            Reverse(b.direction),
        ))
    });
    out.leafs
        .sort_by(|a, b| (&a.server, &a.name).cmp(&(&b.server, &b.name)));
    out
}

pub async fn topology(State(app): State<Arc<App>>, Path(conn): Path<String>) -> ApiResult {
    let conn = app
        .store
        .get(&conn)
        .ok_or_else(|| not_found("connection not found"))?;
    let (source, reports, errors) = match system(&conn) {
        Ok(client) => {
            let (reports, errors) = ask_servers(&client).await;
            ("system", reports, errors)
        }
        Err(why) => {
            let mut errors: Vec<_> = why.into_iter().collect();
            let report = ask_monitoring(&conn).await;
            errors.push(match &report {
                Ok(_) => "only the connected server is asked: add system-account credentials to the connection to see every server's side".into(),
                Err(e) => e.clone(),
            });
            ("monitoring", report.into_iter().collect(), errors)
        }
    };
    answer(Topology {
        source,
        errors,
        ..build(&reports)
    })
}

/// Asks every server, one ping for each kind, and pairs the answers up.
async fn ask_servers(client: &Client) -> (Vec<Report>, Vec<String>) {
    let mut reports: IndexMap<String, Report> = IndexMap::new();
    let mut errors = Vec::new();
    let (routes, gateways, leafs) = tokio::join!(
        ping_all(client, "ROUTEZ", ""),
        ping_all(client, "GATEWAYZ", ""),
        ping_all(client, "LEAFZ", ""),
    );
    for (kind, replies) in [("ROUTEZ", routes), ("GATEWAYZ", gateways), ("LEAFZ", leafs)] {
        let replies = replies.unwrap_or_else(|e| {
            errors.push(format!("{kind}: {e}"));
            Vec::new()
        });
        for mut r in replies {
            let server = &r["server"];
            let id = text(server, "id");
            if id.is_empty() {
                continue;
            }
            let report = reports.entry(id.clone()).or_insert_with(|| Report {
                id,
                name: text(server, "name"),
                cluster: text(server, "cluster"),
                version: text(server, "ver"),
                jetstream: server["jetstream"] == true,
                ..Default::default()
            });
            let data = r["data"].take();
            match kind {
                "ROUTEZ" => report.routes = data,
                "GATEWAYZ" => report.gateways = data,
                _ => report.leafs = data,
            }
        }
    }
    if reports.is_empty() && errors.is_empty() {
        errors.push("no server answered the system pings: the system-account user probably lacks permission".into());
    }
    (reports.into_values().collect(), errors)
}

async fn ask_monitoring(conn: &Managed) -> Result<Report, String> {
    let base = monitoring_base(&conn.config())?;
    let varz = fetch(&format!("{base}/varz")).await?;
    let part = async |name: &str| fetch(&format!("{base}/{name}")).await.unwrap_or_default();
    let (routes, gateways, leafs) = tokio::join!(part("routez"), part("gatewayz"), part("leafz"));
    Ok(Report {
        name: text(&varz, "server_name"),
        id: text(&varz, "server_id"),
        cluster: text(&varz["cluster"], "name"),
        version: text(&varz, "version"),
        jetstream: !varz["jetstream"].is_null(),
        routes,
        gateways,
        leafs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two servers of "hub" with a pool of routes, a gateway to a cluster
    /// whose server did not answer, and a leaf node.
    #[test]
    fn both_sides_make_one_picture() {
        let reports = [
            Report {
                name: "hub-a".into(),
                id: "IDA".into(),
                cluster: "hub".into(),
                jetstream: true,
                routes: json!({"routes":[
                    {"remote_id":"IDB","remote_name":"hub-b","is_configured":true,"rtt":"1ms","in_msgs":2,"out_msgs":3},
                    {"remote_id":"IDB","remote_name":"hub-b","rtt":"1ms","in_msgs":5,"out_msgs":7}]}),
                gateways: json!({"name":"hub",
                    "outbound_gateways":{"edge":{"configured":true,"connection":
                        {"name":"IDE","ip":"10.0.0.9","port":7222,"rtt":"2ms","out_msgs":4}}},
                    "inbound_gateways":{"edge":[{"configured":false,"connection":{"name":"IDE","in_msgs":6}}]}}),
                leafs: json!({"leafs":[]}),
                ..Default::default()
            },
            Report {
                name: "hub-b".into(),
                id: "IDB".into(),
                cluster: "hub".into(),
                routes: json!({"routes":[{"remote_id":"IDA","remote_name":"","in_msgs":10,"out_msgs":7}]}),
                leafs: json!({"leafs":[{"name":"leaf-1","account":"APP","ip":"10.0.0.3","port":4000,"in_msgs":1}]}),
                ..Default::default()
            },
        ];
        let t = build(&reports);
        let kinds: Vec<_> = t.nodes.iter().map(|n| (n.id.as_str(), n.kind)).collect();
        assert_eq!(
            kinds,
            [
                ("leaf-1", Kind::Leaf),
                ("IDE", Kind::Peer),
                ("hub-a", Kind::Server),
                ("hub-b", Kind::Server)
            ]
        );
        let [a, b] = &t.routes[..] else {
            panic!("{:?}", t.routes)
        };
        assert_eq!(
            (a.remote.as_str(), a.connections, a.configured),
            ("hub-b", 2, true)
        );
        assert_eq!((a.traffic.in_msgs, a.traffic.out_msgs), (7, 10));
        assert_eq!((b.server.as_str(), b.remote.as_str()), ("hub-b", "hub-a"));
        let [out, inn] = &t.gateways[..] else {
            panic!("{:?}", t.gateways)
        };
        assert_eq!(
            (out.direction, out.address.as_str()),
            ("outbound", "10.0.0.9:7222")
        );
        assert_eq!((inn.direction, inn.traffic.in_msgs), ("inbound", 6));
        assert_eq!(t.leafs.len(), 1);
        assert_eq!(
            (t.leafs[0].server.as_str(), t.leafs[0].address.as_str()),
            ("hub-b", "10.0.0.3:4000")
        );
    }

    #[test]
    fn a_gateway_that_is_down_is_listed() {
        let t = build(&[Report {
            name: "a".into(),
            id: "A".into(),
            gateways: json!({"name":"c","outbound_gateways":{"far":{"configured":true}}}),
            ..Default::default()
        }]);
        assert!(t.gateways[0].configured && !t.gateways[0].connected);
        assert_eq!(t.gateways[0].remote, "far");
    }
}
