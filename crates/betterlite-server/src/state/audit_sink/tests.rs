#![cfg(test)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

use betterlite_config::audit::Settings as ServiceSettings;
use betterlite_config::sections::audit_events::Settings as AuditEventsSettings;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_server_base::audit_events::callbacks::AuditCallbackFuture;
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository as _, AuditRepositoryError, ObjectAuditLog,
};
use betterlite_server_management::audit::callbacks::AuditCallbackEntry;
use betterlite_server_management::audit::service::AuditService;
use tokio_util::task::TaskTracker;

use super::{Parts, Repository, Slot};
use crate::app::callbacks::audit_startup::tests::support::{
    RecordingLogger, RecordingRepository, start,
};
use crate::routes::tests::{empty_config, state_for, state_from};
use crate::server::inputs::{AuditServiceSlot, StartupOutputs};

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
    let settings = AuditEventsSettings::default();
    let without_db = Parts::build(&settings, None, &Arc::default(), TaskTracker::new());
    assert!(!without_db.sink.repository.available());
    let store = Arc::new(PostgresStore { pool: None });
    let with_db = Parts::build(&settings, Some(&store), &Arc::default(), TaskTracker::new());
    assert!(with_db.sink.repository.available());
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

fn policy(store_audit_logs: bool) -> AuditEventsSettings {
    AuditEventsSettings {
        store_audit_logs: Some(store_audit_logs),
        store_audit_logs_env: None,
        audit_log_callbacks: Vec::new(),
        s3_audit_callback_params: None,
    }
}

// a started AuditService with one recording logger in litellm.audit_log_callbacks, as start_audit leaves it
pub(crate) struct StartedService {
    pub(crate) service: Arc<AuditService>,
    pub(crate) logger: Arc<RecordingLogger>,
}

pub(crate) fn started_service(store_audit_logs: bool) -> StartedService {
    let fixture = start(&ServiceSettings {
        config: policy(store_audit_logs),
        audit_log_callbacks_present: false,
    });
    let logger: Arc<dyn CallbackLogger> = Arc::<RecordingLogger>::clone(&fixture.logger);
    fixture
        .service
        .callbacks
        .lock()
        .unwrap()
        .push(AuditCallbackEntry::Logger(logger));
    StartedService {
        service: Arc::new(fixture.service),
        logger: fixture.logger,
    }
}

// in-memory outputs whose audit slot holds the service, set before Shared reads it
pub(crate) fn outputs_with(service: &Arc<AuditService>) -> StartupOutputs {
    let mut outputs = StartupOutputs::in_memory().unwrap();
    outputs.audit = Arc::new(AuditServiceSlot::from(Arc::clone(service)));
    outputs
}

fn team_row(caller: &CallerIdentity) -> ObjectAuditLog<'_> {
    ObjectAuditLog {
        object_id: "team-1",
        action: AuditAction::Updated,
        litellm_changed_by: None,
        caller,
        litellm_proxy_admin_name: None,
        table_name: AuditTable::Team,
        before_value: None,
        after_value: Some("{}"),
    }
}

#[tokio::test]
async fn pipeline_delivers_to_the_service() {
    let started = started_service(true);
    let state = state_from(&empty_config(), outputs_with(&started.service)).await;
    let caller = CallerIdentity::default();
    let sink = &state.audit_sink.parts.sink;
    sink.create_object_audit_log(team_row(&caller)).await;
    started.service.shutdown().await;
    let delivered = started.logger.delivered.lock().unwrap().clone();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].object_id, "team-1");
    assert_eq!(delivered[0].action, AuditAction::Updated.as_str());
    assert_eq!(delivered[0].table_name, AuditTable::Team.as_str());
}

#[tokio::test]
async fn pipeline_uses_the_started_service() {
    let started = started_service(true);
    let outputs = outputs_with(&started.service);
    let slot = Arc::clone(&outputs.audit);
    let state = state_from(&empty_config(), outputs).await;
    let parts = &state.audit_sink.parts;
    assert!(Arc::ptr_eq(&parts.service, &slot));
    let held = parts.service.get().unwrap();
    assert!(Arc::ptr_eq(held, &started.service));
    started.service.shutdown().await;
}

#[tokio::test]
async fn pipeline_skips_when_disabled() {
    let started = started_service(false);
    let state = state_from(&empty_config(), outputs_with(&started.service)).await;
    let caller = CallerIdentity::default();
    let sink = &state.audit_sink.parts.sink;
    sink.create_object_audit_log(team_row(&caller)).await;
    started.service.shutdown().await;
    assert!(started.logger.delivered.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pipeline_without_a_service_writes_the_row() {
    let parts = Parts::build(&policy(true), None, &Arc::default(), TaskTracker::new());
    assert!(parts.service.get().is_none());
    let rows = Arc::new(RecordingRepository {
        inserted: Mutex::new(Vec::new()),
    });
    let sink = AuditEventSink {
        settings: Arc::clone(&parts.settings),
        callbacks: Arc::clone(&parts.sink.callbacks),
        repository: Arc::<RecordingRepository>::clone(&rows),
        clock: Arc::clone(&parts.clock),
        new_id: Arc::clone(&parts.new_id),
    };
    let caller = CallerIdentity::default();
    sink.create_object_audit_log(team_row(&caller)).await;
    let inserted = rows.inserted.lock().unwrap().clone();
    assert_eq!(inserted.len(), 1);
    assert_eq!(inserted[0].object_id, "team-1");
}
