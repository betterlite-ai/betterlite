use std::error::Error as _;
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
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::backend::memory::{MemoryCache, MemoryCacheOps as _};
use betterlite_cache::backend::{CacheBackend, CacheResult, Ttl};
use betterlite_cache::coordinator::{AsyncCacheProtocol as _, EventDrivenCacheCoordinator};
use betterlite_cache::dual_cache::DualCacheError;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_models::decisions::Json;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use crate::startup_checks::spend::GlobalSpendFetch as _;
use crate::startup_checks::stores::global_spend::{
    DatabaseGlobalSpend, FetcherCache, FetcherCacheError,
};
use crate::startup_checks::stores::tests::support::{Case, FIXED_EPOCH_SECONDS, memory_caches};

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

struct StalledCache;

struct StalledCacheWrite;

#[async_trait]
impl CacheBackend for StalledCache {
    fn default_ttl(&self) -> i64 {
        60_i64
    }

    async fn async_get_cache(&self, _key: &str) -> CacheResult<Option<CacheValue>> {
        pending().await
    }

    async fn async_set_cache(&self, _key: &str, _value: CacheValue, _ttl: Ttl) -> CacheResult<()> {
        pending().await
    }
}

#[async_trait]
impl CacheBackend for StalledCacheWrite {
    fn default_ttl(&self) -> i64 {
        60_i64
    }

    async fn async_get_cache(&self, _key: &str) -> CacheResult<Option<CacheValue>> {
        Ok(None)
    }

    async fn async_set_cache(&self, _key: &str, _value: CacheValue, _ttl: Ttl) -> CacheResult<()> {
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

fn memory_cache() -> Arc<dyn CacheBackend> {
    let operations = LocalMemoryOps::new(1024_i64, Arc::new(|| FIXED_EPOCH_SECONDS)).unwrap();
    Arc::new(MemoryCache { operations })
}

#[tokio::test]
async fn auth_cache_write_errors_keep_the_backend_cause() {
    let case = Case::new().await;
    let store = database_global_spend(&case);
    let wide = CacheValue::Text(u64::MAX.to_string());
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    let error = FetcherCache(&store)
        .async_set_cache(key, wide, None)
        .await
        .unwrap_err();
    let auth = error
        .source()
        .unwrap()
        .downcast_ref::<AuthCacheError>()
        .unwrap();
    let AuthCacheError::Backend(backend) = auth else {
        panic!("the unsupported numeric range should come from the backend");
    };
    assert!(matches!(
        backend.as_ref(),
        DualCacheError::UnrepresentableValue
    ));
    assert_eq!(store.cache.async_get(key, false).await, None);
    case.close().await;
}

#[rstest]
#[case::invalid_number(CacheValue::Text("bad".to_owned()))]
#[case::unserializable_bytes(CacheValue::Bytes(vec![1_u8]))]
#[tokio::test]
async fn spend_encoding_preserves_number_and_serialization_errors(#[case] value: CacheValue) {
    let case = Case::new().await;
    let store = database_global_spend(&case);
    let error = FetcherCache(&store)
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

#[tokio::test]
async fn shared_auth_cache_backend_preserves_an_explicit_ttl() {
    let case = Case::new().await;
    let backend = database_global_spend(&case);
    FetcherCache(&backend)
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

fn global_spend(
    rows: Arc<dyn ProxyBudgetRows>,
    cache: Arc<dyn CacheBackend>,
    deadline_seconds: f64,
) -> Arc<GlobalSpendFetcher> {
    Arc::new(GlobalSpendFetcher {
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
    DatabaseGlobalSpend {
        fetcher: global_spend(rows, memory_cache(), 5.0_f64),
        cache: memory_caches().cache,
    }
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
    let key = GLOBAL_PROXY_SPEND_CACHE_KEY;
    assert_eq!(
        store.fetcher.cache.async_get_ttl(key).await.unwrap(),
        Some(FIXED_EPOCH_SECONDS + 60.0_f64)
    );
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
    let store = DatabaseGlobalSpend {
        fetcher: global_spend(rows_port, memory_cache(), 5.0_f64),
        cache: memory_caches().cache,
    };
    let leader = store.fetch_rows();
    let follower = async {
        rows.wait_until_started().await;
        rows.release.add_permits(1);
        store.fetch_rows().await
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
    let fetcher = global_spend(rows_port, memory_cache(), 5.0_f64);
    let store = DatabaseGlobalSpend {
        cache: memory_caches().cache,
        fetcher: Arc::clone(&fetcher),
    };
    let warmup = store.fetch_global_spend();
    let authenticated =
        get_global_proxy_spend(Decimal::ONE, Some(fetcher.as_ref()), "admin", "token");
    let release = release_one_shared_spend_load(rows.as_ref());
    let (warm, request, ()) = tokio::join!(biased; warmup, authenticated, release);
    warm.unwrap();
    assert_eq!(request.unwrap(), Some(Decimal::new(125, 1)));
    assert_cached_spend(&store, "12.5").await;
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn request_leading_warmup_populates_both_caches() {
    let rows = Arc::new(GatedRows {
        spend: Some(Decimal::new(125, 1)),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let store = DatabaseGlobalSpend {
        fetcher: global_spend(concrete, memory_cache(), 5.0_f64),
        cache: memory_caches().cache,
    };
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
    let cache = memory_cache();
    let fetcher = global_spend(rows_port, cache, 0.05_f64);
    let store = DatabaseGlobalSpend {
        cache: memory_caches().cache,
        fetcher: Arc::clone(&fetcher),
    };
    let error = store.fetch_rows().await.unwrap_err();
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
    let cache: Arc<dyn CacheBackend> = Arc::new(StalledCache);
    let store = DatabaseGlobalSpend {
        cache: memory_caches().cache,
        fetcher: global_spend(rows_port, cache, f64::MAX),
    };
    let error = store.fetch_rows().await.unwrap_err();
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
    let cache: Arc<dyn CacheBackend> = Arc::new(StalledCache);
    let store = DatabaseGlobalSpend {
        cache: memory_caches().cache,
        fetcher: global_spend(rows_port, cache, 0.05_f64),
    };
    let error = store.fetch_rows().await.unwrap_err();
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
    let cache: Arc<dyn CacheBackend> = Arc::new(StalledCacheWrite);
    let store = DatabaseGlobalSpend {
        cache: memory_caches().cache,
        fetcher: global_spend(rows_port, cache, 0.05_f64),
    };
    let error = store.fetch_rows().await.unwrap_err();
    assert!(error.message.contains("global spend cache write"));
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
}
