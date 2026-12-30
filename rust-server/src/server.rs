//! The application: what the requests share, the routes, and the wiring
//! between connections, subscriptions and browser tabs.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::serve::ListenerExt;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;

use crate::alerts::{self, Engine};
use crate::auth::{self, Auth, Identity, oidc, tokens};
use crate::config::Config;
use crate::connection::{Status, Store, null_default};
use crate::handlers::{
    bundle, cluster, connection, consumers, history as recorded, kv, live, matching, monitoring,
    objects, publish, run, search, services, settings as ui_settings, stream_backup, streams,
    topology,
};
use crate::history::persistence::{Persistence, PersistenceOptions, SETTINGS_KEY};
use crate::history::{History, owner::Owner};
use crate::http::{self, ApiError, ApiResult, Caller, Params, error, host, json as answer};
use crate::message::Kind;
use crate::schema::{self, pinned};
use crate::settings::{CONNECTIONS_KEY, Settings};
use crate::subscription::{Event, Manager, View};
use crate::ui::{self, Ui};
use crate::update::api as update;
use crate::ws::{Allow, Client, Hub, MAX_MESSAGE, Rights};
use crate::{audit, autoconnect, contexts, filter, godur, metrics, version};

/// The largest JSON body: a message as large as a server takes, in base64.
pub const MAX_BODY: usize = 100 << 20;

/// What a tab looks at. Kept here for managers that start later.
#[derive(Default)]
struct Tab {
    focus: Vec<String>,
    view: Option<View>,
}

pub struct App {
    pub cfg: Config,
    pub ui: Ui,
    pub store: Arc<Store>,
    pub history: Arc<History>,
    pub persistence: Persistence,
    pub hub: Arc<Hub>,
    pub auth: Auth,
    pub settings: Option<Arc<Settings>>,
    pub audit: audit::Log,
    pub pinned: Arc<pinned::Registry>,
    pub alerts: Arc<Engine>,
    pub bundles: Mutex<HashMap<String, Arc<bundle::Bundle>>>,
    watches: live::Watches,
    managers: RwLock<HashMap<String, Arc<Manager>>>,
    tabs: Mutex<HashMap<u64, Tab>>,
}

/// A websocket event about one connection.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ConnEvent<'a, T> {
    r#type: &'static str,
    conn_id: &'a str,
    #[serde(flatten)]
    body: T,
}

#[derive(Serialize)]
struct Data<T> {
    data: T,
}

#[derive(Serialize)]
struct Tree<E, R> {
    full: bool,
    data: E,
    removed: R,
}

#[derive(Serialize)]
struct Connections {
    r#type: &'static str,
    data: Vec<Status>,
}

/// What the "connections" event says to one tab.
fn connections_for(statuses: &[Status], client: &Client) -> Connections {
    let visible = statuses.iter().filter(|s| client.may_see(&s.id));
    Connections {
        r#type: "connections",
        data: visible.cloned().collect(),
    }
}

impl App {
    pub async fn new(mut cfg: Config) -> Result<Arc<App>, String> {
        let settings = cfg.settings.take();
        let oidc = match cfg.oidc.take() {
            None => None,
            Some(o) => {
                let issuer = o.issuer.clone();
                let provider = oidc::Provider::discover(o).await?;
                crate::log!("Single sign-on through {issuer}");
                Some(provider)
            }
        };
        let users = std::mem::take(&mut cfg.users);
        let auth = Auth::new(cfg.auth_token.clone(), users, oidc, settings.clone());

        let history = Arc::new(History::new(cfg.history_bytes));
        let persistence = open_database(&cfg, &settings, &history)?;
        let pinned = Arc::new(pinned::Registry::load(settings.as_deref()));
        let checker = pinned.clone();
        filter::set_schema_checker(Some(Arc::new(
            move |subject: &str, kind: Kind, payload: Option<&[u8]>| {
                checker.check(subject, kind, payload)
            },
        )));

        let hub = Arc::new(Hub::default());
        let tabs = hub.clone();
        let changed = move |active: Vec<alerts::Alert>, events: Vec<alerts::Event>| {
            tabs.broadcast_each(|c| Some(alerts::api::Push::new(&active, &events, c)));
        };
        if !cfg.smtp.host.is_empty() {
            crate::log!("Alert emails go through {}", cfg.smtp.host);
        }
        let alerts = Engine::new(cfg.smtp.clone(), Box::new(changed));
        if let Some(s) = &settings {
            alerts::api::load(&alerts, s);
        }
        tokio::spawn(alerts.clone().run());

        let app = Arc::new(App {
            ui: Ui::find(cfg.public_path.as_deref()),
            store: Store::new(),
            history,
            persistence,
            hub,
            auth,
            audit: audit::Log::new(settings.as_ref().map(|s| s.dir().join("audit.log"))),
            pinned,
            alerts,
            bundles: Default::default(),
            watches: Default::default(),
            managers: Default::default(),
            tabs: Default::default(),
            settings,
            cfg,
        });
        app.listen();
        if app.settings.is_some() {
            tokio::spawn(autoconnect::open_saved(app.clone()));
        }
        Ok(app)
    }

    /// Hears what the connections and the tabs have to say.
    fn listen(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let _ = self.store.on_change.set(Box::new(move || {
            if let Some(app) = weak.upgrade() {
                let statuses = app.store.statuses();
                app.hub
                    .broadcast_each(|c| Some(connections_for(&statuses, c)));
            }
        }));
        let weak = Arc::downgrade(self);
        // The server keeps refusing the live connection: its subscriptions
        // move to the one of the API.
        let _ = self.store.on_live_moved.set(Box::new(move |id| {
            let (Some(app), id) = (weak.upgrade(), id.to_string()) else {
                return;
            };
            tokio::spawn(async move {
                let moved = async {
                    let manager = app.manager(&id).ok_or("no subscriptions")?;
                    let client = app.store.client(&id)?;
                    let subjects = or_all(app.store.status(&id).subscriptions);
                    manager
                        .set_subjects(&client, &app.inbox(&id), &subjects)
                        .await
                };
                if let Err(e) = moved.await {
                    crate::log!("moving the subscriptions of {id}: {e}");
                }
            });
        }));
        let weak = Arc::downgrade(self);
        let _ = self.hub.on_message.set(Box::new(move |client, text| {
            if let Some(app) = weak.upgrade() {
                app.command(client, text);
            }
        }));
        let weak = Arc::downgrade(self);
        let _ = self.hub.on_disconnect.set(Box::new(move |client| {
            if let Some(app) = weak.upgrade() {
                app.watches.stop_all(client.id);
                app.tabs.lock().remove(&client.id);
                for m in app.managers() {
                    m.remove_client(client.id);
                }
            }
        }));
    }

    /// One command of a tab.
    fn command(self: &Arc<Self>, client: &Arc<Client>, text: &str) {
        #[derive(Deserialize)]
        struct Kind {
            #[serde(default)]
            r#type: String,
        }
        #[derive(Deserialize)]
        struct Focus {
            #[serde(default, deserialize_with = "null_default")]
            subjects: Vec<String>,
            /// The older form, for one subject.
            #[serde(default)]
            subject: String,
        }
        let Ok(kind) = serde_json::from_str::<Kind>(text) else {
            return;
        };
        match kind.r#type.as_str() {
            "focus" => {
                let Ok(mut f) = serde_json::from_str::<Focus>(text) else {
                    return;
                };
                if f.subjects.is_empty() && !f.subject.is_empty() {
                    f.subjects.push(f.subject);
                }
                let mut tabs = self.tabs.lock();
                for m in self.managers() {
                    m.set_focus(client.id, f.subjects.clone());
                }
                tabs.entry(client.id).or_default().focus = f.subjects;
            }
            "view" => {
                let Ok(view) = serde_json::from_str::<View>(text) else {
                    return;
                };
                // An empty tree would look like "nothing matches".
                let error = filter::compile_opt(view.expr.trim()).err();
                let event =
                    json!({ "type": "filter-error", "error": error.as_deref().unwrap_or("") });
                self.hub.send(client, &event);
                if error.is_some() {
                    return;
                }
                let mut tabs = self.tabs.lock();
                for m in self.managers() {
                    m.set_view(client.id, view.clone());
                }
                tabs.entry(client.id).or_default().view = Some(view);
            }
            _ => {
                let Ok(cmd) = serde_json::from_str::<live::Command>(text) else {
                    return;
                };
                if client.may_see(&cmd.conn_id) {
                    self.watches.handle(self, client, cmd);
                }
            }
        }
    }

    pub fn allows(&self, id: &Identity, conn: &str) -> bool {
        !id.is_restricted() || id.allows(conn, &self.store.status(conn).name)
    }

    /// Notes the name a connection is opened under, unless its id belongs to
    /// one the account may not see, open or closed: what was recorded under
    /// the id would become readable with it.
    pub fn take(&self, id: &Identity, conn: &str, name: &str) -> Result<bool, String> {
        if !id.is_restricted() {
            return self.history.claim(conn, name, None);
        }
        let may = self.may_take(id, conn)?;
        self.history.claim(conn, name, Some(&may))
    }

    /// Asks the same without taking it.
    pub fn is_free(&self, id: &Identity, conn: &str) -> Result<bool, String> {
        if !id.is_restricted() {
            return Ok(true);
        }
        let may = self.may_take(id, conn)?;
        self.history.owner(conn).map(may)
    }

    fn may_take(&self, id: &Identity, conn: &str) -> Result<impl Fn(Owner) -> bool, String> {
        let open = self.store.status(conn).name;
        let saved = self.settings.as_ref().and_then(|s| s.get(CONNECTIONS_KEY));
        let entries = saved.iter().filter_map(Value::as_array).flatten();
        let entries = entries.filter(|c| c["id"].as_str() == Some(conn));
        let saved: Vec<_> = entries.map(|c| c["name"].as_str().unwrap_or("")).collect();
        let visible = (open.is_empty() || id.allows(conn, &open))
            && saved.iter().all(|name| id.allows(conn, name));
        let known = !saved.is_empty();
        Ok(move |owner: Owner| {
            visible
                && match owner {
                    Owner::Nobody => true,
                    Owner::Name(name) => id.allows(conn, &name),
                    // Only the saved name can say.
                    Owner::Unnamed => known || id.allows(conn, ""),
                }
        })
    }

    /// The connections a caller may see.
    pub fn visible(&self, id: &Identity) -> Vec<Status> {
        let mut all = self.store.statuses();
        all.retain(|s| id.allows(&s.id, &s.name));
        all
    }

    pub fn manager(&self, conn: &str) -> Option<Arc<Manager>> {
        self.managers.read().get(conn).cloned()
    }

    pub fn managers(&self) -> Vec<Arc<Manager>> {
        self.managers.read().values().cloned().collect()
    }

    /// A manager that reports to the tabs and the alerts. It takes part once
    /// it is added.
    pub fn new_manager(&self, conn: &str) -> Arc<Manager> {
        let (hub, alerts) = (self.hub.clone(), self.alerts.clone());
        let on_event = move |conn: &Arc<str>, event: Event| match event {
            Event::Record(r) => alerts.observe(conn, r),
            Event::Batch { client, messages } => {
                let body = Data { data: messages };
                hub.send_to(
                    client,
                    conn,
                    &ConnEvent {
                        r#type: "message-batch",
                        conn_id: conn,
                        body,
                    },
                );
            }
            Event::Stats(stats) => {
                let body = Data { data: stats };
                hub.broadcast(
                    Some(conn),
                    &ConnEvent {
                        r#type: "stats",
                        conn_id: conn,
                        body,
                    },
                );
            }
            Event::Tree { client, update } => {
                let body = Tree {
                    full: update.full,
                    data: update.entries,
                    removed: update.removed,
                };
                hub.send_to(
                    client,
                    conn,
                    &ConnEvent {
                        r#type: "subject-tree",
                        conn_id: conn,
                        body,
                    },
                );
            }
        };
        Manager::new(conn, self.history.clone(), Arc::new(on_event))
    }

    pub fn add_manager(&self, m: Arc<Manager>) {
        let tabs = self.tabs.lock();
        for (id, tab) in tabs.iter() {
            m.set_focus(*id, tab.focus.clone());
            if let Some(v) = &tab.view {
                m.set_view(*id, v.clone());
            }
        }
        self.managers.write().insert(m.conn_id.to_string(), m);
    }

    fn inbox(&self, conn: &str) -> String {
        self.store
            .get(conn)
            .map(|c| c.inbox_prefix().to_string())
            .unwrap_or_default()
    }

    /// Subscribes to the patterns of a connection that was opened.
    pub async fn connected(&self, conn: &str) {
        let Some(managed) = self.store.get(conn) else {
            return;
        };
        let Ok(client) = self.store.live_client(conn).await else {
            return;
        };
        let manager = self.new_manager(conn);
        let subjects = or_all(managed.config().subscriptions);
        match manager
            .start(Some(&client), managed.inbox_prefix(), &subjects)
            .await
        {
            Ok(()) => self.add_manager(manager),
            Err(e) => crate::log!("subscription manager for {conn}: {e}"),
        }
    }

    pub async fn disconnected(&self, conn: &str) {
        let manager = self.managers.write().remove(conn);
        if let Some(m) = manager {
            m.stop().await;
        }
        self.alerts.forget(conn);
    }

    pub async fn stop_managers(&self) {
        let all = std::mem::take(&mut *self.managers.write());
        for m in all.into_values() {
            m.stop().await;
        }
    }

    /// Swaps the patterns in place: what stays keeps its history, its
    /// counters and its place in the tree.
    pub async fn subscriptions_changed(&self, conn: &str, subjects: &[String]) {
        let manager = self.manager(conn);
        let inbox = self.inbox(conn);
        // Nothing subscribed needs no connection of its own.
        if subjects.is_empty() {
            if let (Some(m), Ok(client)) = (manager, self.store.client(conn))
                && let Err(e) = m.set_subjects(&client, &inbox, &[]).await
            {
                crate::log!("changing subscriptions of {conn}: {e}");
                self.disconnected(conn).await;
            }
            self.store.release_live(conn);
            return;
        }
        if let (Some(m), Ok(client)) = (manager, self.store.live_client(conn).await) {
            match m.set_subjects(&client, &inbox, subjects).await {
                Ok(()) => return,
                Err(e) => crate::log!("changing subscriptions of {conn}: {e}"),
            }
        }
        self.disconnected(conn).await;
        self.connected(conn).await;
    }

    /// Stops everything, the database last: it still takes what arrived.
    pub async fn close(&self) {
        self.stop_managers().await;
        self.store.disconnect_all();
        tokio::task::block_in_place(|| self.persistence.close());
    }
}

fn or_all(subjects: Vec<String>) -> Vec<String> {
    if subjects.is_empty() {
        vec![">".into()]
    } else {
        subjects
    }
}

/// The choice comes from HISTORY_DB, else from the settings, else it is off.
fn open_database(
    cfg: &Config,
    settings: &Option<Arc<Settings>>,
    history: &Arc<History>,
) -> Result<Persistence, String> {
    let h = &cfg.history;
    let mut options = PersistenceOptions {
        path: h.path.clone(),
        retention: h.retention,
        managed: h.managed,
        enabled: h.on,
        full_text: h.full_text,
        filter: h.filter.clone(),
        queue_bytes: h.queue_bytes,
        max_bytes: h.max_bytes,
        save: None,
    };
    if let Some(s) = settings.clone().filter(|_| !h.managed) {
        if let Some(saved) = s
            .get(SETTINGS_KEY)
            .and_then(|v| serde_json::from_value(v).ok())
        {
            options.apply(saved);
        }
        options.save = Some(Box::new(move |c| s.set(SETTINGS_KEY, json!(c))));
    }
    let (persistence, opened) = Persistence::new(history.clone(), options);
    match opened {
        // An instruction that cannot be followed is a mistake to fix.
        Err(e) if h.managed => return Err(e),
        Err(e) => crate::log!("Persistent history stays off: {e}"),
        Ok(()) => {
            if let Some(db) = history.db() {
                let keep = match db.retention() {
                    d if d.is_zero() => "every message kept, no retention".into(),
                    d => format!("retention {}", godur::format(d)),
                };
                crate::log!("Persistent history in {} ({keep})", h.path);
            }
        }
    }
    Ok(persistence)
}

/// GET /api/app: what kind of installation this is, so the UI knows where
/// state lives.
async fn info(State(app): State<Arc<App>>) -> ApiResult {
    let db = app.history.db();
    let mut out = json!({
        "mode": if app.cfg.updater.is_some() { "desktop" } else { "server" },
        "storage": "browser",
        "version": version::VERSION,
        "commit": version::commit(),
        "source": version::source_url(&app.cfg.source_url),
        "historyDb": db.is_some(),
    });
    if let Some(db) = db {
        out["historyRetention"] = godur::format(db.retention()).into();
    }
    // The desktop app is no server, wherever it runs.
    if let Some(d) = version::deployment().filter(|_| app.cfg.updater.is_none()) {
        out["deployment"] = d.into();
    }
    if let Some(s) = &app.settings {
        out["storage"] = "file".into();
        out["configDir"] = json!(s.dir());
        out["secrets"] = s.secrets_name().into();
    }
    answer(out)
}

/// The desktop app has no login: any page in the user's browser reaches its
/// port. It answers only to a loopback address, which a site that points its own
/// name there (DNS rebinding) does not ask for, and to no page but its own.
async fn only_the_app(State(app): State<Arc<App>>, req: Request, next: Next) -> Response {
    let headers = req.headers();
    let host = host(headers);
    let name = host.rsplit_once(':').map_or(host, |(name, _)| name);
    let origin = http::header(headers, "origin");
    let own = matches!(name, "127.0.0.1" | "localhost")
        && (origin.is_empty() || origin == format!("http://{host}"));
    if own || app.cfg.updater.is_none() {
        return next.run(req).await;
    }
    ApiError(
        StatusCode::FORBIDDEN,
        "only the app itself is answered".into(),
    )
    .into_response()
}

/// A page of another site must not read along with the user's session.
fn same_origin(headers: &HeaderMap) -> bool {
    let origin = http::header(headers, "origin");
    if origin.is_empty() {
        return true;
    }
    let Ok(uri) = origin.parse::<Uri>() else {
        return false;
    };
    let Some(authority) = uri.authority() else {
        return false;
    };
    let local = matches!(authority.host(), "localhost" | "127.0.0.1" | "[::1]");
    local || authority.as_str().eq_ignore_ascii_case(host(headers))
}

async fn websocket(
    State(app): State<Arc<App>>,
    Caller(id): Caller,
    q: Params,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let binary = q.get("enc") == "msgpack";
    let gate = app.clone();
    let runs_server = id.runs_server();
    let allow: Allow = id.is_restricted().then(|| {
        Arc::new(move |conn: &str| gate.allows(&id, conn))
            as Arc<dyn Fn(&str) -> bool + Send + Sync>
    });
    upgrade
        .max_message_size(MAX_MESSAGE)
        .on_upgrade(async move |socket| {
            let hello = |client: &Arc<Client>| {
                app.hub
                    .send(client, &connections_for(&app.store.statuses(), client));
            };
            let rights = Rights { allow, runs_server };
            app.hub.serve(socket, binary, rights, hello).await;
        })
}

async fn no_route() -> ApiResult {
    error(StatusCode::NOT_FOUND, "not found")
}

fn api(app: &Arc<App>) -> Router<Arc<App>> {
    let streams = Router::new()
        .route("/streams", get(streams::list).post(streams::create))
        .route("/streams-restore", post(stream_backup::restore))
        .route(
            "/streams/{a}",
            get(streams::get)
                .put(streams::update)
                .delete(streams::delete),
        )
        .route("/streams/{a}/purge", post(streams::purge))
        .route("/streams/{a}/messages", get(streams::messages))
        .route("/streams/{a}/messages/{b}", delete(streams::delete_message))
        .route("/streams/{a}/gaps", get(streams::gaps))
        .route("/streams/{a}/series", get(streams::series))
        .route("/streams/{a}/seq", get(streams::seq_at_time))
        .route("/streams/{a}/last", get(streams::last_message))
        .route("/streams/{a}/config", get(streams::config))
        .route("/streams/{a}/seal", post(streams::seal))
        .route("/streams/{a}/backup", get(stream_backup::backup))
        .route("/streams/{a}/stepdown", post(streams::step_down))
        .route("/streams/{a}/peer-remove", post(streams::remove_peer))
        .route(
            "/streams/{a}/consumers",
            get(consumers::list).post(consumers::create),
        )
        .route(
            "/streams/{a}/consumers/{b}",
            get(consumers::get)
                .put(consumers::update)
                .delete(consumers::delete),
        )
        .route("/streams/{a}/consumers/{b}/pause", post(consumers::pause))
        .route("/streams/{a}/consumers/{b}/resume", post(consumers::resume))
        .route("/streams/{a}/consumers/{b}/next", post(consumers::next))
        .route("/streams/{a}/consumers/{b}/ack", post(consumers::ack))
        .route(
            "/streams/{a}/consumers/{b}/stepdown",
            post(consumers::step_down),
        );
    let buckets = Router::new()
        .route("/kv", get(kv::list).post(kv::create))
        .route("/kv/{a}", get(kv::keys).put(kv::update).delete(kv::delete))
        .route("/kv/{a}/status", get(kv::status))
        .route(
            "/kv/{a}/{b}",
            get(kv::get)
                .put(kv::put)
                .post(kv::put)
                .delete(kv::delete_key),
        )
        .route("/kv/{a}/{b}/purge", post(kv::purge_key))
        // Not below /kv/{bucket}: a key may be called anything.
        .route("/kv-bulk-delete/{a}", post(kv::delete_keys))
        .route("/objectstore", get(objects::list).post(objects::create))
        .route(
            "/objectstore/{a}",
            get(objects::objects).delete(objects::delete),
        )
        .route(
            "/objectstore/{a}/{b}",
            get(objects::get)
                .put(objects::put)
                .post(objects::put)
                .delete(objects::delete_object),
        )
        .route("/objectstore-seal/{a}", post(objects::seal))
        .route(
            "/objectstore-bulk-delete/{a}",
            post(objects::delete_objects),
        );
    let connections = Router::new()
        .route("/connect", post(connection::connect))
        .route("/disconnect", post(connection::disconnect))
        .route("/disconnect-all", post(connection::disconnect_all))
        .route("/connections", get(connection::list))
        .route(
            "/connections/{a}/subscriptions",
            put(connection::set_subscriptions),
        )
        .route("/connections/{a}/log", get(connection::log))
        .route("/status", get(connection::status))
        .route("/server/{a}", get(connection::server_info))
        .route("/cluster/{a}", get(connection::server_info))
        .route("/cluster/{a}/overview", get(cluster::overview))
        .route("/cluster/{a}/topology", get(topology::topology))
        .route("/cluster/{a}/reload", post(cluster::reload))
        .route("/cluster/{a}/meta-stepdown", post(cluster::meta_step_down))
        .route("/monitoring/{a}/{b}", get(monitoring::proxy))
        .route("/services", get(services::info))
        .route("/services/stats", get(services::stats))
        .route("/services/ping", get(services::ping));
    let messages = Router::new()
        .route("/history", get(recorded::get).delete(recorded::clear))
        .route("/history/series", get(recorded::series))
        .route("/history/fields", get(recorded::fields))
        .route("/history/search", get(recorded::search))
        .route("/history/range", get(recorded::range))
        .route(
            "/history/persistence",
            get(recorded::persistence).put(recorded::set_persistence),
        )
        .route("/publish", post(publish::publish))
        .route("/request", post(publish::request))
        .route("/run", post(run::run))
        .route("/match", get(matching::find))
        .route("/search", get(search::search))
        .route("/schema", get(schema::api::derive))
        .route(
            "/schemas",
            get(pinned::list).put(pinned::put).delete(pinned::delete),
        )
        .route("/schemas/check", post(pinned::check))
        .route("/bundle", get(bundle::export))
        .route(
            "/bundle/import",
            post(bundle::import).layer(DefaultBodyLimit::max(bundle::MAX_UPLOAD)),
        )
        .route("/bundle/{a}", get(bundle::get).delete(bundle::delete));
    let installation = Router::new()
        .route("/settings", get(ui_settings::all))
        .route(
            "/settings/{a}",
            put(ui_settings::put).delete(ui_settings::delete),
        )
        .route("/tokens", get(tokens::list).post(tokens::create))
        .route("/tokens/{a}", delete(tokens::delete))
        .route("/audit", get(audit::list))
        .route("/contexts", get(contexts::list))
        .route("/alerts", get(alerts::api::active))
        .route("/alerts/events", get(alerts::api::events))
        .route(
            "/alerts/rules",
            get(alerts::api::rules).put(alerts::api::put_rules),
        )
        .route(
            "/alerts/rules/{a}",
            put(alerts::api::put_rule).delete(alerts::api::delete_rule),
        )
        .route("/alerts/rules/{a}/test", post(alerts::api::test_rule))
        .route("/alerts/ack", post(alerts::api::ack))
        .route(
            "/alerts/maintenance",
            get(alerts::api::maintenance).put(alerts::api::put_maintenance),
        )
        .route("/update", get(update::status).post(update::start))
        .route(
            "/update/file",
            post(update::file).layer(DefaultBodyLimit::max(update::MAX_UPLOAD)),
        )
        .route("/update/rollback", post(update::rollback))
        .route("/update/restart", post(update::restart));
    // The last layer runs first: who it is, what they may see, then the
    // audit, which also hears of a write the role check refuses.
    streams
        .merge(buckets)
        .merge(connections)
        .merge(messages)
        .merge(installation)
        .fallback(no_route)
        .layer(from_fn(auth::admin_for_writes))
        .layer(from_fn_with_state(app.clone(), audit::record))
        .layer(from_fn_with_state(app.clone(), auth::restrict))
        .layer(from_fn_with_state(app.clone(), auth::require))
}

pub fn router(app: Arc<App>) -> Router {
    let private = Router::new()
        .route("/metrics", get(metrics::metrics))
        .route("/ws", any(websocket))
        .layer(from_fn_with_state(app.clone(), auth::require));
    let json_only = |_: StatusCode, _, headers: &HeaderMap, _: &axum::http::Extensions| {
        http::header(headers, "content-type").starts_with("application/json")
    };
    let base = app.cfg.base_path.clone();
    let inner = Router::new()
        .route("/api/auth", get(auth::info))
        .route("/api/login", post(auth::login))
        .route("/api/logout", post(auth::logout))
        .route("/api/oidc/login", get(oidc::login))
        .route("/api/oidc/callback", get(oidc::callback))
        .route("/api/app", get(info))
        .merge(private)
        .nest("/api", api(&app))
        .fallback(ui::serve)
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(CompressionLayer::new().compress_when(json_only))
        .layer(CatchPanicLayer::new())
        .layer(from_fn_with_state(app.clone(), only_the_app))
        .with_state(app);
    if base.is_empty() {
        return inner;
    }
    Router::new().fallback(async move |req: Request| under(&base, inner, req).await)
}

/// Serves everything below a prefix the proxy in front does not strip.
async fn under(base: &str, inner: Router, mut req: Request) -> Response {
    let full = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let rest = full.strip_prefix(base).unwrap_or("");
    if req.uri().path() == base {
        let to = [(header::LOCATION, format!("{base}/"))];
        return (StatusCode::MOVED_PERMANENTLY, to).into_response();
    }
    let Some(uri) = rest.starts_with('/').then(|| rest.parse().ok()).flatten() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    *req.uri_mut() = uri;
    let Ok(res) = inner.oneshot(req).await;
    res
}

/// Serves until `stop`, then gives open requests a moment to finish.
pub async fn serve(
    app: Arc<App>,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let port = app.cfg.port;
    let listener = match app.cfg.bind_addr.as_str() {
        // Both protocols where the system has both.
        "" => match TcpListener::bind(("::", port)).await {
            Err(e) if e.kind() != std::io::ErrorKind::AddrInUse => {
                TcpListener::bind(("0.0.0.0", port)).await
            }
            bound => bound,
        },
        addr => TcpListener::bind((addr, port)).await,
    };
    let listener = listener.map_err(|e| format!("port {port}: {e}"))?;
    if !app.cfg.base_path.is_empty() {
        crate::log!("Serving under {}/", app.cfg.base_path);
    }
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    crate::log!("NATS Explorer running on http://localhost:{}", addr.port());
    serve_on(app, listener, stop).await
}

/// `serve` on a socket that is already open.
pub async fn serve_on(
    app: Arc<App>,
    listener: TcpListener,
    stop: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let (tx, stopped) = tokio::sync::oneshot::channel();
    let service = router(app.clone()).into_make_service_with_connect_info::<SocketAddr>();
    // Small frames go out at once instead of waiting for more.
    let listener = listener.tap_io(|tcp| drop(tcp.set_nodelay(true)));
    let server = axum::serve(listener, service).with_graceful_shutdown(async move {
        stop.await;
        crate::log!("shutting down");
        let _ = tx.send(());
    });
    let grace = async {
        let _ = stopped.await;
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    };
    let result = tokio::select! {
        r = server.into_future() => r.map_err(|e| e.to_string()),
        _ = grace => Ok(()),
    };
    app.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins() {
        let ok = |origin: &str| {
            let mut h = HeaderMap::new();
            h.insert("host", "Explorer.example:8080".parse().unwrap());
            if !origin.is_empty() {
                h.insert("origin", origin.parse().unwrap());
            }
            same_origin(&h)
        };
        for good in [
            "",
            "https://explorer.example:8080",
            "http://localhost:5173",
            "http://[::1]:1",
            "http://127.0.0.1",
        ] {
            assert!(ok(good), "{good}");
        }
        for bad in [
            "https://evil.example",
            "https://explorer.example",
            "null",
            "http://localhost.evil.example",
        ] {
            assert!(!ok(bad), "{bad}");
        }
    }
}
