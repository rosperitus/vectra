//! Background maintenance: periodic garbage collection with a grace period.
//!
//! The worker only deletes blobs that no logical owner references and that are
//! older than the grace window, so a blob written moments ago cannot be
//! collected before its reference row lands.

use std::time::Duration;

use crate::{
    state::AppState,
    storage::{StorageAuditReport, StorageGcReport, StorageRepairReport},
};

/// Runs garbage collection once and logs a summary.
pub async fn run_once(state: &AppState) -> Result<StorageGcReport, crate::storage::StorageError> {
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
pub async fn repair_once(state: &AppState) -> Result<StorageRepairReport, crate::storage::StorageError> {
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

/// Recurring worker started by `main` when `VECTRA_GC_ENABLED` is not false.
/// The first pass runs immediately so a restarted process reconciles leftovers
/// from a crash before new traffic arrives.
pub async fn worker(state: AppState) {
    let interval = Duration::from_secs(state.config.gc_interval_seconds.max(1));
    loop {
        if let Err(error) = run_once(&state).await {
            tracing::warn!(%error, "garbage collection failed");
        }
        tokio::time::sleep(interval).await;
    }
}
