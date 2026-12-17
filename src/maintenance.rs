//! Background maintenance: proxy cache eviction followed by garbage
//! collection with a grace period.
//!
//! Eviction only drops proxy cache rows; the garbage collector then deletes
//! blobs that no logical owner references and that are older than the grace
//! window, so a blob written moments ago cannot be collected before its
//! reference row lands.

use std::time::Duration;

use crate::{
    state::AppState,
    storage::{EvictionReport, StorageAuditReport, StorageGcReport, StorageRepairReport},
};

/// One eviction pass and the collection that frees its space.
#[derive(Debug, serde::Serialize)]
pub struct EvictionPass {
    pub eviction: EvictionReport,
    pub garbage_collection: StorageGcReport,
}

/// Applies `VECTRA_CACHE_MAX_BYTES` and `VECTRA_CACHE_MAX_IDLE_DAYS` and
/// publishes the cache size. With neither set it only records access times
/// and measures the cache.
pub async fn evict_once(state: &AppState) -> Result<EvictionReport, crate::storage::StorageError> {
    let report = state.storage.evict(state.config.eviction_policy()).await?;
    crate::observability::record_eviction(&report);
    if report.evicted_files > 0 || report.expired_index_documents > 0 {
        tracing::info!(
            evicted_files = report.evicted_files,
            evicted_bytes = report.evicted_bytes,
            expired_index_documents = report.expired_index_documents,
            cache_bytes = report.cache_bytes,
            "proxy cache eviction completed"
        );
    }
    match state.flush_token_uses().await {
        Ok(0) => {}
        Ok(count) => tracing::debug!(count, "flushed token last_used_at updates"),
        Err(error) => tracing::warn!(%error, "failed to flush token last_used_at updates"),
    }
    Ok(report)
}

/// Eviction followed by garbage collection, for the API and the admin UI.
pub async fn evict_and_collect(state: &AppState) -> Result<EvictionPass, crate::storage::StorageError> {
    let eviction = evict_once(state).await?;
    let garbage_collection = run_once(state).await?;
    Ok(EvictionPass { eviction, garbage_collection })
}

/// Runs garbage collection once, serialized with backup snapshots so no blob is
/// removed while a copy is being taken. The explicit hold is not consulted here:
/// an admin who asks for collection gets it.
pub async fn run_once(state: &AppState) -> Result<StorageGcReport, crate::storage::StorageError> {
    let _guard = state.backup.lock().await;
    collect_once(state).await
}

async fn collect_once(state: &AppState) -> Result<StorageGcReport, crate::storage::StorageError> {
    let grace = Duration::from_secs(state.config.gc_grace_seconds);
    let report = state.storage.collect_garbage(grace).await?;
    if report.changed() {
        tracing::info!(
            pruned_references = report.pruned_references,
            deleted_blobs = report.deleted_blobs,
            deleted_objects = report.deleted_objects,
            swept_orphan_objects = report.swept_orphan_objects,
            removed_temporary_files = report.removed_temporary_files,
            failures = report.failures.len(),
            "garbage collection completed"
        );
    } else {
        tracing::debug!("garbage collection found nothing to remove");
    }
    Ok(report)
}

/// Runs a read-only audit and publishes its findings as metrics.
pub async fn audit_once(state: &AppState) -> Result<StorageAuditReport, crate::storage::StorageError> {
    let report = state.storage.audit().await?;
    crate::observability::record_audit(&report);
    tracing::info!(
        catalog_entries = report.catalog_entries,
        verified_objects = report.verified_objects,
        missing = report.missing_objects.len(),
        corrupt = report.corrupt_objects.len(),
        orphans = report.orphan_objects.len(),
        temporary_files = report.temporary_files.len(),
        "storage audit completed"
    );
    Ok(report)
}

/// Repairs what can be repaired safely and publishes the outcome as metrics.
/// Serialized with snapshots because repair can remove files.
pub async fn repair_once(state: &AppState) -> Result<StorageRepairReport, crate::storage::StorageError> {
    let _guard = state.backup.lock().await;
    repair_pass(state).await
}

async fn repair_pass(state: &AppState) -> Result<StorageRepairReport, crate::storage::StorageError> {
    let grace = Duration::from_secs(state.config.gc_grace_seconds);
    let report = state.storage.repair(grace).await?;
    crate::observability::record_repair(&report);
    tracing::info!(
        pruned_catalog_rows = report.pruned_catalog_rows,
        removed_objects = report.removed_objects,
        repaired_storage_keys = report.repaired_storage_keys,
        swept_orphan_objects = report.swept_orphan_objects,
        removed_temporary_files = report.removed_temporary_files,
        unrepaired = report.unrepaired.len(),
        failures = report.failures.len(),
        "storage repair completed"
    );
    Ok(report)
}

/// Recurring worker started by `main` when `VECTRA_GC_ENABLED` is not false:
/// eviction, then garbage collection, every `VECTRA_GC_INTERVAL_SECONDS`.
/// The first pass runs immediately so a restarted process reconciles leftovers
/// from a crash before new traffic arrives.
pub async fn worker(state: AppState) {
    let interval = Duration::from_secs(state.config.gc_interval_seconds.max(1));
    loop {
        // Eviction only drops cache rows; the bytes go with collection below,
        // which a snapshot can hold back.
        if let Err(error) = evict_once(&state).await {
            tracing::warn!(%error, "proxy cache eviction failed");
        }
        {
            // Held only for the pass, never across the sleep, so a backup can
            // take the lock as soon as this pass ends.
            let _guard = state.backup.lock().await;
            // Re-checked under the lock: a snapshot may have registered its hold
            // while this pass was waiting for a previous one to finish.
            if state.backup.collection_paused() {
                tracing::info!(
                    remaining_seconds = state.backup.remaining().map_or(0, |left| left.as_secs()),
                    "garbage collection paused by a backup snapshot"
                );
            } else if let Err(error) = collect_once(&state).await {
                tracing::warn!(%error, "garbage collection failed");
            }
        }
        tokio::time::sleep(interval).await;
    }
}
