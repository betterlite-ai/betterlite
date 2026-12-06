use std::collections::BTreeMap;
use std::mem::take;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::audit::Settings as AuditSettings;
use betterlite_config::sections::audit_events::Settings as SectionSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::audit::callbacks::{
    AuditLoggerBuildError, DedicatedAuditLoggerBuilder, NamedAuditCallbacks,
};
use betterlite_logging::audit::delivery::AuditDelivery;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditLogRepository, AuditRepositoryError,
};
use chrono::{DateTime, FixedOffset};

use crate::audit::service::{AuditService, AuditServiceDeps};
use crate::ui_settings_routes::audit::ServiceUiSettingsAudit;
use crate::ui_settings_routes::cache::DualUiSettingsCache;
use crate::ui_settings_routes::ports::{UiSettingsAudit as _, UiSettingsCache as _};
use crate::ui_settings_state::cache::{UI_SETTINGS_CACHE_KEY, UI_SETTINGS_CACHE_TTL_SECONDS};
use crate::ui_settings_state::values::decision_object;

use super::support::{json, settings};

fn memory_cache(now: &Arc<AtomicU32>) -> DualCache<LocalMemoryOps> {
    let clock_state = Arc::clone(now);
    let clock_of: Arc<dyn Fn() -> f64 + Send + Sync> =
        Arc::new(move || f64::from(clock_state.load(Ordering::SeqCst)));
    let memory = Arc::new(LocalMemoryOps::new(1024, clock_of).expect("the memory tier builds"));
    DualCache::new(
        memory,
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1000,
            redis_delete_chunk_size: 1000,
        },
    )
}

#[tokio::test]
async fn dual_cache_stores_the_sanitized_settings_for_the_ttl() {
    let now = Arc::new(AtomicU32::new(1_000));
    let cache = Arc::new(memory_cache(&now));
    let adapter = DualUiSettingsCache {
        cache: Arc::clone(&cache),
    };
    let stored = settings(r#"{"disable_agents": false, "enable_chat_ui": true}"#);
    adapter.store(&stored, UI_SETTINGS_CACHE_TTL_SECONDS).await;
    assert_eq!(
        cache.async_get_cache(UI_SETTINGS_CACHE_KEY, true).await,
        Some(decision_object(&stored))
    );
    now.fetch_add(599, Ordering::SeqCst);
    assert!(
        cache
            .async_get_cache(UI_SETTINGS_CACHE_KEY, true)
            .await
            .is_some()
    );
    now.fetch_add(2, Ordering::SeqCst);
    assert_eq!(
        cache.async_get_cache(UI_SETTINGS_CACHE_KEY, true).await,
        None
    );
}

struct EmptyResolver;

impl LoggerResolver for EmptyResolver {
    fn resolve(
        &self,
        _name: &str,
        _params: &BTreeMap<String, String>,
    ) -> Result<Option<Arc<dyn CallbackLogger>>, RegistryError> {
        Ok(None)
    }
}

struct EmptyBuilder;

impl DedicatedAuditLoggerBuilder for EmptyBuilder {
    fn build(&self, _params: &JsonValue) -> Result<Arc<dyn CallbackLogger>, AuditLoggerBuildError> {
        Err(AuditLoggerBuildError::Parameters {
            source: serde_json::from_str::<JsonValue>("{").expect_err("the text is not JSON"),
        })
    }
}

struct FixedClock;

impl AuditClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2024-05-06T07:08:09.123+00:00")
            .expect("the fixed clock is a timestamp")
    }
}

#[derive(Default)]
struct RecordingRepository {
    records: Mutex<Vec<AuditLogRecord>>,
}

impl RecordingRepository {
    fn records(&self) -> Vec<AuditLogRecord> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl AuditLogRepository for RecordingRepository {
    fn available(&self) -> bool {
        true
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record.clone());
        Ok(())
    }
}

#[derive(Default)]
struct RecordingSpawner {
    tasks: Mutex<Vec<AuditCallbackFuture>>,
}

impl RecordingSpawner {
    fn take(&self) -> Vec<AuditCallbackFuture> {
        take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl AuditTaskSpawner for RecordingSpawner {
    fn spawn(&self, task: AuditCallbackFuture) {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }
}

fn worker_settings() -> WorkerSettings {
    WorkerSettings {
        max_queue_size: 8,
        concurrency: 1,
        event_timeout: Duration::from_secs(5),
        shutdown_drain: Duration::from_secs(5),
        timeout_summary_window: Duration::from_secs(1),
    }
}

fn audit_settings(enabled: bool) -> AuditSettings {
    AuditSettings {
        config: SectionSettings {
            store_audit_logs: Some(enabled),
            store_audit_logs_env: None,
            audit_log_callbacks: Vec::new(),
            s3_audit_callback_params: None,
        },
        audit_log_callbacks_present: false,
    }
}

fn audit_service(settings: AuditSettings, repository: Arc<RecordingRepository>) -> AuditService {
    let resolver: Arc<dyn LoggerResolver> = Arc::new(EmptyResolver);
    let dedicated: Arc<dyn DedicatedAuditLoggerBuilder> = Arc::new(EmptyBuilder);
    let repository_port: Arc<dyn AuditLogRepository> = repository;
    let delivery = AuditDelivery {
        named: NamedAuditCallbacks {
            resolver,
            dedicated,
            cache: Mutex::new(BTreeMap::new()),
        },
        worker: LoggingWorker::start(worker_settings()).expect("the delivery starts"),
    };
    AuditService::start(AuditServiceDeps {
        settings,
        callbacks: Vec::new(),
        delivery: Arc::new(delivery),
        repository: repository_port,
        clock: Arc::new(FixedClock),
        new_id: Arc::new(|| "audit-id-1".to_owned()),
        worker_settings: worker_settings(),
    })
    .expect("the audit service starts")
}

#[tokio::test]
async fn audit_records_a_redacted_ui_settings_patch_when_enabled() {
    let repository = Arc::new(RecordingRepository::default());
    let spawner = Arc::new(RecordingSpawner::default());
    let spawner_port: Arc<dyn AuditTaskSpawner> = Arc::<RecordingSpawner>::clone(&spawner);
    let audit = ServiceUiSettingsAudit {
        service: Arc::new(audit_service(audit_settings(true), Arc::clone(&repository))),
        spawner: spawner_port,
    };
    let before = settings(r#"{"enable_chat_ui": true, "extra_unknown": 1}"#);
    let after = settings(r#"{"disable_agents_for_internal_users": true, "enable_chat_ui": false}"#);
    audit.schedule_patch(&before, &after, &CallerIdentity::default());
    let mut tasks = spawner.take();
    assert_eq!(tasks.len(), 1);
    let task = tasks.pop().expect("the audit task was scheduled");
    task.await;
    let records = repository.records();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.id, "audit-id-1");
    assert_eq!(record.action, AuditAction::Updated);
    assert_eq!(record.table_name, AuditTable::UiSettings);
    assert_eq!(record.object_id, "ui_settings");
    assert_eq!(record.changed_by.as_deref(), Some(LITELLM_PROXY_ADMIN_NAME));
    assert_eq!(
        record.before_value,
        Some(json(r#"{"enable_chat_ui": true, "extra_unknown": 1}"#))
    );
    assert_eq!(
        record.updated_values,
        Some(json(
            r#"{"disable_agents_for_internal_users": true, "enable_chat_ui": false}"#
        ))
    );
}

#[tokio::test]
async fn audit_schedules_nothing_when_logging_is_disabled() {
    let repository = Arc::new(RecordingRepository::default());
    let spawner = Arc::new(RecordingSpawner::default());
    let spawner_port: Arc<dyn AuditTaskSpawner> = Arc::<RecordingSpawner>::clone(&spawner);
    let audit = ServiceUiSettingsAudit {
        service: Arc::new(audit_service(
            audit_settings(false),
            Arc::clone(&repository),
        )),
        spawner: spawner_port,
    };
    let before = settings(r#"{"enable_chat_ui": true}"#);
    let after = settings(r#"{"enable_chat_ui": false}"#);
    audit.schedule_patch(&before, &after, &CallerIdentity::default());
    assert!(spawner.take().is_empty());
    assert!(repository.records().is_empty());
}
