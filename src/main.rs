mod api;
mod auth;
mod backup;
mod cache;
mod cargo;
mod cargo_hosted;
mod config;
mod data_plane;
mod go;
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
use std::{net::SocketAddr, path::PathBuf};
use tokio::net::TcpListener;
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("backup") => {
            let directory = std::env::args().nth(2).map(PathBuf::from);
            return backup_command(directory).await;
        }
        Some("-h" | "--help" | "help") => {
            println!("usage: vectra [backup [directory]]");
            return Ok(());
        }
        Some(command) => {
            return Err(format!(
                "unknown command `{command}`; usage: vectra [backup [directory]]"
            )
            .into());
        }
    }

    let config = config::Config::from_env().map_err(|error| format!("invalid configuration: {error}"))?;
    observability::init(&config.log_level);
    cache::CachePolicy::set_defaults(config.cache_defaults);

    let state = state::AppState::new(config.clone()).await?;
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
    info!(%addr, database = %config.database_path, "Vectra is listening");
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal()).await?;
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

async fn shutdown_signal() {
    let ctrl_c = async { let _ = tokio::signal::ctrl_c().await; };
    #[cfg(unix)]
    let terminate = async {
        let _ = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = terminate => {} }
}
