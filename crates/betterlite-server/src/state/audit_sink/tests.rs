#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::oneshot;

use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackFuture, AuditCallbackRegistry as _,
};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{AuditLogRepository as _, AuditRepositoryError};
use tokio_util::task::TaskTracker;

use super::{Repository, Slot};
use crate::routes::tests::{empty_config, state_for, state_over};

#[test]
fn every_key_audit_shares_the_pipeline_parts() {
    let state = state_for(&empty_config());
    let parts = &state.audit_sink.parts;
    let audit = parts.key_audit();
    assert!(Arc::ptr_eq(&audit.settings, &parts.settings));
    assert!(Arc::ptr_eq(&audit.clock, &parts.clock));
    assert!(Arc::ptr_eq(&audit.new_id, &parts.new_id));
    assert!(Arc::ptr_eq(&audit.scheduler, &parts.scheduler));
    assert_eq!(
        audit.litellm_proxy_admin_name.as_deref(),
        Some(LITELLM_PROXY_ADMIN_NAME)
    );
}

#[test]
fn the_sink_reuses_the_pipeline_settings_clock_and_ids() {
    let state = state_for(&empty_config());
    let parts = &state.audit_sink.parts;
    assert!(Arc::ptr_eq(&parts.sink.settings, &parts.settings));
    assert!(Arc::ptr_eq(&parts.sink.clock, &parts.clock));
    assert!(Arc::ptr_eq(&parts.sink.new_id, &parts.new_id));
}

#[test]
fn the_repository_follows_the_shared_database() {
    let without_db = state_for(&empty_config());
    assert!(!without_db.audit_sink.parts.sink.repository.available());
    let store = Arc::new(PostgresStore { pool: None });
    let with_db = state_over(&empty_config(), Some(store));
    assert!(with_db.audit_sink.parts.sink.repository.available());
    let no_store = Repository { store: None };
    assert!(!no_store.available());
}

#[tokio::test]
async fn a_missing_writer_store_rejects_audit_rows() {
    let repository = Repository { store: None };
    let record = AuditLogRecord {
        id: String::from("audit-id"),
        updated_at: "2025-01-01T00:00:00+00:00".parse().unwrap(),
        changed_by: None,
        changed_by_api_key: None,
        action: AuditAction::Created,
        table_name: AuditTable::User,
        object_id: String::from("user-id"),
        before_value: None,
        updated_values: None,
    };
    assert!(matches!(
        repository.insert_audit_log(&record).await,
        Err(AuditRepositoryError::Unavailable)
    ));
}

#[test]
fn the_pipeline_claims_no_callbacks() {
    assert!(super::NoCallbacks.resolve("otel").is_none());
    assert!(
        super::NoCallbacks
            .build_dedicated_s3_logger(&JsonValue::Null)
            .is_err()
    );
}

#[tokio::test]
async fn the_spawner_runs_on_the_server_tracker() {
    let state = state_for(&empty_config());
    let tracker = TaskTracker::new();
    let parts = Slot::parts_with_tracker(&state, &tracker);
    let (release, wait) = oneshot::channel::<()>();
    let ran = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ran);
    let task: AuditCallbackFuture = Box::pin(async move {
        if wait.await.is_ok() {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    parts.spawner.spawn(task);
    assert!(
        !tracker.is_empty(),
        "the spawner tracks the write on the adopted tracker"
    );
    release.send(()).unwrap();
    tracker.close();
    tracker.wait().await;
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_existing_pipeline_adopts_the_server_tracker() {
    let state = state_for(&empty_config());
    let first = &state.audit_sink.parts;
    let tracker = TaskTracker::new();
    let adopted = Slot::parts_with_tracker(&state, &tracker);
    assert!(Arc::ptr_eq(first, &adopted));

    let (release, wait) = oneshot::channel::<()>();
    let ran = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&ran);
    let task: AuditCallbackFuture = Box::pin(async move {
        if wait.await.is_ok() {
            counter.fetch_add(1, Ordering::SeqCst);
        }
    });
    adopted.spawner.spawn(task);
    assert!(!tracker.is_empty());
    release.send(()).unwrap();
    tracker.close();
    tracker.wait().await;
    assert_eq!(ran.load(Ordering::SeqCst), 1);
}

#[test]
fn the_slot_reads_the_pipeline_shared_built() {
    let state = state_for(&empty_config());
    assert!(Arc::ptr_eq(&state.audit_sink.parts, &state.shared.audit));
}
