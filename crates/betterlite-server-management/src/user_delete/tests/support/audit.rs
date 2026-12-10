use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackConfig, AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry,
    AuditLogCallback, AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::AuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditEventSink, AuditLogRepository, AuditRepositoryError,
};
use chrono::{DateTime, FixedOffset};
use tokio_util::task::TaskTracker;

use crate::user_delete::audit::SinkUserAudit;

pub(crate) struct StaticAuditSettings {
    pub enabled: bool,
}

impl AuditSettings for StaticAuditSettings {
    fn is_audit_logging_enabled(&self, _explicit: Option<bool>) -> bool {
        self.enabled
    }

    fn audit_log_callbacks(&self) -> &[AuditCallbackConfig] {
        &[]
    }

    fn s3_audit_callback_params(&self) -> Option<&JsonValue> {
        None
    }
}

pub(crate) struct FixedClock;

impl AuditClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .expect("the fixed timestamp parses")
    }
}

pub(crate) struct NoCallbacks;

impl AuditCallbackRegistry for NoCallbacks {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

#[derive(Default)]
pub(crate) struct RecordingRepository {
    pub records: Arc<Mutex<Vec<AuditLogRecord>>>,
    pub available: bool,
}

impl RecordingRepository {
    fn lock(&self) -> MutexGuard<'_, Vec<AuditLogRecord>> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl AuditLogRepository for RecordingRepository {
    fn available(&self) -> bool {
        self.available
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.lock().push(record.clone());
        Ok(())
    }
}

pub(crate) struct SinkHarness {
    pub audit: SinkUserAudit,
    pub repository: RecordingRepository,
    pub tasks: TaskTracker,
}

impl SinkHarness {
    pub(crate) fn records(&self) -> Vec<AuditLogRecord> {
        self.repository.lock().clone()
    }

    pub(crate) async fn drain(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }
}

pub(crate) fn sink_harness(enabled: bool) -> SinkHarness {
    let tasks = TaskTracker::new();
    let repository = RecordingRepository {
        records: Arc::new(Mutex::new(Vec::new())),
        available: true,
    };
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: tasks.clone(),
    });
    let sink = AuditEventSink {
        settings: Arc::new(StaticAuditSettings { enabled }),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(RecordingRepository {
            records: Arc::clone(&repository.records),
            available: true,
        }),
        clock: Arc::new(FixedClock),
        new_id: Arc::new(|| String::from("audit-id")),
    };
    SinkHarness {
        audit: SinkUserAudit {
            sink: Arc::new(sink),
            spawner,
            litellm_proxy_admin_name: Some(String::from("LiteLLM Proxy Admin")),
        },
        repository,
        tasks,
    }
}
