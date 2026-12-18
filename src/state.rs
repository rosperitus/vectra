use crate::{auth::FailureLimiter, config::Config, storage::FilesystemBlobStorage, upstream::{Policy, UpstreamResilience}};
use sqlx::{sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous}, SqlitePool};
use std::{collections::HashMap, path::Path, sync::{atomic::AtomicBool, Arc, Mutex as StdMutex, Weak}, time::Duration};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    pub db: SqlitePool,
    pub storage: FilesystemBlobStorage,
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
            "UPDATE auth_tokens SET last_used_at = strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::Value::from(ids.clone()).to_string())
        .execute(&self.db)
        .await?;
        Ok(result.rows_affected())
    }
}

impl AppState {
    pub async fn new(config: Config) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let database_path = Path::new(&config.database_path);
        if let Some(parent) = database_path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await?;
        }

        let options = SqliteConnectOptions::new()
            .filename(&config.database_path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));

        let db = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;

        sqlx::migrate!().run(&db).await?;
        tracing::info!(database = %config.database_path, "SQLite database connected and migrated");

        let storage = FilesystemBlobStorage::new(&config.storage_path, db.clone()).await?;
        let resolver = Arc::new(crate::net::PublicOnlyResolver::new(config.allow_private_upstreams));
        let http = reqwest::Client::builder()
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
        })
    }
}
