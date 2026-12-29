//! The desktop app: the server on a loopback port, and a window that shows its
//! UI. Connections, templates and preferences live in the OS config directory,
//! the same one the app in Go uses, so either opens what the other saved.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use tauri::webview::{DownloadEvent, NewWindowResponse};
use tauri::{AppHandle, Manager, RunEvent, Url, WebviewUrl, WebviewWindowBuilder};
use time::OffsetDateTime;
use tokio::net::TcpListener;

use crate::config::{Config, HistoryDb};
use crate::history::DEFAULT_MAX_BYTES;
use crate::history::persistence::DEFAULT_RETENTION;
use crate::server::{self, App};
use crate::settings::{Settings, secret_store};
use crate::update::Updater;
use crate::version::{self, VERSION};
use crate::{log, reopen};

/// Runs until the window is closed. Has to be called on the main thread, from
/// inside the runtime the server runs on.
pub fn run() -> Result<(), String> {
    let context = tauri::generate_context!();
    let desktop = tauri::Builder::default()
        .build(context)
        .map_err(|e| e.to_string())?;
    let config_dir = desktop.path().config_dir().unwrap_or(".".into());
    let dir = config_dir.join("nats-explorer");
    let runtime = tokio::runtime::Handle::current();
    let updater = Updater::new(version::release());
    let (app, url) = runtime.block_on(start(&dir, updater.clone()))?;

    let quit = desktop.handle().clone();
    updater.on_restart(move || quit.exit(0));
    let quit = desktop.handle().clone();
    runtime.spawn(async move {
        crate::stop_signal().await;
        quit.exit(0);
    });

    let window: OnceLock<()> = OnceLock::new();
    desktop.run(move |handle, event| match event {
        RunEvent::Ready if window.set(()).is_ok() => {
            if let Err(e) = open_window(handle, &url) {
                log!("the window does not open: {e}");
                handle.exit(1);
            }
        }
        // Everything ends here, however the app is closed: tauri leaves the
        // process right after.
        RunEvent::Exit => {
            if updater.relaunching() {
                let open = app.store.all().iter().map(|c| c.id.clone()).collect();
                if let Err(e) = reopen::note(&dir, open, OffsetDateTime::now_utc()) {
                    log!("update: the open connections cannot be noted: {e}");
                }
            }
            runtime.block_on(app.close());
            if updater.relaunching()
                && let Err(e) = updater.relaunch()
            {
                log!("update: starting the new version: {e}");
            }
        }
        _ => {}
    });
    Ok(())
}

/// Starts the server. The history is persisted next to the settings and on by
/// default: a desktop app that loses what it recorded when it is closed is not
/// what anyone expects.
async fn start(dir: &Path, updater: Arc<Updater>) -> Result<(Arc<App>, Url), String> {
    let secrets = secret_store(
        dir,
        std::env::var("NO_KEYRING").is_ok_and(|v| !v.is_empty()),
    );
    let settings = Settings::open(dir, secrets).map_err(|e| format!("settings: {e}"))?;
    log!(
        "NATS Explorer {VERSION}: settings in {} (secrets: {})",
        settings.path().display(),
        settings.secrets_name()
    );
    let reopen = reopen::take(dir, OffsetDateTime::now_utc());
    if !reopen.is_empty() {
        log!(
            "reopening {} connections open before the restart",
            reopen.len()
        );
    }
    let status = updater.status();
    if !status.supported {
        log!("no in-app update ({})", status.reason);
    }
    let app = App::new(Config {
        settings: Some(Arc::new(settings)),
        history_bytes: DEFAULT_MAX_BYTES,
        history: HistoryDb {
            path: dir.join("history.db").to_string_lossy().into(),
            on: true,
            retention: DEFAULT_RETENTION,
            full_text: true,
            ..Default::default()
        },
        contexts_dir: contexts_dir(),
        updater: Some(updater),
        reopen,
        ..Default::default()
    })
    .await?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await;
    let listener = listener.map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    log!("NATS Explorer {VERSION}: API running on http://{address}");
    // It ends with the process: see `RunEvent::Exit`.
    tokio::spawn(server::serve_on(
        app.clone(),
        listener,
        std::future::pending(),
    ));
    let url = format!("http://{address}/").parse();
    Ok((app, url.map_err(|e| format!("{e}"))?))
}

/// Where the `nats` CLI of this machine keeps its contexts, on every system.
fn contexts_dir() -> Option<PathBuf> {
    let var = |name| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    var("NATS_CONTEXTS_DIR").or_else(|| {
        let config = var("XDG_CONFIG_HOME");
        let config = config.or_else(|| Some(std::env::home_dir()?.join(".config")));
        Some(config?.join("nats").join("context"))
    })
}

fn open_window(handle: &AppHandle, url: &Url) -> tauri::Result<()> {
    let title = match version::release() {
        "" | "dev" => "NATS Explorer".to_string(),
        v => format!("NATS Explorer {v}"),
    };
    let own = url.origin();
    // Linux names no download directory where nothing set one up.
    let paths = handle.path();
    let downloads = paths.download_dir().or_else(|_| paths.home_dir()).ok();
    WebviewWindowBuilder::new(handle, "main", WebviewUrl::External(url.clone()))
        .title(title)
        .inner_size(1400.0, 900.0)
        .min_inner_size(800.0, 600.0)
        // The UI takes dropped files itself.
        .disable_drag_drop_handler()
        // The window shows the app and nothing else; what leads elsewhere opens
        // in the browser.
        .on_navigation(move |to| {
            let stays = to.origin() == own || matches!(to.scheme(), "about" | "blob" | "data");
            if !stays {
                open_in_browser(to);
            }
            stays
        })
        .on_new_window(|to, _| {
            open_in_browser(&to);
            NewWindowResponse::Deny
        })
        .on_download(move |_, event| {
            match event {
                DownloadEvent::Requested { destination, .. } => {
                    if let Some(dir) = &downloads {
                        *destination = free_name(dir, destination);
                    }
                }
                DownloadEvent::Finished { url, path, success } => {
                    let to = path.map_or_else(|| url.to_string(), |p| p.display().to_string());
                    log!(
                        "download {}: {to}",
                        if success { "saved" } else { "failed" }
                    );
                }
                _ => {}
            }
            true
        })
        .build()?;
    Ok(())
}

fn open_in_browser(url: &Url) {
    if matches!(url.scheme(), "http" | "https")
        && let Err(e) = open::that_detached(url.as_str())
    {
        log!("the browser does not open: {e}");
    }
}

/// A path in the download directory that overwrites nothing.
fn free_name(dir: &Path, suggested: &Path) -> PathBuf {
    let name = Path::new(suggested.file_name().unwrap_or("download".as_ref()));
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let end = name
        .extension()
        .map_or_else(String::new, |e| format!(".{}", e.display()));
    let numbered = (1..).map(|i| dir.join(format!("{stem} ({i}){end}")));
    let mut names = std::iter::once(dir.join(name)).chain(numbered);
    names.find(|p| !p.exists()).unwrap_or_default()
}
