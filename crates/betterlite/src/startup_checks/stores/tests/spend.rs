use std::future::pending;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_cache::WriteOptions;
use betterlite_auth::auth_model_budgets::global_spend::{
    COORDINATOR_WAIT, GLOBAL_SPEND_LOG_PREFIX, ProxyBudgetRows,
};
use betterlite_auth::auth_model_budgets::rows::SpendReadError;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::coordinator::EventDrivenCacheCoordinator;
use betterlite_config::sections::auth_cache::Settings as AuthCacheSettings;
use betterlite_db::budget_reset_policy::cache_invalidation::GLOBAL_PROXY_SPEND_CACHE_KEY;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;
use serde_json::Number;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use crate::lifespan::auth_cache::GatewayAuthCache;
use crate::startup_checks::spend::GlobalSpendFetch as _;
use crate::startup_checks::stores::global_spend::DatabaseGlobalSpend;
use crate::startup_checks::stores::tests::support::Case;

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

fn gateway_cache() -> Arc<GatewayAuthCache> {
    Arc::new(GatewayAuthCache::build(&AuthCacheSettings::default()).unwrap())
}

fn global_spend(
    case: &Case,
    cache: Arc<GatewayAuthCache>,
    deadline_seconds: f64,
) -> DatabaseGlobalSpend {
    DatabaseGlobalSpend {
        database: case.handle(),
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
        deadline_seconds,
    }
}

async fn cached_spend(cache: &GatewayAuthCache) -> Decimal {
    let cached = cache
        .cache
        .async_get(GLOBAL_PROXY_SPEND_CACHE_KEY, true)
        .await;
    let Some(Json::Number(number)) = cached else {
        panic!("the auth cache holds the global spend");
    };
    Decimal::from_str(&number.to_string()).unwrap()
}

#[tokio::test]
async fn global_spend_warms_auth_cache_with_seeded_total() {
    let case = Case::new().await;
    case.execute(
        r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend") VALUES ('litellm-proxy-budget', 12.5)"#,
    )
    .await;
    let cache = gateway_cache();
    let store = global_spend(&case, Arc::clone(&cache), 5.0_f64);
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
    let cache = gateway_cache();
    let seeded = Json::Number(Number::from_str("99.5").unwrap());
    cache
        .cache
        .async_set(
            Some(GLOBAL_PROXY_SPEND_CACHE_KEY),
            &seeded,
            WriteOptions::default(),
        )
        .await
        .unwrap();
    let store = global_spend(&case, Arc::clone(&cache), 5.0_f64);
    store.fetch_global_spend().await.unwrap();
    assert_eq!(cached_spend(cache.as_ref()).await, Decimal::new(995, 1));
    case.close().await;
}

#[tokio::test]
async fn global_spend_without_a_proxy_row_warms_the_cache_with_null() {
    let case = Case::new().await;
    let cache = gateway_cache();
    let store = global_spend(&case, Arc::clone(&cache), 5.0_f64);
    store.fetch_global_spend().await.unwrap();
    let stored = cache
        .cache
        .in_memory_cache_for(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .get_cache(GLOBAL_PROXY_SPEND_CACHE_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(serde_json::to_string(&stored).unwrap(), "null");
    case.close().await;
}

#[tokio::test]
async fn global_spend_concurrent_misses_share_one_read() {
    let case = Case::new().await;
    let rows = Arc::new(GatedRows {
        spend: Some(Decimal::new(125, 1)),
        started: Semaphore::new(0),
        release: Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let cache = gateway_cache();
    let store = Arc::new(global_spend(&case, Arc::clone(&cache), 5.0_f64));
    let leader = store.fetch_rows(Arc::clone(&rows_port));
    let follower = async {
        rows.wait_until_started().await;
        rows.release.add_permits(1);
        store.fetch_rows(Arc::clone(&rows_port)).await
    };
    let (first, second) = tokio::join!(leader, follower);
    first.unwrap();
    second.unwrap();
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
    assert_eq!(cached_spend(cache.as_ref()).await, Decimal::new(125, 1));
    case.close().await;
}

#[tokio::test]
async fn global_spend_stalled_lookup_fails_at_the_deadline() {
    let case = Case::new().await;
    let rows = Arc::new(StalledRows {
        calls: AtomicUsize::new(0),
    });
    let concrete = Arc::clone(&rows);
    let rows_port: Arc<dyn ProxyBudgetRows> = concrete;
    let cache = gateway_cache();
    let store = global_spend(&case, cache, 0.05_f64);
    let error = store.fetch_rows(rows_port).await.unwrap_err();
    assert!(
        error.message.contains("loading the value"),
        "{}",
        error.message
    );
    assert!(store.tracker.stalled_within(60.0_f64));
    assert_eq!(rows.calls.load(Ordering::SeqCst), 1_usize);
    store.tasks.close();
    store.tasks.wait().await;
    case.close().await;
}
