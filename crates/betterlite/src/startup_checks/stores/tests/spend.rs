use std::collections::BTreeMap;
use std::error::Error;
use std::future::pending;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::{AuthCacheError, WriteOptions};
use betterlite_auth::auth_model_budgets::global_spend::{
    COORDINATOR_WAIT, GLOBAL_SPEND_LOG_PREFIX, GlobalSpendFetcher, ProxyBudgetAlert,
    ProxyBudgetAlertSink, ProxyBudgetRows, get_global_proxy_spend,
};
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_auth::spend_writes::source::SourceSpendCache;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::{BASE_DEFAULT_TTL_SECONDS, BackendError, CacheBackend as _};
use betterlite_cache::coordinator::{AsyncCacheProtocol as _, EventDrivenCacheCoordinator};
use betterlite_cache::dual_cache::DualCacheError;
use betterlite_config::sections::redis_failure_policy::Settings as BreakerSettings;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_models::decisions::Json;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis::request_batch::scope::request_redis_batch_scope;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router::redis_failure_policy::Settings as RedisPolicy;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_ops::coord_redis_boot::attach::{UsageAttach, UsageCaches};
use betterlite_server_ops::coord_redis_boot::init::{AdminPing, init_env_fallback};
use betterlite_server_ops::coord_redis_boot::settings::CoordinationLitellmSettings;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheWiring;
use betterlite_server_spend::spend_cache_update::cache::SpendCache as _;
use betterlite_server_spend::spend_cache_update::{cache_read_keys, read_cache_values};
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use crate::startup_checks::spend::GlobalSpendFetch as _;
use crate::startup_checks::stores::global_spend::{
    DatabaseGlobalSpend, FetcherCache, FetcherCacheError, RequestCache, StartupSpendCache,
};
use crate::startup_checks::stores::tests::support::{
    Case, FIXED_EPOCH_SECONDS, memory_caches, query_decimal,
};

struct GatedRows {
    spend: Option<Decimal>,
    started: Semaphore,
    release: Semaphore,
    calls: AtomicUsize,
}

impl GatedRows {
    async fn wait_until_started(&self) {
        let _permit = timeout(Duration::from_secs(1), self.started.acquire())
            .await
            .expect("the leader starts its load")
            .expect("the semaphore stays open");
    }
}

#[async_trait]
impl ProxyBudgetRows for GatedRows {
    async fn find_proxy_budget(&self) -> Result<Option<Decimal>, SpendReadError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.started.add_permits(1);
        let _release = self
            .release
            .acquire()
            .await
            .expect("the test releases the load");
        Ok(self.spend)
    }
}

struct StalledRows {
    calls: AtomicUsize,
}

enum CacheFault {
    PendingRead,
    PendingWrite,
    RejectWrite,
}

#[async_trait]
impl SourceSpendCache for CacheFault {
    async fn cached(&self, _key: &str) -> Option<Json> {
        if matches!(self, Self::PendingRead) {
            return pending().await;
        }
        None
    }
}

#[async_trait]
impl StartupSpendCache for CacheFault {
    async fn write_spend(
        &self,
        key: &str,
        amount: &Json,
        _options: WriteOptions,
    ) -> Result<(), AuthCacheError> {
        if matches!(self, Self::RejectWrite) {
            assert_eq!(key, GLOBAL_PROXY_SPEND_CACHE_KEY);
            assert_eq!(amount, &Json::Number(serde_json::Number::from(9_i64)));
            return Err(AuthCacheError::from(DualCacheError::NotASet {
                key: key.to_owned(),
            }));
        }
        pending().await
    }
}

#[async_trait]
impl ProxyBudgetRows for StalledRows {
    async fn find_proxy_budget(&self) -> Result<Option<Decimal>, SpendReadError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        pending::<()>().await;
        Ok(None)
    }
}

struct NoAlerts;

impl ProxyBudgetAlertSink for NoAlerts {
    fn schedule(&self, _alert: ProxyBudgetAlert) {}
}

#[tokio::test]
async fn auth_cache_write_errors_keep_the_backend_cause() {
    let cache = FetcherCache {
        cache: &CacheFault::RejectWrite,
        deadline_seconds: 5.0_f64,
    };
    let value = CacheValue::Text("9".to_owned());
    let error = cache
        .async_set_cache(GLOBAL_PROXY_SPEND_CACHE_KEY, value, None)
        .await
        .unwrap_err();
    assert_rejected_write(&error);
}

fn assert_rejected_write(error: &FetcherCacheError) {
    assert!(matches!(error, FetcherCacheError::Write(_)));
    let source = error
        .source()
        .unwrap()
        .downcast_ref::<AuthCacheError>()
        .unwrap();
    let AuthCacheError::Backend(backend) = source else {
        panic!("the auth cache write must retain its backend error");
    };
    let DualCacheError::NotASet { key } = backend.as_ref() else {
        panic!("the injected failure must survive the write");
    };
    assert_eq!(key, GLOBAL_PROXY_SPEND_CACHE_KEY);
}

#[tokio::test]
async fn wide_number_conversion_fails_before_the_cache_write() {
    let case = Case::new().await;
    let store = database_global_spend(&case);
    let wide = CacheValue::Text(format!("{}0", Decimal::MAX));
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let error = FetcherCache {
        cache: store.cache.as_ref(),
        deadline_seconds: 5.0_f64,
    }
    .async_set_cache(key, wide, None)
    .await
    .unwrap_err();
    assert!(matches!(error, FetcherCacheError::Range(_)));
    assert!(error.source().unwrap().is::<rust_decimal::Error>());
    assert_eq!(store.cache.async_get(key, false).await, None);
    case.close().await;
}

#[rstest]
#[case::above_maximum("1e19")]
#[case::below_minimum("-1e19")]
#[tokio::test]
async fn cold_request_reuses_spend_outside_signed_integer_bounds(#[case] digits: &str) {
    let case = Case::new().await;
    let total = Decimal::from_scientific(digits).unwrap();
    let insert = format!(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', {total})"#
    );
    case.execute(&insert).await;
    let store = database_global_spend(&case);
    let source = Some(store.fetcher.as_ref());
    let spend = get_global_proxy_spend(Decimal::TEN, source, "admin", "token")
        .await
        .unwrap();
    assert_eq!(spend, Some(total));
    assert!(matches!(
        store
            .cache
            .async_get(GLOBAL_PROXY_SPEND_CACHE_KEY, true)
            .await,
        Some(Json::Number(_))
    ));
    case.execute(r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#)
        .await;
    let hit = get_global_proxy_spend(Decimal::TEN, source, "admin", "token")
        .await
        .unwrap();
    assert_eq!(hit, Some(total));
    case.close().await;
}

async fn apply_response_cost(store: &DatabaseGlobalSpend, cost: Decimal) {
    let user: Json = serde_json::from_str(r#"{"user_id":"user-1","spend":1}"#).unwrap();
    store
        .cache
        .async_set(Some("user-1"), &user, WriteOptions::default())
        .await
        .unwrap();
    let keys = cache_read_keys(Some("user-1"), None, None, None, Some(cost));
    let cache = store.cache.as_ref();
    let values = read_cache_values(&keys, None, cache).await;
    assert_eq!(values.get("user-1"), Some(&user));
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let Some(Json::Number(number)) = values.get(key) else {
        panic!("the spend updater can only charge a numeric global total");
    };
    let current = Decimal::from_str(&number.to_string()).unwrap();
    let charged = current.checked_add(cost).unwrap();
    let updated = serde_json::Number::from_str(&charged.to_string()).unwrap();
    let entries = [(key.to_owned(), Json::Number(updated))];
    cache.write(&entries, cache.management_ttl(), false).await;
}

async fn assert_spend_over_budget(store: &DatabaseGlobalSpend, budget: Decimal, total: Decimal) {
    let spend = get_global_proxy_spend(budget, Some(store.fetcher.as_ref()), "admin", "token")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(spend, total);
    assert!(spend > budget);
}

const SPEND_READBACK_SQL: &str = r#"SELECT (row_to_json(entry)->>'spend') FROM "LiteLLM_UserTable" AS entry WHERE "user_id" = 'litellm-proxy-budget'"#;

#[tokio::test]
async fn postgres_spend_just_over_budget_survives_memory_and_redis_reads() {
    let fixture = RedisFixture::start().await.unwrap();
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 0.11000000000000001)"#,
    )
    .await;
    let total = query_decimal(&case.store, SPEND_READBACK_SQL)
        .await
        .unwrap();
    let store = database_global_spend(&case);
    let _redis = enable_redis_auth_cache(&store, &fixture).await;
    store.fetch_global_spend().await.unwrap();
    case.execute(r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#)
        .await;
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let budget = Decimal::new(11, 2);
    let expected = Json::Number(serde_json::Number::from_str(&total.to_string()).unwrap());
    assert_eq!(
        store.cache.async_get(key, true).await,
        Some(expected.clone())
    );
    assert_spend_over_budget(&store, budget, total).await;
    store
        .cache
        .in_memory_cache_for(key)
        .delete_cache(key)
        .unwrap();
    assert_eq!(store.cache.async_get(key, true).await, None);
    assert_spend_over_budget(&store, budget, total).await;
    assert_eq!(store.cache.async_get(key, true).await, Some(expected));
    case.close().await;
}

#[tokio::test]
async fn redis_spend_batch_backfills_the_same_decimal_in_memory() {
    let fixture = RedisFixture::start().await.unwrap();
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 123456789012345.6789)"#,
    )
    .await;
    let total = query_decimal(&case.store, SPEND_READBACK_SQL)
        .await
        .unwrap();
    let store = database_global_spend(&case);
    let _redis = enable_redis_auth_cache(&store, &fixture).await;
    store.fetch_global_spend().await.unwrap();
    case.execute(r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#)
        .await;
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let expected = Json::Number(serde_json::Number::from_str(&total.to_string()).unwrap());
    let memory = store.cache.in_memory_cache_for(key);
    memory.delete_cache(key).unwrap();
    assert_eq!(store.cache.async_get(key, true).await, None);
    let batch = store.cache.read(&[key.to_owned()], false).await.unwrap();
    assert_eq!(batch, vec![Some(expected.clone())]);
    assert_eq!(
        store.cache.async_get(key, true).await,
        Some(expected.clone())
    );
    memory.delete_cache(key).unwrap();
    assert_eq!(
        store.cache.async_get(key, false).await,
        Some(expected.clone())
    );
    assert_eq!(store.cache.async_get(key, true).await, Some(expected));
    case.close().await;
}

#[tokio::test]
async fn redis_spend_survives_memory_eviction_and_crosses_the_postgres_budget() {
    let fixture = RedisFixture::start().await.unwrap();
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 1e23)"#,
    )
    .await;
    let store = database_global_spend(&case);
    let redis = enable_redis_auth_cache(&store, &fixture).await;
    store.fetch_global_spend().await.unwrap();
    let budget = Decimal::from_scientific("1e23").unwrap();
    let source = Some(store.fetcher.as_ref());
    let before = get_global_proxy_spend(budget, source, "admin", "token")
        .await
        .unwrap();
    assert_eq!(before, Some(budget));
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    store
        .cache
        .in_memory_cache_for(key)
        .delete_cache(key)
        .unwrap();
    assert_eq!(store.cache.async_get(key, true).await, None);
    assert!(redis.async_get_cache(key).await.unwrap().is_some());
    let cost = Decimal::from_str("1000000000.00").unwrap();
    apply_response_cost(&store, cost).await;
    assert_spend_over_budget(&store, budget, budget.checked_add(cost).unwrap()).await;
    case.close().await;
}

#[tokio::test]
async fn response_cost_pushes_warmed_spend_above_the_budget_beyond_u64() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 1e20)"#,
    )
    .await;
    let store = database_global_spend(&case);
    store.fetch_global_spend().await.unwrap();
    let source = Some(store.fetcher.as_ref());
    let budget = Decimal::from_scientific("1e20").unwrap();
    let before = get_global_proxy_spend(budget, source, "admin", "token")
        .await
        .unwrap();
    assert_eq!(before, Some(budget));
    let cost = Decimal::from_str("1000000.00").unwrap();
    apply_response_cost(&store, cost).await;
    assert_spend_over_budget(&store, budget, budget.checked_add(cost).unwrap()).await;
    case.close().await;
}

#[rstest]
#[case::rounded_fraction("123456789012345.6789")]
#[case::unsigned_max("18446744073709551615")]
#[case::wide_power("1e20")]
#[tokio::test]
async fn request_cache_preserves_every_digit_of_a_wide_total(#[case] literal: &str) {
    let case = Case::new().await;
    let insert = format!(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', {literal})"#
    );
    case.execute(&insert).await;
    let total = query_decimal(&case.store, SPEND_READBACK_SQL)
        .await
        .unwrap();
    let store = database_global_spend(&case);
    store.fetch_global_spend().await.unwrap();
    case.execute(r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#)
        .await;
    let keys = [GLOBAL_PROXY_SPEND_CACHE_KEY.to_owned()];
    let batch = store.cache.read(&keys, false).await.unwrap();
    let [Some(Json::Number(number))] = batch.as_slice() else {
        panic!("the spend updater needs a JSON number");
    };
    assert_eq!(Decimal::from_str(&number.to_string()).unwrap(), total);
    let spend =
        get_global_proxy_spend(Decimal::TEN, Some(store.fetcher.as_ref()), "admin", "token")
            .await
            .unwrap();
    assert_eq!(spend, Some(total));
    case.close().await;
}

#[rstest]
#[case::maximum(i64::MAX)]
#[case::minimum(i64::MIN)]
#[tokio::test]
async fn signed_integer_limits_stay_numeric_in_the_auth_cache(#[case] limit: i64) {
    let caches = memory_caches();
    let auth = Arc::clone(&caches.cache);
    let cache = RequestCache { auth };
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let value = CacheValue::Text(limit.to_string());
    cache.async_set_cache(key, value, None).await.unwrap();
    assert_eq!(
        caches.cache.async_get(key, true).await,
        Some(Json::Number(serde_json::Number::from(limit)))
    );
}

struct RedisEvents;

impl ServiceHooks for RedisEvents {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

async fn enable_redis_auth_cache(
    store: &DatabaseGlobalSpend,
    fixture: &RedisFixture,
) -> Arc<RedisCache> {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::from([(
            "REDIS_URL".to_owned(),
            fixture.as_ref().to_owned(),
        )]))),
    };
    let wiring = RedisCacheWiring {
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(RedisEvents),
        policy: RedisPolicy::from(&BreakerSettings::default()),
        clock: Arc::new(|| Duration::ZERO),
        default_ttl: BASE_DEFAULT_TTL_SECONDS,
        default_major_version: 7,
    };
    let settings = CoordinationLitellmSettings {
        enable_redis_auth_cache: Some(true),
    };
    let spend = memory_caches();
    let cli = memory_caches();
    let config = memory_caches();
    let attach = UsageAttach {
        caches: UsageCaches {
            spend_counter: spend.cache.tier("spend"),
            cli_sso: cli.cache.tier("cli"),
            config: config.cache.tier("config"),
            auth: store.cache.as_ref(),
        },
        default_redis_ttl: None,
    };
    init_env_fallback(&settings, &wiring, &secrets, &AdminPing, &attach)
        .await
        .unwrap()
}

#[tokio::test]
async fn request_batches_the_redis_set_and_publishes_to_memory_immediately() {
    let fixture = RedisFixture::start().await.unwrap();
    let rows = Arc::new(GatedRows {
        spend: Some(Decimal::from(17_i64)),
        started: Semaphore::new(0),
        release: Semaphore::new(1),
        calls: AtomicUsize::new(0),
    });
    let store = global_spend(rows, 5.0_f64);
    let redis = enable_redis_auth_cache(&store, &fixture).await;
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let request =
        get_global_proxy_spend(Decimal::TEN, Some(store.fetcher.as_ref()), "admin", "token");
    let (batches, spend) = request_redis_batch_scope(Duration::from_secs(2), request).await;
    assert_eq!(spend.unwrap(), Some(Decimal::from(17_i64)));
    assert_eq!(batches.batch(&redis).pending(), 1);
    assert_eq!(
        store.cache.async_get(key, true).await,
        Some(Json::Number(serde_json::Number::from(17_i64)))
    );
    assert_eq!(redis.async_get_cache(key).await.unwrap(), None);
    batches.flush_all().await;
    assert_eq!(
        redis.async_get_cache(key).await.unwrap(),
        Some(CachedValue::Number(serde_json::Number::from(17_i64)))
    );
}

#[rstest]
#[case::invalid_number(CacheValue::Text("bad".to_owned()))]
#[case::unserializable_bytes(CacheValue::Bytes(vec![1_u8]))]
#[tokio::test]
async fn spend_encoding_preserves_number_and_serialization_errors(#[case] value: CacheValue) {
    let case = Case::new().await;
    let store = database_global_spend(&case);
    let error = FetcherCache {
        cache: store.cache.as_ref(),
        deadline_seconds: 5.0_f64,
    }
    .async_set_cache(GLOBAL_PROXY_SPEND_CACHE_KEY, value, None)
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        FetcherCacheError::Number(_) | FetcherCacheError::Payload(_)
    ));
    assert!(error.source().unwrap().is::<serde_json::Error>());
    assert_eq!(
        store
            .cache
            .async_get(GLOBAL_PROXY_SPEND_CACHE_KEY, false)
            .await,
        None
    );
    case.close().await;
}

fn adapter_cause(error: &BackendError) -> &FetcherCacheError {
    assert!(matches!(
        error,
        BackendError::Adapter {
            operation: "cache request spend",
            ..
        }
    ));
    error
        .source()
        .unwrap()
        .downcast_ref::<FetcherCacheError>()
        .unwrap()
}

#[tokio::test]
async fn request_cache_rejects_bad_spend_without_replacing_the_total() {
    let rows = Arc::new(StalledRows {
        calls: AtomicUsize::new(0),
    });
    let store = global_spend(rows, 5.0_f64);
    let cache = &store.fetcher.cache;
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let total = CacheValue::Text("12.5".to_owned());
    cache
        .async_set_cache(key, total, Some(12.0_f64))
        .await
        .unwrap();
    let invalid = CacheValue::Text("bad".to_owned());
    let error = cache.async_set_cache(key, invalid, None).await.unwrap_err();
    let cause = adapter_cause(&error);
    assert!(matches!(cause, FetcherCacheError::Number(_)));
    assert!(cause.source().unwrap().is::<serde_json::Error>());
    let remaining = cache.async_get_cache(key).await.unwrap();
    assert_eq!(remaining, Some(CacheValue::Text("12.5".to_owned())));
}

#[tokio::test]
async fn request_write_distinguishes_range_and_encoding_failures() {
    let cache = RequestCache {
        auth: memory_caches().cache,
    };
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let wide = CacheValue::Text(format!("{}0", Decimal::MAX));
    let overflow = cache.async_set_cache(key, wide, None).await.unwrap_err();
    let range = adapter_cause(&overflow);
    assert!(matches!(range, FetcherCacheError::Range(_)));
    assert!(range.source().unwrap().is::<rust_decimal::Error>());
    let non_finite = cache
        .async_set_cache(key, CacheValue::Float(f64::INFINITY), None)
        .await
        .unwrap_err();
    assert!(matches!(
        adapter_cause(&non_finite),
        FetcherCacheError::NonFinite
    ));
    let bytes = CacheValue::Bytes(vec![1_u8]);
    let encoding = cache.async_set_cache(key, bytes, None).await.unwrap_err();
    let payload = adapter_cause(&encoding);
    assert!(matches!(payload, FetcherCacheError::Payload(_)));
    assert!(payload.source().unwrap().is::<serde_json::Error>());
    assert_eq!(cache.async_get_cache(key).await.unwrap(), None);
}

#[tokio::test]
async fn request_cache_retains_the_auth_cache_write_cause() {
    let cache = RequestCache {
        auth: Arc::new(CacheFault::RejectWrite),
    };
    let input = CacheValue::Text("9".to_owned());
    let error = cache
        .async_set_cache(GLOBAL_PROXY_SPEND_CACHE_KEY, input, None)
        .await
        .unwrap_err();
    assert_rejected_write(adapter_cause(&error));
}

#[tokio::test]
async fn shared_auth_cache_backend_preserves_an_explicit_ttl() {
    let case = Case::new().await;
    let backend = database_global_spend(&case);
    FetcherCache {
        cache: backend.cache.as_ref(),
        deadline_seconds: 5.0_f64,
    }
    .async_set_cache(
        GLOBAL_PROXY_SPEND_CACHE_KEY,
        CacheValue::Text("12.5".to_owned()),
        Some(12.0_f64),
    )
    .await
    .unwrap();
    let entries = backend
        .cache
        .in_memory_cache_for(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .ttl_entries()
        .unwrap();
    assert_eq!(
        entries
            .iter()
            .find(|(key, _expiry)| key == GLOBAL_PROXY_SPEND_CACHE_KEY)
            .map(|(_key, expiry)| *expiry),
        Some(FIXED_EPOCH_SECONDS + 12.0_f64)
    );
    case.close().await;
}

fn global_spend(rows: Arc<dyn ProxyBudgetRows>, deadline_seconds: f64) -> DatabaseGlobalSpend {
    DatabaseGlobalSpend::new(memory_caches().cache, |cache| GlobalSpendFetcher {
        rows,
        cache,
        coordinator: EventDrivenCacheCoordinator::new(
            GLOBAL_SPEND_LOG_PREFIX.to_owned(),
            COORDINATOR_WAIT,
        ),
        tracker: Arc::new(DbLookupStallTracker {
            clock: SystemClock,
            last_hit: Mutex::new(None),
        }),
        tasks: TaskTracker::new(),
        default_deadline_seconds: deadline_seconds,
        alerts: Arc::new(NoAlerts),
    })
}

fn database_global_spend(case: &Case) -> DatabaseGlobalSpend {
    let concrete = Arc::clone(&case.store);
    let rows: Arc<dyn ProxyBudgetRows> = concrete;
    global_spend(rows, 5.0_f64)
}

async fn assert_cached_spend(store: &DatabaseGlobalSpend, digits: &str) {
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let total = serde_json::Number::from_str(digits).unwrap();
    assert_eq!(
        store.cache.async_get(key, false).await,
        Some(Json::Number(total))
    );
    let spend =
        get_global_proxy_spend(Decimal::ONE, Some(store.fetcher.as_ref()), "admin", "token")
            .await
            .unwrap();
    assert_eq!(spend, Some(Decimal::from_str(digits).unwrap()));
}

async fn release_one_shared_spend_load(rows: &GatedRows) {
    rows.wait_until_started().await;
    sleep(Duration::from_millis(20)).await;
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
    rows.release.add_permits(2);
}

#[tokio::test]
async fn global_spend_warms_auth_cache_with_seeded_total() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 12.5)"#,
    )
    .await;
    let store = database_global_spend(&case);
    store.fetch_global_spend().await.unwrap();
    assert_cached_spend(&store, "12.5").await;
    assert_eq!(store.fetcher.cache.default_ttl(), BASE_DEFAULT_TTL_SECONDS);
    case.close().await;
}

#[tokio::test]
async fn global_spend_keeps_an_existing_cached_total() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 12.5)"#,
    )
    .await;
    let store = database_global_spend(&case);
    store
        .cache
        .async_set(
            Some(GLOBAL_PROXY_SPEND_CACHE_KEY),
            &Json::Number(serde_json::Number::from_str("99.5").unwrap()),
            WriteOptions::default(),
        )
        .await
        .unwrap();
    store.fetch_global_spend().await.unwrap();
    assert_cached_spend(&store, "99.5").await;
    case.close().await;
}

#[tokio::test]
async fn global_spend_without_a_proxy_row_warms_the_cache_with_null() {
    let case = Case::new().await;
    let store = database_global_spend(&case);
    store.fetch_global_spend().await.unwrap();
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    assert_eq!(store.cache.async_get(key, false).await, None);
    let memory = store.cache.in_memory_cache_for(key);
    assert_eq!(memory.get_cache(key).unwrap(), Some(CacheValue::Null));
    case.close().await;
}

#[tokio::test]
async fn global_spend_concurrent_misses_share_one_read() {
    let rows = Arc::new(GatedRows {
        spend: Some(Decimal::new(125, 1)),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let store = global_spend(rows_port, 5.0_f64);
    let leader = store.fetch_global_spend();
    let follower = async {
        rows.wait_until_started().await;
        rows.release.add_permits(1);
        store.fetch_global_spend().await
    };
    let (first, second) = tokio::join!(leader, follower);
    first.unwrap();
    second.unwrap();
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
    assert_cached_spend(&store, "12.5").await;
}

#[tokio::test]
async fn global_spend_warmup_and_authenticated_request_share_one_read() {
    let rows = Arc::new(GatedRows {
        spend: Some(Decimal::new(125, 1)),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let store = global_spend(rows_port, 5.0_f64);
    let warmup = store.fetch_global_spend();
    let authenticated =
        get_global_proxy_spend(Decimal::ONE, Some(store.fetcher.as_ref()), "admin", "token");
    let release = release_one_shared_spend_load(rows.as_ref());
    let (warm, request, ()) = tokio::join!(biased; warmup, authenticated, release);
    warm.unwrap();
    assert_eq!(request.unwrap(), Some(Decimal::new(125, 1)));
    assert_cached_spend(&store, "12.5").await;
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn request_leading_warmup_populates_the_shared_cache() {
    let rows = Arc::new(GatedRows {
        spend: Some(Decimal::new(125, 1)),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let store = global_spend(concrete, 5.0_f64);
    let request =
        get_global_proxy_spend(Decimal::ONE, Some(store.fetcher.as_ref()), "admin", "token");
    let warmup = async {
        rows.wait_until_started().await;
        rows.release.add_permits(1);
        store.fetch_global_spend().await.unwrap();
    };
    let (result, ()) = tokio::join!(request, warmup);
    assert_eq!(result.unwrap(), Some(Decimal::new(125, 1)));
    assert_cached_spend(&store, "12.5").await;
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn global_spend_stalled_lookup_fails_at_the_deadline() {
    let rows = Arc::new(StalledRows {
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let store = global_spend(rows_port, 0.05_f64);
    let fetcher = &store.fetcher;
    let error = store.fetch_global_spend().await.unwrap_err();
    assert!(
        error.message.contains("loading the value"),
        "{}",
        error.message
    );
    assert!(fetcher.tracker.stalled_within(60.0_f64));
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
    fetcher.tasks.close();
    fetcher.tasks.wait().await;
}

#[tokio::test]
async fn global_spend_rejects_an_unrepresentable_deadline_before_reading() {
    let rows = Arc::new(StalledRows {
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let store = global_spend(rows_port, f64::MAX);
    let error = store
        .fetch_rows(&CacheFault::PendingRead)
        .await
        .unwrap_err();
    assert!(error.message.contains("unrepresentable"));
    assert_eq!(rows.calls.load(Ordering::SeqCst), 0_usize);
}

#[tokio::test]
async fn global_spend_stalled_cache_fails_at_the_deadline() {
    let rows = Arc::new(StalledRows {
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let store = global_spend(rows_port, 0.05_f64);
    let error = store
        .fetch_rows(&CacheFault::PendingRead)
        .await
        .unwrap_err();
    assert!(error.message.contains("global spend cache read"));
    assert_eq!(rows.calls.load(Ordering::SeqCst), 0_usize);
}

#[tokio::test]
async fn global_spend_stalled_cache_write_fails_at_the_deadline() {
    let rows = Arc::new(GatedRows {
        spend: Some(Decimal::new(125, 1)),
        started: Semaphore::new(0),
        release: Semaphore::new(1),
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let store = global_spend(rows_port, 0.05_f64);
    let error = store
        .fetch_rows(&CacheFault::PendingWrite)
        .await
        .unwrap_err();
    assert!(error.message.contains("global spend cache write"));
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn authenticated_spend_tracks_auth_increments_and_resets() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 9)"#,
    )
    .await;
    let store = database_global_spend(&case);
    store.fetch_global_spend().await.unwrap();
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let ceiling = Decimal::TEN;
    let source = Some(store.fetcher.as_ref());
    let before = get_global_proxy_spend(ceiling, source, "admin", "token")
        .await
        .unwrap();
    assert_eq!(before, Some(Decimal::new(9, 0)));
    store
        .cache
        .in_memory_cache_for(key)
        .increment_cache(key, 2.0_f64, None)
        .unwrap();
    let after = get_global_proxy_spend(ceiling, source, "admin", "token")
        .await
        .unwrap();
    assert_eq!(after, Some(Decimal::new(11, 0)));
    case.execute(
        r#"UPDATE "LiteLLM_UserTable" SET "spend" = 0 WHERE "user_id" = 'litellm-proxy-budget'"#,
    )
    .await;
    store
        .cache
        .async_delete_keys(&[key.to_owned()])
        .await
        .unwrap();
    let reset = get_global_proxy_spend(ceiling, source, "admin", "token")
        .await
        .unwrap();
    assert_eq!(reset, Some(Decimal::ZERO));
    case.close().await;
}

#[tokio::test]
async fn exact_tenth_at_the_budget_limit_is_not_an_overrun() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 0.1)"#,
    )
    .await;
    let store = database_global_spend(&case);
    store.fetch_global_spend().await.unwrap();
    let cached = store
        .fetcher
        .cache
        .async_get_cache(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .await
        .unwrap();
    assert_eq!(cached, Some(CacheValue::Text("0.1".to_owned())));
    let limit = Decimal::new(1, 1);
    let spend = get_global_proxy_spend(limit, Some(store.fetcher.as_ref()), "admin", "token")
        .await
        .unwrap();
    assert_eq!(spend, Some(limit));
    assert_cached_spend(&store, "0.1").await;
    case.close().await;
}
