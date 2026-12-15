use std::future::pending;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_model_budgets::global_spend::{
    COORDINATOR_WAIT, GLOBAL_SPEND_LOG_PREFIX, GlobalSpendFetcher, ProxyBudgetAlert,
    ProxyBudgetAlertSink, ProxyBudgetRows, get_global_proxy_spend,
};
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_cache::backend::CacheBackend;
use betterlite_cache::backend::memory::MemoryCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::coordinator::EventDrivenCacheCoordinator;
use betterlite_cache::disk::Clock;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use rust_decimal::Decimal;
use tokio::sync::Semaphore;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;

use crate::startup_checks::spend::GlobalSpendFetch as _;
use crate::startup_checks::stores::global_spend::DatabaseGlobalSpend;
use crate::startup_checks::stores::tests::support::{Case, FIXED_EPOCH_SECONDS};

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
    let clock: Clock = Arc::new(|| FIXED_EPOCH_SECONDS);
    let operations = LocalMemoryOps::new(1024_i64, clock).unwrap();
    Arc::new(MemoryCache { operations })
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

fn database_global_spend(
    case: &Case,
    cache: Arc<dyn CacheBackend>,
    deadline_seconds: f64,
) -> DatabaseGlobalSpend {
    let concrete = Arc::clone(&case.store);
    let rows: Arc<dyn ProxyBudgetRows> = concrete;
    DatabaseGlobalSpend {
        fetcher: global_spend(rows, cache, deadline_seconds),
    }
}

async fn cached_spend(cache: &dyn CacheBackend) -> Decimal {
    let cached = cache
        .async_get_cache(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .await
        .unwrap();
    let Some(CacheValue::Text(text)) = cached else {
        panic!("the spend cache holds the spend text");
    };
    Decimal::from_str(&text).unwrap()
}

#[tokio::test]
async fn global_spend_warms_auth_cache_with_seeded_total() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 12.5)"#,
    )
    .await;
    let cache = memory_cache();
    let store = database_global_spend(&case, Arc::clone(&cache), 5.0_f64);
    store.fetch_global_spend().await.unwrap();
    assert_eq!(cached_spend(cache.as_ref()).await, Decimal::new(125, 1));
    case.close().await;
}

#[tokio::test]
async fn global_spend_keeps_an_existing_cached_total() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 12.5)"#,
    )
    .await;
    let cache = memory_cache();
    cache
        .async_set_cache(
            GLOBAL_PROXY_SPEND_CACHE_KEY,
            CacheValue::Text("99.5".to_owned()),
            None,
        )
        .await
        .unwrap();
    let store = database_global_spend(&case, Arc::clone(&cache), 5.0_f64);
    store.fetch_global_spend().await.unwrap();
    assert_eq!(cached_spend(cache.as_ref()).await, Decimal::new(995, 1));
    case.close().await;
}

#[tokio::test]
async fn global_spend_without_a_proxy_row_warms_the_cache_with_null() {
    let case = Case::new().await;
    let cache = memory_cache();
    let store = database_global_spend(&case, Arc::clone(&cache), 5.0_f64);
    store.fetch_global_spend().await.unwrap();
    let stored = cache
        .async_get_cache(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .await
        .unwrap();
    assert!(matches!(stored, Some(CacheValue::Null)));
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
    let cache = memory_cache();
    let store = Arc::new(DatabaseGlobalSpend {
        fetcher: global_spend(rows_port, Arc::clone(&cache), 5.0_f64),
    });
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
    assert_eq!(cached_spend(cache.as_ref()).await, Decimal::new(125, 1));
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
    let cache = memory_cache();
    let fetcher = global_spend(rows_port, Arc::clone(&cache), 5.0_f64);
    let store = DatabaseGlobalSpend {
        fetcher: Arc::clone(&fetcher),
    };
    let warmup = store.fetch_global_spend();
    let authenticated =
        get_global_proxy_spend(Decimal::ONE, Some(fetcher.as_ref()), "admin", "token");
    let release = async {
        rows.wait_until_started().await;
        sleep(Duration::from_millis(20)).await;
        assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
        rows.release.add_permits(2);
    };
    let (warm, request, ()) = tokio::join!(warmup, authenticated, release);
    warm.unwrap();
    assert_eq!(request.unwrap(), Some(Decimal::new(125, 1)));
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
    assert_eq!(cached_spend(cache.as_ref()).await, Decimal::new(125, 1));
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
