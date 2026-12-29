use cadet_registry::Registry;
use cadet_server::auth::AuthRegistry;
use cadet_server::config::{Cli, LEGACY_DB, Selection, ServerConfig, Source};
use cadet_server::http::{AppState, build_router};
use cadet_server::storage::Storage;
use cadet_server::storage::configured::ConfiguredStorage;
use cadet_server::storage::sqlite::SqliteStorage;
use clap::Parser;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let port_env = std::env::var("PORT").ok();
    let cfg = exit_on_error(cli.into_config(port_env.as_deref(), || {
        std::fs::exists(LEGACY_DB).map_err(|err| format!("could not check for {LEGACY_DB}: {err}"))
    }));
    let limits = cadet_server::serve::ServerLimits::for_process();
    let (storage, auth) = exit_on_error(open_storage_and_auth(&cfg));

    let warnings = cadet_server::config::startup_warnings_for_auth(cfg.bind, &auth);
    let state = AppState::with_auth(storage, auth, cfg.max_body_bytes);
    let router = build_router(state);

    let listener = match tokio::net::TcpListener::bind(cfg.bind).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("error: failed to bind `{}`: {err}", cfg.bind);
            std::process::exit(1);
        }
    };
    let bound = match listener.local_addr() {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("error: failed to read bound address: {err}");
            std::process::exit(1);
        }
    };

    for warning in warnings {
        tracing::warn!("{warning}");
    }
    let shutdown = prepare_shutdown_signal();
    tracing::info!(bind = %bound, max_connections = limits.max_connections, "cadet-server listening");
    if let Err(err) =
        cadet_server::serve::serve_with_limits(listener, router, shutdown, limits).await
    {
        tracing::error!(error = %err, "server failed");
        std::process::exit(1);
    }
}

fn exit_on_error<T>(result: Result<T, String>) -> T {
    result.unwrap_or_else(|err| {
        eprintln!("error: {err}");
        std::process::exit(1);
    })
}

fn open_storage_and_auth(cfg: &ServerConfig) -> Result<(Arc<dyn Storage>, AuthRegistry), String> {
    let server_config = match &cfg.source {
        Source::Standalone { db } => {
            let token = cfg.token.as_deref().ok_or_else(|| {
                "CADET_SERVER_TOKEN (or --token) must be set and non-empty".to_string()
            })?;
            let auth = AuthRegistry::legacy_token(token)?;
            tracing::info!(db = %db.display(), "serving a standalone database");
            return Ok((open_standalone(db, cfg.tombstone_retention_secs)?, auth));
        }
        Source::LegacyStandalone { db } => {
            let token = cfg.token.as_deref().ok_or_else(|| {
                "CADET_SERVER_TOKEN (or --token) must be set and non-empty".to_string()
            })?;
            let auth = AuthRegistry::legacy_token(token)?;
            tracing::warn!(
                "serving the standalone database `{LEGACY_DB}` found in the working directory, \
                 as earlier versions did. Pass `--db {LEGACY_DB}` to keep it, or `--config \
                 <server.toml>` to serve this machine's configured Cadet projects instead"
            );
            return Ok((open_standalone(db, cfg.tombstone_retention_secs)?, auth));
        }
        Source::Configured { server_config } => server_config,
    };
    let selection = Selection::load(server_config.as_deref(), Registry::home())?;
    let auth = AuthRegistry::from_policy(cfg.token.as_deref(), &selection.identities, |key| {
        std::env::var(key).ok()
    })?;
    if selection.unused_projects_dir {
        tracing::warn!(
            "`projects_dir` is set in server.toml while `allow_project_creation` is off"
        );
    }
    let storage = ConfiguredStorage::open_with_options(
        selection.home.clone(),
        selection.filter.clone(),
        selection.project_creation.clone(),
    )
    .map_err(|err| {
        format!(
            "{err}\ncadet-server serves the Cadet projects configured on this machine — add one \
                 with `cadet project add`, or pass --db <file> to serve a standalone database"
        )
    })?;
    if let Some(creation) = &selection.project_creation {
        tracing::info!(
            projects_dir = %creation.root.display(),
            "remote project creation enabled"
        );
    }
    let projects: Vec<String> = storage.served().collect();
    if projects.is_empty() {
        if selection.allows_empty_start() {
            tracing::warn!(
                home = %selection.home.display(),
                "serving configured projects (none matched yet)"
            );
        } else {
            return Err(format!(
                "no local project to serve in {} — add one with `cadet project add`, or pass --db \
                 <file> to serve a standalone database",
                selection.home.display()
            ));
        }
    } else {
        tracing::info!(
            home = %selection.home.display(),
            projects = projects.join(", "),
            identities = selection.identities.identities.len(),
            legacy_token = cfg.token.is_some(),
            "serving configured projects"
        );
    }
    Ok((Arc::new(storage), auth))
}

fn open_standalone(
    db: &std::path::Path,
    tombstone_retention_secs: u64,
) -> Result<Arc<dyn Storage>, String> {
    let storage = SqliteStorage::open(db, tombstone_retention_secs)
        .map_err(|err| format!("failed to open database `{}`: {err}", db.display()))?;
    Ok(Arc::new(storage))
}

fn prepare_shutdown_signal() -> impl std::future::Future<Output = ()> + Send + 'static {
    #[cfg(unix)]
    let sigterm = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(sig) => Some(sig),
        Err(err) => {
            tracing::error!(error = %err, "failed to install SIGTERM handler");
            None
        }
    };

    async move {
        let ctrl_c = async {
            let _ = tokio::signal::ctrl_c().await;
        };

        #[cfg(unix)]
        let terminate = async move {
            match sigterm {
                Some(mut sig) => {
                    sig.recv().await;
                }
                None => {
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
}
