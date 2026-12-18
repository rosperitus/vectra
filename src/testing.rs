//! Fixtures shared by unit tests: an isolated database and blob store.

use crate::{
    cache::CachePolicy,
    config::Config,
    state::AppState,
};
use serde_json::Value;
use tempfile::TempDir;

/// A migrated, empty Vectra instance on a scratch directory.
pub(crate) async fn app_state(allow_private_upstreams: bool) -> (TempDir, AppState) {
    let dir = tempfile::tempdir().expect("temp dir");
    let config = Config {
        host: "127.0.0.1".to_owned(),
        port: 0,
        log_level: "error".to_owned(),
        storage_path: dir.path().join("blobs").to_string_lossy().into_owned(),
        s3: None,
        database_path: dir.path().join("vectra.db").to_string_lossy().into_owned(),
        allow_private_upstreams,
        admin_token: None,
        gc_enabled: false,
        gc_grace_seconds: 0,
        gc_interval_seconds: 3600,
        upstream_concurrency: 8,
        upstream_retries: 0,
        upstream_retry_base_ms: 1,
        upstream_circuit_threshold: 5,
        upstream_circuit_cooldown_seconds: 30,
        auth_failure_limit: 10,
        cache_max_bytes: 0,
        cache_max_idle_days: 0,
        cache_defaults: CachePolicy::default(),
        prepared_cache_bytes: 256 * 1024 * 1024,
        trusted_proxies: Vec::new(),
        public_url: None,
        backup_path: dir.path().join("backups").to_string_lossy().into_owned(),
        backup_hold_seconds: 60,
        shutdown_timeout_seconds: 5,
    };
    let state = AppState::new(config).await.expect("state");
    (dir, state)
}

/// Inserts a repository directly, bypassing the API so tests can build a group
/// whose members are already in place.
pub(crate) async fn insert_repository(
    state: &AppState,
    id: &str,
    name: &str,
    format: &str,
    kind: &str,
    config: &Value,
) {
    sqlx::query("INSERT INTO repositories (id, name, format, kind, config) VALUES ($1, $2, $3, $4, $5)")
        .bind(id)
        .bind(name)
        .bind(format)
        .bind(kind)
        .bind(config.to_string())
        .execute(&state.db)
        .await
        .expect("insert repository");
}

/// A TCP listener standing in for an upstream: it counts connections, holds
/// each for `hold` and drops it without answering. Returns its port.
pub(crate) fn counting_upstream(hold: std::time::Duration) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::{atomic::{AtomicUsize, Ordering}, Arc};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
    let port = listener.local_addr().expect("address").port();
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            counter.fetch_add(1, Ordering::SeqCst);
            let stream = stream;
            std::thread::spawn(move || { std::thread::sleep(hold); drop(stream); });
        }
    });
    (port, connections)
}

/// The database a test should use: `fallback` (a SQLite path), or, when
/// `VECTRA_TEST_POSTGRES_URL` is set, a fresh schema in that PostgreSQL
/// database so tests stay isolated and can run in parallel. Schemas are left
/// behind; drop the scratch database to clean up.
pub(crate) async fn database(fallback: &str) -> String {
    let Ok(url) = std::env::var("VECTRA_TEST_POSTGRES_URL") else { return fallback.to_owned() };
    if crate::state::is_postgres(fallback) {
        return fallback.to_owned();
    }
    use sqlx::Connection;
    let schema = format!("t_{}", uuid::Uuid::new_v4().simple());
    let mut connection = sqlx::PgConnection::connect(&url).await.expect("test PostgreSQL");
    sqlx::query(&format!("CREATE SCHEMA {schema}")).execute(&mut connection).await.expect("create schema");
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}options=-c%20search_path%3D{schema}")
}

/// S3 settings for a test: `configured`, or, when `VECTRA_TEST_S3_BUCKET` is
/// set, that bucket under a fresh prefix (endpoint and credentials from the
/// `AWS_*` variables). Objects are left behind; empty the bucket to clean up.
pub(crate) fn s3(configured: Option<crate::config::S3Config>) -> Option<crate::config::S3Config> {
    configured.or_else(|| {
        std::env::var("VECTRA_TEST_S3_BUCKET").ok().map(|bucket| crate::config::S3Config {
            bucket,
            prefix: format!("t-{}", uuid::Uuid::new_v4().simple()),
            redirect_seconds: 0,
        })
    })
}
