use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_config::sections::audit_events::Settings as AuditConfig;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture, AuditCallbackRegistry,
    AuditLogCallback, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};

use crate::team_create::audit::SinkTeamCreateAudit;
use crate::team_create::ports::{TeamCreateAudit as _, TeamCreateAuditEntry};

#[derive(Default)]
struct CountingSpawner {
    spawns: AtomicUsize,
}

impl AuditTaskSpawner for CountingSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        self.spawns.fetch_add(1, Ordering::SeqCst);
        drop(task);
    }
}

struct NoCallbacks;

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

struct NoRepository;

#[async_trait]
impl AuditLogRepository for NoRepository {
    fn available(&self) -> bool {
        false
    }

    async fn insert_audit_log(&self, _record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        Err(AuditRepositoryError::Unavailable)
    }
}

fn sink(logs: Option<bool>, spawner: &Arc<CountingSpawner>) -> SinkTeamCreateAudit {
    let settings = ConfiguredAuditSettings {
        config: AuditConfig {
            store_audit_logs: logs,
            store_audit_logs_env: None,
            audit_log_callbacks: Vec::new(),
            s3_audit_callback_params: None,
        },
        callbacks: Vec::new(),
    };
    let event_sink = AuditEventSink {
        settings: Arc::new(settings),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::<CountingSpawner>::clone(spawner),
        )),
        repository: Arc::new(NoRepository),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| String::from("audit-id")),
    };
    SinkTeamCreateAudit {
        sink: Arc::new(event_sink),
        spawner: Arc::<CountingSpawner>::clone(spawner),
    }
}

#[test]
fn sink_enablement_reads_the_config() {
    let spawner = Arc::new(CountingSpawner::default());
    assert!(sink(Some(true), &spawner).is_enabled());
    assert!(!sink(Some(false), &spawner).is_enabled());
}

#[test]
fn sink_schedules_one_task() {
    let spawner = Arc::new(CountingSpawner::default());
    let audit = sink(Some(true), &spawner);
    audit.schedule(&TeamCreateAuditEntry {
        object_id: "team-1",
        after_value: "{\"owner\":\"ops\"}",
        litellm_changed_by: None,
        caller: &CallerIdentity::default(),
        litellm_proxy_admin_name: Some("litellm_proxy_admin"),
    });
    assert_eq!(spawner.spawns.load(Ordering::SeqCst), 1);
}
