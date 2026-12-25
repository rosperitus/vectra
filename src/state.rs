use crate::{auth::FailureLimiter, config::Config, storage::BlobStorage, upstream::{Policy, UpstreamResilience}};
use sqlx::{any::AnyPoolOptions, AnyPool, Executor};
use std::{collections::HashMap, path::Path, sync::{atomic::AtomicBool, Arc, Mutex as StdMutex, Weak}, time::Duration};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: AnyPool,
    pub storage: BlobStorage,
    pub http: reqwest::Client,
    pub auth_enabled: Arc<AtomicBool>,
    pub upstream: Arc<UpstreamResilience>,
    pub auth_limiter: Arc<FailureLimiter>,
    /// npm metadata documents ready to send; see [`crate::data_plane::PreparedCache`].
    pub prepared: Arc<crate::data_plane::PreparedCache>,
    /// Serializes snapshots with deleting maintenance passes and remembers how
    /// long collection is paused; see [`crate::backup::BackupGuard`].
    pub backup: Arc<crate::backup::BackupGuard>,
    cache_locks: Arc<StdMutex<HashMap<String, Weak<AsyncMutex<()>>>>>,
    /// Token ids seen since last flush; batched into `last_used_at`.
    token_uses: Arc<StdMutex<std::collections::HashSet<String>>>,
    /// Limits concurrent npm metadata preparation (each can allocate hundreds of MB).
    pub npm_prepare: Arc<tokio::sync::Semaphore>,
    /// Cache keys with a background revalidation in flight.
    refreshing: Arc<StdMutex<std::collections::HashSet<String>>>,
    /// Formats whose upstream kept a request waiting for too long, and when.
    // ponytail: per format, not per upstream host; split it if one slow registry makes another serve stale copies.
    silent: Arc<StdMutex<HashMap<&'static str, std::time::Instant>>>,
}

/// Marks a background revalidation of one key as running; dropping it (also
/// on panic) lets the next stale request start another.
pub struct RefreshGuard {
    refreshing: Arc<StdMutex<std::collections::HashSet<String>>>,
    key: String,
}

impl Drop for RefreshGuard {
    fn drop(&mut self) {
        self.refreshing.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
    }
}

impl AppState {
    /// Returns a per-key lock used to coalesce concurrent cache misses.
    /// Weak entries are pruned on access so the map does not grow forever.
    pub fn cache_lock(&self, key: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.cache_locks.lock().unwrap_or_else(|e| e.into_inner());
        locks.retain(|_, value| value.strong_count() > 0);
        if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// Whether an upstream of `format` kept a request waiting in the last 30 s.
    pub fn is_silent(&self, format: &str) -> bool {
        self.silent.lock().unwrap_or_else(|e| e.into_inner()).get(format).is_some_and(|since| since.elapsed() < Duration::from_secs(30))
    }

    pub fn note_silent(&self, format: &'static str) {
        self.silent.lock().unwrap_or_else(|e| e.into_inner()).insert(format, std::time::Instant::now());
    }

    /// `Some` for the first caller while no revalidation of `key` is running.
    pub fn start_refresh(&self, key: &str) -> Option<RefreshGuard> {
        let inserted = self.refreshing.lock().unwrap_or_else(|e| e.into_inner()).insert(key.to_owned());
        inserted.then(|| RefreshGuard { refreshing: self.refreshing.clone(), key: key.to_owned() })
    }

    pub fn note_token_use(&self, token_id: &str) {
        self.token_uses.lock().unwrap_or_else(|e| e.into_inner()).insert(token_id.to_owned());
    }

    pub async fn flush_token_uses(&self) -> Result<u64, sqlx::Error> {
        let ids: Vec<String> = self.token_uses.lock().unwrap_or_else(|e| e.into_inner()).drain().collect();
        if ids.is_empty() {
            return Ok(0);
        }
        let result = sqlx::query(
            "UPDATE auth_tokens SET last_used_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id IN (SELECT value FROM json_each($1))",
        )
        .bind(serde_json::Value::from(ids.clone()).to_string())
        .execute(&self.db)
        .await?;
        Ok(result.rows_affected())
    }
}

impl AppState {
    pub async fn new(config: Config) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(test)]
        let config = Config {
            database_path: crate::testing::database(&config.database_path).await,
            s3: crate::testing::s3(config.s3),
            ..config
        };
        // SQLite queries take microseconds and writes are serialized anyway;
        // PostgreSQL answers over the network, so more requests wait on it at once
        // (tarballs under load: 7.3k req/s with 5 connections, 11k with 32).
        // Tests build a pool per test, where opening 32 cold connections
        // (SCRAM in a debug build) would outlast their timing checks.
        let connections = if is_postgres(&config.database_path) && !cfg!(test) { 32 } else { 5 };
        let db = open_database(&config.database_path, connections).await?;
        tracing::info!(database = %redact(&config.database_path), "database connected and migrated");

        let storage = BlobStorage::new(&config.storage_path, db.clone(), config.s3.as_ref()).await?;
        let resolver = Arc::new(crate::net::PublicOnlyResolver::new(config.allow_private_upstreams));
        // HTTP/2 would put every request to a registry on one connection; a pool of
        // HTTP/1.1 connections, as npm itself uses, answers a cold cache faster
        // (706 npm documents: 24.4 s -> 22.4 s, see docs/status.md).
        let http = reqwest::Client::builder()
            .http1_only()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .dns_resolver(resolver)
            .user_agent(concat!("Vectra/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let stored_tokens: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_tokens")
            .fetch_one(&db)
            .await?;
        let auth_enabled = config.admin_token.is_some() || stored_tokens > 0;
        let upstream = UpstreamResilience::new(Policy {
            concurrency: config.upstream_concurrency,
            retries: config.upstream_retries,
            retry_base_ms: config.upstream_retry_base_ms,
            circuit_threshold: config.upstream_circuit_threshold,
            circuit_cooldown_seconds: config.upstream_circuit_cooldown_seconds,
        });
        let auth_limiter = FailureLimiter::new(config.auth_failure_limit, Duration::from_secs(60));
        let prepared = Arc::new(crate::data_plane::PreparedCache::with_budget(config.prepared_cache_bytes as usize));
        Ok(Self {
            config: Arc::new(config),
            db,
            storage,
            http,
            auth_enabled: Arc::new(AtomicBool::new(auth_enabled)),
            upstream: Arc::new(upstream),
            auth_limiter: Arc::new(auth_limiter),
            prepared,
            backup: Arc::default(),
            cache_locks: Arc::new(StdMutex::new(HashMap::new())),
            token_uses: Arc::new(StdMutex::new(std::collections::HashSet::new())),
            npm_prepare: Arc::new(tokio::sync::Semaphore::new(2)),
            refreshing: Arc::default(),
            silent: Arc::default(),
        })
    }
}

/// True when `database` is a PostgreSQL URL rather than a SQLite path or URL.
pub fn is_postgres(database: &str) -> bool {
    database.starts_with("postgres://") || database.starts_with("postgresql://")
}

/// The database location without a password, for logs.
pub fn redact(database: &str) -> String {
    match reqwest::Url::parse(database) {
        Ok(mut url) if is_postgres(database) && url.password().is_some() => {
            let _ = url.set_password(Some("***"));
            url.to_string()
        }
        _ => database.to_owned(),
    }
}

/// Opens and migrates the database: a PostgreSQL URL, or a SQLite file path
/// (created with its directory when missing).
pub async fn open_database(database: &str, max_connections: u32) -> Result<AnyPool, Box<dyn std::error::Error + Send + Sync>> {
    sqlx::any::install_default_drivers();
    if is_postgres(database) {
        let db = AnyPoolOptions::new().max_connections(max_connections).connect(database).await?;
        sqlx::migrate!("migrations/postgres").run(&db).await?;
        return Ok(db);
    }
    let path = database.strip_prefix("sqlite://").unwrap_or(database);
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    let db = AnyPoolOptions::new()
        .max_connections(max_connections)
        .after_connect(|connection, _| {
            Box::pin(async move {
                connection
                    .execute("PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
                    .await?;
                Ok(())
            })
        })
        // sqlx percent-decodes the file name and cuts the URL at `?`.
        .connect(&format!("sqlite://{}?mode=rwc", path.replace('%', "%25").replace('?', "%3F").replace('#', "%23")))
        .await?;
    sqlx::migrate!("migrations/sqlite").run(&db).await?;
    Ok(db)
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn sqlite_connections_get_their_pragmas() {
        let dir = tempfile::tempdir().unwrap();
        let db = super::open_database(&dir.path().join("v.db").to_string_lossy(), 1).await.unwrap();
        for (pragma, expected) in [("busy_timeout", 5000), ("foreign_keys", 1), ("synchronous", 1)] {
            let value: i64 = sqlx::query_scalar(&format!("PRAGMA {pragma}")).fetch_one(&db).await.unwrap();
            assert_eq!(value, expected, "{pragma}");
        }
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&db).await.unwrap();
        assert_eq!(mode, "wal");
    }
}
