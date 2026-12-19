mod api;
mod auth;
mod backup;
mod cache;
mod cargo;
mod cargo_hosted;
mod config;
mod data_plane;
mod go;
mod go_hosted;
mod maintenance;
mod net;
mod npm_hosted;
mod observability;
mod pypi;
mod pypi_hosted;
mod state;
mod storage;
#[cfg(test)]
mod testing;
mod ui;
mod upstream;

use axum::{routing::get, Router};
use std::{net::SocketAddr, path::PathBuf, time::Duration};
use tokio::net::TcpListener;
use tracing::{info, warn};

const USAGE: &str = "usage: vectra [backup [directory] | healthcheck | --version]";

/// Exits non-zero unless this host's server answers `/ready` (for container
/// health checks: the runtime image has no curl).
async fn healthcheck() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let port = std::env::var("VECTRA_PORT").unwrap_or_else(|_| "8080".to_owned());
    let status = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(5))
        .build()?
        .get(format!("http://127.0.0.1:{port}/ready"))
        .send()
        .await?
        .status();
    if status.is_success() { Ok(()) } else { Err(format!("/ready returned {status}").into()) }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("backup") => {
            let directory = std::env::args().nth(2).map(PathBuf::from);
            return backup_command(directory).await;
        }
        Some("healthcheck") => return healthcheck().await,
        Some("-V" | "--version" | "version") => {
            println!("vectra {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some(command) => {
            return Err(format!("unknown command `{command}`; {USAGE}").into());
        }
    }

    let config = config::Config::from_env().map_err(|error| format!("invalid configuration: {error}"))?;
    observability::init(&config.log_level);
    cache::CachePolicy::set_defaults(config.cache_defaults);

    let state = state::AppState::new(config.clone()).await?;
    // Read here rather than in `Config`: only startup needs it.
    if let Ok(path) = std::env::var("VECTRA_REPOSITORIES_FILE") && !path.trim().is_empty() {
        let changes = api::provision_repositories(&state, path.trim()).await.map_err(|error| format!("repositories file: {error}"))?;
        info!(file = path.trim(), changed = changes.len(), ?changes, "repositories file applied");
    }
    if config.gc_enabled {
        tokio::spawn(maintenance::worker(state.clone()));
    }
    let app = Router::new()
        .route("/", get(ui::dashboard))
        .route("/health", get(api::health))
        .route("/ready", get(api::ready))
        .route("/metrics", get(observability::metrics))
        .nest("/api/v1", api::router(&state))
        .merge(ui::router(&state))
        .merge(data_plane::router())
        .layer(axum::middleware::from_fn_with_state(state.clone(), auth::limit_failed_auth))
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    let listener = TcpListener::bind(addr).await?;
    let shutdown_timeout = Duration::from_secs(config.shutdown_timeout_seconds);
    info!(%addr, database = %state::redact(&config.database_path), shutdown_timeout_seconds = config.shutdown_timeout_seconds, "Vectra is listening");

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        });
    let mut server_task = tokio::spawn(async move { server.await });

    let signal = tokio::select! {
        signal = wait_for_shutdown_signal() => Some(signal),
        result = &mut server_task => {
            match result {
                Ok(Ok(())) => {
                    warn!("server exited before shutdown signal");
                    return Ok(());
                }
                Ok(Err(error)) => return Err(error.into()),
                Err(error) => return Err(format!("server task failed: {error}").into()),
            }
        }
    };

    if let Some(signal) = signal {
        info!(signal, "shutdown signal received, stopping new connections and waiting for in-flight requests");
        let _ = shutdown_tx.send(());
    }

    if shutdown_timeout.is_zero() {
        match server_task.await {
            Ok(result) => result?,
            Err(error) => return Err(format!("server task failed: {error}").into()),
        }
        info!("shutdown complete");
    } else {
        match tokio::time::timeout(shutdown_timeout, server_task).await {
            Ok(Ok(result)) => {
                result?;
                info!("shutdown complete");
            }
            Ok(Err(error)) => return Err(format!("server task failed: {error}").into()),
            Err(_) => {
                warn!(timeout_seconds = shutdown_timeout.as_secs(), "graceful shutdown timed out, forcing exit");
            }
        }
    }
    Ok(())
}

/// `vectra backup [directory]`: the same snapshot the admin endpoint takes, for
/// cron and for hosts that cannot reach the HTTP API. Configuration comes from
/// the environment exactly as for the server.
async fn backup_command(
    directory: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let config = config::Config::from_env().map_err(|error| format!("invalid configuration: {error}"))?;
    observability::init(&config.log_level);
    let state = state::AppState::new(config).await?;
    let report = backup::snapshot(&state, directory.as_deref(), None).await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn wait_for_shutdown_signal() -> &'static str {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        let _ = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => "ctrl_c",
        _ = terminate => "SIGTERM",
    }
}
