use cadet_server::config::Cli;
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::sqlite::SqliteStorage;
use clap::Parser;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let port_env = std::env::var("PORT").ok();
    let cfg = match Cli::parse().into_config(port_env.as_deref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    };

    let storage = match SqliteStorage::open(&cfg.db, cfg.tombstone_retention_secs) {
        Ok(storage) => Arc::new(storage),
        Err(err) => {
            eprintln!(
                "error: failed to open database `{}`: {err}",
                cfg.db.display()
            );
            std::process::exit(1);
        }
    };

    let state = AppState::new(storage, cfg.token, cfg.max_body_bytes);
    let router = build_router(state);

    let listener = match tokio::net::TcpListener::bind(cfg.bind).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("error: failed to bind `{}`: {err}", cfg.bind);
            std::process::exit(1);
        }
    };

    tracing::info!(bind = %cfg.bind, db = %cfg.db.display(), "cadet-server listening");
    if let Err(err) = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        tracing::error!(error = %err, "server failed");
        std::process::exit(1);
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(err) => {
                tracing::error!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutdown signal received");
}
