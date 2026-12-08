mod alerts;
mod auth;
mod media;
mod scheduler;
mod server;
mod watcher;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use clap::Parser;
use syndirstat_core::db::Database;
use syndirstat_core::platform::RealPlatform;
use syndirstat_core::scanner::Scanner;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::server::{AppState, build_router};
use crate::watcher::FsWatcher;

#[derive(Debug, Parser)]
#[command(
    name = "syndirstatd",
    version = env!("CARGO_PKG_VERSION"),
    about = "SynDirStat HTTP/SSE storage analysis and deduplication daemon"
)]
struct Cli {
    #[arg(long, default_value = "0.0.0.0", help = "HTTP host binding")]
    host: String,

    #[arg(long, default_value_t = 8742, help = "HTTP listening port")]
    port: u16,

    #[arg(
        long = "data-dir",
        help = "Path to persistent data directory (for SQLite DB)"
    )]
    data_dir: Option<PathBuf>,

    #[arg(
        long = "web-dir",
        help = "Optional path to static Web UI dist directory"
    )]
    web_dir: Option<PathBuf>,
}

fn resolve_data_dir(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return dir;
    }
    let syno_pkg = Path::new("/var/packages/syn-dirstat");
    if syno_pkg.is_dir() {
        return syno_pkg.join("var");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".syndirstat");
    }
    PathBuf::from(".syndirstat")
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let version = env!("CARGO_PKG_VERSION");
    let data_dir = resolve_data_dir(cli.data_dir);

    eprintln!("[SynDirStat] Starting syndirstatd v{version}...");
    eprintln!("[SynDirStat] Data directory: {}", data_dir.display());

    let db = match Database::new(&data_dir) {
        Ok(db) => Arc::new(db),
        Err(err) => {
            eprintln!("[SynDirStat] FATAL: Database initialization error: {err}");
            std::process::exit(1);
        }
    };

    let scanner = Arc::new(Scanner::new(Arc::new(RealPlatform)));
    let watcher = FsWatcher::start(Arc::clone(&db));

    // Seed filesystem watcher with recent snapshot roots (best-effort, non-fatal on watch limits).
    if let Ok(recent) = db.list_snapshots(8) {
        for snap in recent {
            watcher.watch_path(Path::new(&snap.root_path));
        }
    }

    let state = AppState::with_options(
        db,
        Arc::clone(&scanner),
        Some(watcher),
        cli.web_dir,
        version,
    );

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    state.start_scheduler(shutdown_rx);

    let addr = format!("{}:{}", cli.host, cli.port);
    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("[SynDirStat] FATAL: Failed to bind {addr}: {err}");
            std::process::exit(1);
        }
    };
    eprintln!("[SynDirStat] HTTP server listening on http://{addr}/");

    let app = build_router(Arc::clone(&state)).into_make_service_with_connect_info::<SocketAddr>();

    let scanner_for_shutdown = Arc::clone(&scanner);
    let state_for_shutdown = Arc::clone(&state);

    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            eprintln!("[SynDirStat] Shutdown signal received, stopping gracefully...");
            let _ = shutdown_tx.send(true);
            scanner_for_shutdown.cancel();
            state_for_shutdown
                .dedupe_cancel
                .store(true, Ordering::Release);
        })
        .await;

    if let Err(err) = result {
        eprintln!("[SynDirStat] Server error: {err}");
        std::process::exit(1);
    }

    eprintln!("[SynDirStat] Cleanly stopped.");
}
