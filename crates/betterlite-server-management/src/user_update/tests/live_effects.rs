use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, DeferredDelete, RedisMarker, SpendCounterCache,
};
use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::BackendError;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackConfig, AuditCallbackDispatcher, AuditCallbackError, AuditCallbackFuture,
    AuditCallbackRegistry, AuditLogCallback, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::AuditSettings;
use betterlite_server_base::audit_events::sink::{
    AuditEventSink, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};

use super::support::postgres_effects;
use crate::user_update::effects::{UserUpdateAudit, UserUpdateEffects as _};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct RecordingSpawner {
    spawned: AtomicUsize,
}

impl AuditTaskSpawner for RecordingSpawner {
    fn spawn(&self, _task: AuditCallbackFuture) {
        self.spawned.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct RecordingAuthCache {
    deleted: Mutex<Vec<String>>,
}

#[async_trait]
impl AuthInvalidationCache for RecordingAuthCache {
    fn redis_handle(&self, _key: &str) -> Option<Arc<dyn RedisMarker>> {
        None
    }

    fn management_ttl(&self) -> f64 {
        60.0_f64
    }

    async fn write_management(
        &self,
        _key: &str,
        _payload: &Json,
        _ttl: Option<f64>,
    ) -> Result<(), InvalidationError> {
        Ok(())
    }

    fn delete_sync(&self, _key: &str) -> Result<(), InvalidationError> {
        Ok(())
    }

    async fn delete_async(&self, key: &str) -> Result<(), InvalidationError> {
        lock(&self.deleted).push(key.to_owned());
        Ok(())
    }

    async fn delete_pre_call(&self, _key: &str) -> Result<DeferredDelete, InvalidationError> {
        Ok(DeferredDelete::Unqueued)
    }

    fn delete_memory(&self, _key: &str) -> Result<(), BackendError> {
        Ok(())
    }

    fn delete_redis(&self, _key: &str) -> Result<(), RedisAdminError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingTransport {
    evicted: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl InvalidationTransport for RecordingTransport {
    async fn publish(&self, _cache_key: &str, _new_value: Option<f64>, _ttl: Option<f64>) {}

    async fn evict_and_broadcast(&self, cache_keys: &[String], _local: &dyn LocalEviction) {
        lock(&self.evicted).push(cache_keys.to_vec());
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

struct DisabledAuditSettings;

impl AuditSettings for DisabledAuditSettings {
    fn is_audit_logging_enabled(&self, explicit: Option<bool>) -> bool {
        explicit.unwrap_or(false)
    }

    fn audit_log_callbacks(&self) -> &[AuditCallbackConfig] {
        &[]
    }

    fn s3_audit_callback_params(&self) -> Option<&JsonValue> {
        None
    }
}

struct NoAuditRows;

#[async_trait]
impl AuditLogRepository for NoAuditRows {
    fn available(&self) -> bool {
        false
    }

    async fn insert_audit_log(&self, _record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        Ok(())
    }
}

fn audit_sink(spawner: &Arc<RecordingSpawner>) -> AuditEventSink {
    let tasks: Arc<dyn AuditTaskSpawner> = Arc::<RecordingSpawner>::clone(spawner);
    AuditEventSink {
        settings: Arc::new(DisabledAuditSettings),
        callbacks: Arc::new(AuditCallbackDispatcher::new(Arc::new(NoCallbacks), tasks)),
        repository: Arc::new(NoAuditRows),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| String::from("audit-1")),
    }
}

fn memory_cache() -> Arc<DualCache<LocalMemoryOps>> {
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 0.0_f64);
    let memory = LocalMemoryOps::new(1024_i64, clock).expect("the memory tier");
    let settings = DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: 1000_usize,
        redis_delete_chunk_size: 1000_usize,
    };
    Arc::new(DualCache::new(Arc::new(memory), None, settings))
}

fn invalidation(
    auth: &Arc<RecordingAuthCache>,
    transport: &Arc<RecordingTransport>,
) -> AuthInvalidation {
    let auth_cache: Arc<dyn AuthInvalidationCache> = Arc::<RecordingAuthCache>::clone(auth);
    let publisher: Arc<dyn InvalidationTransport> = Arc::<RecordingTransport>::clone(transport);
    let spend: Arc<dyn SpendCounterCache> = memory_cache();
    AuthInvalidation {
        auth: auth_cache,
        usage: None,
        spend,
        transport: publisher,
        clock: Arc::new(SystemClock),
        access_group_ttl: 60.0_f64,
    }
}

#[test]
fn disconnected_database_is_not_connected() {
    assert!(
        !postgres_effects(None).database_connected(),
        "a store-less effect reports no database"
    );
}

#[tokio::test]
async fn audit_scheduling_reaches_the_spawner() {
    let spawner = Arc::new(RecordingSpawner::default());
    let mut effects = postgres_effects(None);
    effects.audit = Some(Arc::new(audit_sink(&spawner)));
    let tasks: Arc<dyn AuditTaskSpawner> = Arc::<RecordingSpawner>::clone(&spawner);
    effects.audit_spawner = tasks;
    effects
        .schedule_audit(UserUpdateAudit {
            user_id: String::from("u-1"),
            changed_by: Some(String::from("admin")),
            before_value: None,
            after_value: String::from("{}"),
        })
        .expect("the audit is scheduled");
    assert_eq!(
        spawner.spawned.load(Ordering::Relaxed),
        1,
        "the scheduled audit reaches the task spawner"
    );
}

#[tokio::test]
async fn spend_invalidation_clears_the_memory_counter() {
    let cache = memory_cache();
    let counter_key = "spend:user:u-1";
    cache
        .set_memory(counter_key, 7.5_f64, 60.0_f64)
        .expect("the warm counter");
    assert!(
        cache.get_cache(counter_key, true).is_some(),
        "the counter starts warm"
    );

    let mut effects = postgres_effects(None);
    effects.spend_layers = Some(Arc::clone(&cache));
    effects
        .invalidate_spend("u-1")
        .await
        .expect("the invalidation");

    assert!(
        cache.get_cache(counter_key, true).is_none(),
        "the stale in-memory counter is deleted"
    );
}

#[tokio::test]
async fn eviction_and_key_deletion_reach_the_caches() {
    let auth = Arc::new(RecordingAuthCache::default());
    let transport = Arc::new(RecordingTransport::default());
    let mut effects = postgres_effects(None);
    effects.invalidation = Some(Arc::new(invalidation(&auth, &transport)));

    effects.evict_user("u-1").await.expect("the eviction");
    assert_eq!(
        &*lock(&transport.evicted),
        &[vec![String::from("u-1")]],
        "the eviction broadcasts the user id"
    );

    effects
        .delete_cache_key("sk-cached-user")
        .await
        .expect("the cache key delete");
    assert_eq!(
        &*lock(&auth.deleted),
        &[String::from("sk-cached-user")],
        "the entitlement cache key is deleted"
    );
}
