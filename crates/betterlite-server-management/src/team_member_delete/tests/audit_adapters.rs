use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::team_rows::member::Member;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackConfig, AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture,
    AuditCallbackRegistry, AuditLogCallback, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::AuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use secrecy::SecretString;

use super::support;
use crate::key_events::audit::{KeyAuditScheduler, KeyEventAudit};
use crate::key_events::types::KeyEventCaller;
use crate::team_member_delete::audit::DeletedKeyAudit as _;
use crate::team_member_delete::membership::{MembershipAudit as _, SinkMembershipAudit};
use crate::team_membership_effects::audit::TeamMembershipAudit;

struct TestSettings {
    enabled: bool,
}

impl AuditSettings for TestSettings {
    fn is_audit_logging_enabled(&self, explicit: Option<bool>) -> bool {
        explicit.unwrap_or(self.enabled)
    }

    fn audit_log_callbacks(&self) -> &[AuditCallbackConfig] {
        &[]
    }

    fn s3_audit_callback_params(&self) -> Option<&JsonValue> {
        None
    }
}

#[derive(Default)]
struct RecordingScheduler {
    records: Mutex<Vec<AuditLogRecord>>,
}

impl RecordingScheduler {
    fn records(&self) -> Vec<AuditLogRecord> {
        self.records.lock().unwrap().clone()
    }
}

impl KeyAuditScheduler for RecordingScheduler {
    fn schedule(&self, record: AuditLogRecord) {
        self.records.lock().unwrap().push(record);
    }
}

#[derive(Default)]
struct RecordingRepository {
    inserted: Mutex<Vec<AuditLogRecord>>,
}

#[async_trait]
impl AuditLogRepository for RecordingRepository {
    fn available(&self) -> bool {
        true
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.inserted.lock().unwrap().push(record.clone());
        Ok(())
    }
}

#[derive(Default)]
struct CollectingSpawner {
    tasks: Mutex<Vec<AuditCallbackFuture>>,
}

impl CollectingSpawner {
    async fn run_all(&self) {
        let tasks: Vec<AuditCallbackFuture> = self.tasks.lock().unwrap().drain(..).collect();
        for task in tasks {
            task.await;
        }
    }
}

impl AuditTaskSpawner for CollectingSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        self.tasks.lock().unwrap().push(task);
    }
}

struct NoRegistry;

impl AuditCallbackRegistry for NoRegistry {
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

fn key_event_audit(scheduler: Arc<RecordingScheduler>) -> KeyEventAudit {
    KeyEventAudit {
        settings: Arc::new(TestSettings { enabled: true }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| "audit-1".to_owned()),
        scheduler,
        litellm_proxy_admin_name: None,
    }
}

fn key_event_caller() -> KeyEventCaller {
    KeyEventCaller {
        identity: CallerIdentity {
            user_id: Some("admin".to_owned()),
            api_key: Some(SecretString::from("sk-admin".to_owned())),
            metadata: None,
            team_metadata: None,
        },
        token: Some(SecretString::from("sk-admin".to_owned())),
    }
}

fn audit_sink(
    enabled: bool,
) -> (
    Arc<AuditEventSink>,
    Arc<RecordingRepository>,
    Arc<CollectingSpawner>,
) {
    let repository = Arc::new(RecordingRepository::default());
    let spawner = Arc::new(CollectingSpawner::default());
    let cloned_spawner = Arc::clone(&spawner);
    let task_spawner: Arc<dyn AuditTaskSpawner> = cloned_spawner;
    let cloned_repository = Arc::clone(&repository);
    let log_repository: Arc<dyn AuditLogRepository> = cloned_repository;
    let sink = AuditEventSink {
        settings: Arc::new(TestSettings { enabled }),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoRegistry),
            task_spawner,
        )),
        repository: log_repository,
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| "audit-1".to_owned()),
    };
    (Arc::new(sink), repository, spawner)
}

#[test]
fn deleted_key_audit_schedules_one_deleted_key_record() {
    let scheduler = Arc::new(RecordingScheduler::default());
    let audit = key_event_audit(Arc::clone(&scheduler));
    let keys = [support::key("k1", "team-1", "u1")];
    audit.schedule_deleted(&keys, &key_event_caller()).unwrap();
    let records = scheduler.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].object_id, "k1");
    assert_eq!(records[0].action, AuditAction::Deleted);
    assert_eq!(records[0].table_name, AuditTable::Key);
}

#[tokio::test]
async fn sink_membership_audit_writes_the_updated_object() {
    let (sink, repository, spawner) = audit_sink(true);
    let cloned_spawner = Arc::clone(&spawner);
    let task_spawner: Arc<dyn AuditTaskSpawner> = cloned_spawner;
    let adapter = SinkMembershipAudit {
        sink,
        spawner: task_spawner,
    };
    let before = [support::admin("u1")];
    let after: [Member; 0] = [];
    let caller = key_event_caller().identity;
    let entry = TeamMembershipAudit {
        team_id: "team-1",
        team_alias: None,
        before_members: &before,
        after_members: &after,
        caller: &caller,
        litellm_proxy_admin_name: Some("admin"),
    };
    adapter.schedule(&entry).unwrap();
    spawner.run_all().await;
    let inserted = repository.inserted.lock().unwrap();
    assert_eq!(inserted.len(), 1);
    assert_eq!(inserted[0].object_id, "team-1");
    assert_eq!(inserted[0].action, AuditAction::Updated);
    assert_eq!(inserted[0].table_name, AuditTable::Team);
}

#[tokio::test]
async fn sink_membership_audit_skips_equal_rosters() {
    let (sink, repository, spawner) = audit_sink(true);
    let cloned_spawner = Arc::clone(&spawner);
    let task_spawner: Arc<dyn AuditTaskSpawner> = cloned_spawner;
    let adapter = SinkMembershipAudit {
        sink,
        spawner: task_spawner,
    };
    let before = [support::admin("u1")];
    let after = [support::admin("u1")];
    let caller = key_event_caller().identity;
    let entry = TeamMembershipAudit {
        team_id: "team-1",
        team_alias: None,
        before_members: &before,
        after_members: &after,
        caller: &caller,
        litellm_proxy_admin_name: Some("admin"),
    };
    adapter.schedule(&entry).unwrap();
    spawner.run_all().await;
    assert!(repository.inserted.lock().unwrap().is_empty());
}
