use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::audit::Settings;
use betterlite_config::sections::audit_events::Settings as AuditSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::audit::callbacks::{
    AuditLoggerBuildError, DedicatedAuditLoggerBuilder, NamedAuditCallbacks,
};
use betterlite_logging::audit::delivery::AuditDelivery;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditLogRepository, AuditRepositoryError,
};
use chrono::{DateTime, FixedOffset};
use tokio::task::yield_now;

use crate::audit::service::{AuditService, AuditServiceDeps};
use crate::user_bulk_create::audit::CreationAudit as _;
use crate::user_bulk_create::ports::AuditRow;

struct AuditRecorder(Mutex<Vec<AuditLogRecord>>);

#[async_trait]
impl AuditLogRepository for AuditRecorder {
    fn available(&self) -> bool {
        true
    }
    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        yield_now().await;
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
}

struct Clock(DateTime<FixedOffset>);
impl AuditClock for Clock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

struct NoCallbacks;
impl LoggerResolver for NoCallbacks {
    fn resolve(
        &self,
        _name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        Ok(None)
    }
}
impl DedicatedAuditLoggerBuilder for NoCallbacks {
    fn build(&self, _params: &JsonValue) -> Result<Arc<dyn CallbackLogger>, AuditLoggerBuildError> {
        Err(AuditLoggerBuildError::Parameters {
            source: serde_json::from_str::<String>("[").unwrap_err(),
        })
    }
}

fn audit_service(repository: Arc<AuditRecorder>) -> AuditService {
    let delivery = Arc::new(AuditDelivery {
        named: NamedAuditCallbacks {
            resolver: Arc::new(NoCallbacks),
            dedicated: Arc::new(NoCallbacks),
            cache: Mutex::default(),
        },
        worker: LoggingWorker::start(WorkerSettings::default()).unwrap(),
    });
    AuditService::start(AuditServiceDeps {
        settings: Settings {
            config: AuditSettings {
                store_audit_logs: Some(true),
                store_audit_logs_env: None,
                audit_log_callbacks: Vec::new(),
                s3_audit_callback_params: None,
            },
            audit_log_callbacks_present: false,
        },
        callbacks: Vec::new(),
        delivery,
        repository,
        clock: Arc::new(Clock(
            DateTime::parse_from_rfc3339("2026-05-03T00:00:00Z").unwrap(),
        )),
        new_id: Arc::new(|| "audit-id".to_owned()),
        worker_settings: WorkerSettings::default(),
    })
    .unwrap()
}

#[tokio::test]
async fn audit_fields_are_awaited_and_preserve_raw_json() {
    let repository = Arc::new(AuditRecorder(Mutex::default()));
    let service = audit_service(Arc::clone(&repository));
    let caller = CallerIdentity {
        user_id: Some("caller".to_owned()),
        api_key: None,
        metadata: None,
        team_metadata: None,
    };
    let row: AuditRow = serde_json::from_str(r#"{"user_id":"created","user_email":null,"metadata":"{}","spend":0,"extra":{"nested":null}}"#).unwrap();
    service.created(&row, &caller, "admin").await.unwrap();
    let records = repository.0.lock().unwrap().clone();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].action, AuditAction::Created);
    assert_eq!(records[0].table_name, AuditTable::User);
    assert_eq!(records[0].object_id, "created");
    assert_eq!(records[0].changed_by.as_deref(), Some("caller"));
    assert!(records[0].before_value.is_none());
    // The shared audit sink masks nested values after B793 omits top-level nulls.
    let expected: JsonValue = serde_json::from_str(
        r#"{"user_id":"created","metadata":"{}","spend":0,"extra":{"nested":"None"}}"#,
    )
    .unwrap();
    assert_eq!(records[0].updated_values, Some(expected));
    service.shutdown().await;
}
