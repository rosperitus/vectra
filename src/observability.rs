use axum::{http::StatusCode, response::IntoResponse};
use prometheus::{Encoder, IntCounterVec, IntGauge, IntGaugeVec, Opts, TextEncoder};
use std::{
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use crate::storage::{StorageAuditReport, StorageRepairReport};

pub fn init(default_level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().json())
        .init();
}

pub async fn metrics() -> impl IntoResponse {
    let encoder = TextEncoder::new();
    let families = prometheus::gather();
    let mut buffer = Vec::new();
    match encoder.encode(&families, &mut buffer) {
        Ok(()) => ([(axum::http::header::CONTENT_TYPE, encoder.format_type())], buffer).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

struct Metrics {
    audit_objects: IntGaugeVec,
    audit_timestamp: IntGauge,
    repair_actions: IntCounterVec,
}

fn registry() -> &'static Metrics {
    static METRICS: OnceLock<Metrics> = OnceLock::new();
    METRICS.get_or_init(|| {
        let audit_objects = IntGaugeVec::new(
            Opts::new(
                "vectra_storage_audit_objects",
                "Objects by state observed by the most recent storage audit",
            ),
            &["state"],
        )
        .expect("valid audit gauge");
        let audit_timestamp = IntGauge::new(
            "vectra_storage_audit_last_run_timestamp_seconds",
            "Unix timestamp of the most recent storage audit",
        )
        .expect("valid audit timestamp gauge");
        let repair_actions = IntCounterVec::new(
            Opts::new(
                "vectra_storage_repair_actions_total",
                "Storage objects and rows changed by repair passes",
            ),
            &["action"],
        )
        .expect("valid repair counter");
        for collector in [
            Box::new(audit_objects.clone()) as Box<dyn prometheus::core::Collector>,
            Box::new(audit_timestamp.clone()),
            Box::new(repair_actions.clone()),
        ] {
            prometheus::default_registry()
                .register(collector)
                .expect("metrics are registered once");
        }
        Metrics {
            audit_objects,
            audit_timestamp,
            repair_actions,
        }
    })
}

/// Publishes the state from the latest audit. Metrics describe the last run,
/// not a live scan, because auditing hashes every catalogued object.
pub fn record_audit(report: &StorageAuditReport) {
    let metrics = registry();
    for (state, value) in [
        ("verified", report.verified_objects),
        ("missing", report.missing_objects.len()),
        ("corrupt", report.corrupt_objects.len()),
        ("orphan", report.orphan_objects.len()),
        ("temporary", report.temporary_files.len()),
    ] {
        metrics
            .audit_objects
            .with_label_values(&[state])
            .set(value as i64);
    }
    metrics.audit_timestamp.set(unix_timestamp());
}

pub fn record_repair(report: &StorageRepairReport) {
    record_audit(&report.audit);
    let metrics = registry();
    for (action, value) in [
        ("pruned_catalog_rows", report.pruned_catalog_rows),
        ("removed_objects", report.removed_objects),
        ("repaired_storage_keys", report.repaired_storage_keys),
        ("swept_orphan_objects", report.swept_orphan_objects),
        ("removed_temporary_files", report.removed_temporary_files),
    ] {
        if value > 0 {
            metrics
                .repair_actions
                .with_label_values(&[action])
                .inc_by(value);
        }
    }
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_and_repair_metrics_are_exported() {
        let audit = StorageAuditReport {
            catalog_entries: 3,
            verified_objects: 2,
            missing_objects: vec!["missing-digest".to_owned()],
            ..Default::default()
        };
        record_audit(&audit);
        record_repair(&StorageRepairReport {
            audit,
            pruned_catalog_rows: 1,
            ..Default::default()
        });

        let encoder = TextEncoder::new();
        let mut buffer = Vec::new();
        encoder
            .encode(&prometheus::gather(), &mut buffer)
            .expect("encode metrics");
        let text = String::from_utf8(buffer).expect("utf-8 metrics");
        assert!(text.contains("vectra_storage_audit_objects"));
        assert!(text.contains("vectra_storage_audit_last_run_timestamp_seconds"));
        assert!(text.contains("vectra_storage_repair_actions_total"));
        assert!(text.contains(r#"state="missing""#));
    }
}
