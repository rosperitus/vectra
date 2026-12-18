//! Consistent database snapshots for backup and restore.
//!
//! A snapshot is a single `VACUUM INTO` file: SQLite writes the live database
//! through a read transaction, so the copy is consistent even while writers
//! keep going. Blob bytes are immutable and are copied separately by the
//! operator (rsync, restic, a volume snapshot). To keep the garbage collector
//! from deleting a blob between the snapshot and that copy, a snapshot pauses
//! collection for a while (`VECTRA_BACKUP_HOLD_SECONDS`, by default the
//! collection grace period) and the admin can release the hold early.

use std::{
    path::{Path, PathBuf},
    sync::Mutex as StdMutex,
    time::{Duration, Instant},
};

use serde::Serialize;
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    SqlitePool,
};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::state::AppState;

/// Shared backup state: serializes snapshots against passes that delete blobs
/// and records how long collection must stay paused.
#[derive(Default)]
pub struct BackupGuard {
    /// Deadline until which the background collector must not delete blobs.
    hold_until: StdMutex<Option<Instant>>,
    /// One snapshot at a time, and never while a collection or repair pass runs.
    lock: AsyncMutex<()>,
}

impl BackupGuard {
    /// Held while a snapshot or a deleting maintenance pass runs.
    pub async fn lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.lock.lock().await
    }

    /// Pauses collection for `duration`, keeping a later deadline if one is
    /// already set. Returns `false` when `duration` is zero.
    pub fn pause_for(&self, duration: Duration) -> bool {
        if duration.is_zero() {
            return false;
        }
        let mut until = self.held_until();
        let deadline = Instant::now() + duration;
        if until.is_none_or(|current| deadline > current) {
            *until = Some(deadline);
        }
        true
    }

    /// Ends the hold at once; the next maintenance pass collects again.
    pub fn release(&self) {
        *self.held_until() = None;
    }

    /// Time left on the hold, if collection is currently paused.
    pub fn remaining(&self) -> Option<Duration> {
        let mut until = self.held_until();
        match *until {
            Some(deadline) if deadline > Instant::now() => Some(deadline - Instant::now()),
            Some(_) => {
                // Expired: clear it so a later `pause_for` starts fresh.
                *until = None;
                None
            }
            None => None,
        }
    }

    pub fn collection_paused(&self) -> bool {
        self.remaining().is_some()
    }

    fn held_until(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.hold_until.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// What a successful snapshot produced.
#[derive(Debug, Serialize)]
pub struct BackupReport {
    /// Absolute path of the snapshot database.
    pub database: String,
    pub bytes: u64,
    /// Database clock at the moment of the snapshot, `YYYY-MM-DDTHH:MM:SSZ`.
    pub created_at: String,
    /// `ok` when `PRAGMA integrity_check` accepted the copy.
    pub integrity: String,
    /// Seconds the collector is paused for after this snapshot (0 means none).
    pub collection_paused_seconds: u64,
    /// Wall-clock end of the hold, for the operator's copy window.
    pub collection_paused_until: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error("snapshot failed the integrity check: {0}")]
    Integrity(String),
    #[error("snapshots are for SQLite; back up PostgreSQL with pg_dump")]
    Unsupported,
}

/// Writes a consistent copy of the database into `directory` (the configured
/// backup directory when `None`) and pauses garbage collection. Returns the
/// report; the snapshot stays on disk for the operator to move off the host.
pub async fn snapshot(
    state: &AppState,
    directory: Option<&Path>,
    hold_seconds: Option<u64>,
) -> Result<BackupReport, BackupError> {
    // Serializes with garbage collection and repair: a blob is never removed
    // between the snapshot and the moment the hold is registered below.
    if crate::state::is_postgres(&state.config.database_path) {
        return Err(BackupError::Unsupported);
    }
    let _guard = state.backup.lock().await;

    let directory = directory
        .map_or_else(|| PathBuf::from(&state.config.backup_path), Path::to_path_buf);
    tokio::fs::create_dir_all(&directory).await?;
    let directory = std::path::absolute(&directory)?;

    let (stamp, created_at): (String, String) = sqlx::query_as(
        "SELECT strftime('%Y%m%dT%H%M%SZ','now'), strftime('%Y-%m-%dT%H:%M:%SZ','now')",
    )
    .fetch_one(&state.db)
    .await?;
    let unique = Uuid::new_v4().simple().to_string();
    let path = directory.join(format!("vectra-{stamp}-{}.db", &unique[..8]));

    // `VACUUM INTO` is an expression, so the path travels as a parameter and is
    // never spliced into SQL. It fails instead of overwriting an existing file.
    sqlx::query("VACUUM INTO $1")
        .bind(path.to_string_lossy().into_owned())
        .execute(&state.db)
        .await?;

    let integrity = integrity_check(&path).await?;
    if !integrity.eq_ignore_ascii_case("ok") {
        let _ = tokio::fs::remove_file(&path).await;
        return Err(BackupError::Integrity(integrity));
    }
    let bytes = tokio::fs::metadata(&path).await?.len();

    let hold = hold_seconds.unwrap_or(state.config.backup_hold_seconds);
    let mut collection_paused_until = None;
    if state.backup.pause_for(Duration::from_secs(hold)) {
        collection_paused_until = Some(
            sqlx::query_scalar::<_, String>(
                "SELECT strftime('%Y-%m-%dT%H:%M:%SZ','now', $1)",
            )
            .bind(format!("+{hold} seconds"))
            .fetch_one(&state.db)
            .await?,
        );
    }

    let report = BackupReport {
        database: path.to_string_lossy().into_owned(),
        bytes,
        created_at,
        integrity,
        collection_paused_seconds: hold,
        collection_paused_until,
    };
    crate::observability::record_backup(&report);
    tracing::info!(
        database = %report.database,
        bytes,
        hold_seconds = hold,
        "database snapshot completed"
    );
    Ok(report)
}

/// Opens the copy and runs SQLite's full `PRAGMA integrity_check`.
async fn integrity_check(path: &Path) -> Result<String, BackupError> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await?;
    let result = integrity_check_pool(&pool).await;
    pool.close().await;
    result
}

async fn integrity_check_pool(pool: &SqlitePool) -> Result<String, BackupError> {
    let rows = sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
        .fetch_all(pool)
        .await?;
    if rows.is_empty() {
        return Ok("no result".to_owned());
    }
    Ok(rows.join("; "))
}

#[cfg(test)]
mod tests {
    use super::BackupGuard;
    use std::time::Duration;

    #[test]
    fn hold_starts_expires_and_releases() {
        let guard = BackupGuard::default();
        assert!(!guard.collection_paused());
        assert!(!guard.pause_for(Duration::ZERO));

        assert!(guard.pause_for(Duration::from_secs(60)));
        assert!(guard.collection_paused());
        assert!(guard.remaining().is_some());

        guard.release();
        assert!(!guard.collection_paused());
        assert!(guard.remaining().is_none());
    }

    #[test]
    fn hold_extends_only_forward() {
        let guard = BackupGuard::default();
        guard.pause_for(Duration::from_secs(60));
        let deadline = guard.remaining().expect("held");
        guard.pause_for(Duration::from_secs(1));
        assert!(guard.remaining().expect("still held") <= deadline + Duration::from_millis(50));
        guard.pause_for(Duration::from_secs(120));
        assert!(guard.remaining().expect("held") > deadline);
    }

    #[tokio::test]
    async fn expired_hold_stops_pausing_collection() {
        let guard = BackupGuard::default();
        guard.pause_for(Duration::from_millis(20));
        assert!(guard.collection_paused());
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(!guard.collection_paused());
    }
}
