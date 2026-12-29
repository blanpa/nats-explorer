//! NATS Explorer: the server behind the browser UI, on async-nats.

// Without a console window behind the app.
#![cfg_attr(
    all(feature = "desktop", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod alerts;
mod audit;
mod auth;
mod autoconnect;
mod cli;
mod config;
mod connection;
mod contexts;
#[cfg(feature = "desktop")]
mod desktop;
mod filter;
mod godur;
mod handlers;
mod history;
mod http;
mod logging;
mod message;
mod metrics;
mod reopen;
mod schema;
mod server;
mod settings;
mod subject;
mod subscription;
mod ui;
mod update;
mod version;
mod ws;

use tokio_rustls::rustls::crypto::CryptoProvider;

/// ring rather than aws-lc-rs, which would need a C toolchain to build.
#[allow(deprecated)]
pub fn crypto_provider() -> CryptoProvider {
    tokio_rustls::rustls::crypto::ring::default_provider()
}

/// Two crates bring their own idea of the TLS provider; this settles it.
pub fn install_crypto() {
    let _ = crypto_provider().install_default();
}

async fn stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// The server; the desktop app starts its own.
#[cfg_attr(feature = "desktop", allow(dead_code))]
async fn start() -> Result<(), String> {
    let app = server::App::new(config::Config::from_env()?).await?;
    server::serve(app, stop_signal()).await
}

#[tokio::main]
async fn main() {
    install_crypto();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("hash-password") => cli::hash_password(&args[1..]),
        Some("run") => std::process::exit(cli::run(&args[1..]).await),
        #[cfg(feature = "desktop")]
        _ => tokio::task::block_in_place(desktop::run),
        #[cfg(not(feature = "desktop"))]
        _ => start().await,
    };
    if let Err(e) = result {
        log!("{e}");
        std::process::exit(1);
    }
}
