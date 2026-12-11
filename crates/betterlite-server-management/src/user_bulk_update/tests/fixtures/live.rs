use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::sections::audit_events::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    TrackerSpawner,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use tokio_util::task::TaskTracker;

use crate::key_patch_fields::Row;
use crate::user_bulk_update::postgres::PostgresBulk;

#[derive(Default)]
pub(crate) struct Broadcasts(pub Mutex<Vec<Vec<String>>>);

#[async_trait]
impl InvalidationTransport for Broadcasts {
    async fn publish(&self, _key: &str, _value: Option<f64>, _ttl: Option<f64>) {}
    async fn evict_and_broadcast(&self, keys: &[String], _local: &dyn LocalEviction) {
        self.0.lock().unwrap().push(keys.to_vec());
    }
}

pub(crate) fn invalidation(broadcasts: &Arc<Broadcasts>) -> AuthInvalidation {
    let settings = DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: 1000,
        redis_delete_chunk_size: 1000,
    };
    let ordinary = Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).unwrap());
    let keys = Arc::new(LocalMemoryOps::new(1024, Arc::new(|| 0.0_f64)).unwrap());
    let cache = Arc::new(gateway_cache(
        Arc::clone(&ordinary),
        keys,
        None,
        settings,
        60.0_f64,
    ));
    AuthInvalidation {
        auth: cache,
        usage: None,
        spend: Arc::new(DualCache::new(ordinary, None, settings)),
        transport: Arc::<Broadcasts>::clone(broadcasts),
        clock: Arc::new(SystemClock),
        access_group_ttl: 60.0_f64,
    }
}

#[derive(Default)]
pub(crate) struct Records(pub Mutex<Vec<AuditLogRecord>>);

#[async_trait]
impl AuditLogRepository for Records {
    fn available(&self) -> bool {
        true
    }
    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
}

struct Registry;
impl AuditCallbackRegistry for Registry {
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

pub(crate) fn sink(records: &Arc<Records>, tasks: TaskTracker) -> AuditEventSink {
    AuditEventSink {
        settings: Arc::new(ConfiguredAuditSettings {
            config: Settings::default(),
            callbacks: Vec::new(),
        }),
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(Registry),
            Arc::new(TrackerSpawner { tasks }),
        )),
        repository: Arc::<Records>::clone(records),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| String::from("audit-id")),
    }
}

pub(crate) async fn observe_effects(backend: &PostgresBulk<'_>, patch: &Row) {
    use crate::user_bulk_update::effects::{BulkEffects as _, SnapshotUser};
    use crate::user_update::effects::UserUpdateAudit;
    use secrecy::SecretString;
    let verdicts = backend
        .preflight(&[SecretString::from("weak")])
        .await
        .unwrap();
    assert!(verdicts.first().unwrap().error.is_some());
    let result = backend
        .result(
            &SnapshotUser {
                user_id: String::from("target"),
                user_email: None,
            },
            patch,
        )
        .unwrap();
    assert!(result.success);
    backend
        .schedule_audit(UserUpdateAudit {
            user_id: String::from("caller"),
            changed_by: Some(String::from("header")),
            before_value: Some(String::from("Updated 1 users")),
            after_value: String::from("{}"),
        })
        .unwrap();
}

pub(crate) async fn observe_write(backend: &PostgresBulk<'_>) -> Row {
    use crate::user_bulk_update::effects::BulkEffects as _;
    use betterlite_db::budget_permission_rows::JsonData;
    let session = backend
        .users
        .store
        .as_ref()
        .unwrap()
        .session()
        .await
        .unwrap();
    let patch = Row::from([(
        String::from("user_email"),
        JsonData::String(String::from("changed@example.com")),
    )]);
    backend.write_all(&patch).await.unwrap();
    assert_eq!(
        session
            .query_one(r#"SELECT "user_email" FROM "LiteLLM_UserTable""#, &[])
            .await
            .unwrap()
            .get::<_, String>(0),
        "changed@example.com"
    );
    patch
}
