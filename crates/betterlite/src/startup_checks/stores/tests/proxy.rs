use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, PortError};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_BUDGET_NAME;
use rust_decimal::Decimal;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::task::TaskTracker;

use crate::startup_checks::presence::DatabasePresence;
use crate::startup_checks::proxy_budget::{ProxyBudget, ProxyBudgetStore, seed_proxy_budget};
use crate::startup_checks::stores::proxy_budget::DatabaseProxyBudget;
use crate::startup_checks::stores::tests::support::{
    Case, FixedReset, fixed_reset, query_bool, query_decimal, query_i64, query_text,
};

const COUNT_PROXY_SQL: &str =
    r#"SELECT COUNT(*) FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_MAX_TEXT_SQL: &str = r#"SELECT "max_budget"::text FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;

async fn assert_proxy_budget_amount(case: &Case, amount: Decimal) {
    assert_eq!(
        query_decimal(&case.store, PROXY_MAX_TEXT_SQL).await,
        Some(amount)
    );
}
const PROXY_SPEND_TEXT_SQL: &str =
    r#"SELECT "spend"::text FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_DURATION_SQL: &str =
    r#"SELECT "budget_duration" FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_RESET_COMPUTED_SQL: &str = r#"SELECT "budget_reset_at" = '2030-01-02T03:04:05'::timestamp FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_RESET_PRESERVED_SQL: &str = r#"SELECT "budget_reset_at" = '2030-01-01T00:00:00'::timestamp FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const PROXY_RESET_LATER_SQL: &str = r#"SELECT "budget_reset_at" = '2031-01-01T00:00:00'::timestamp FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget'"#;
const SET_PROXY_SPEND_RESET_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "spend" = 3.5, "budget_reset_at" = '2030-01-01T00:00:00'::timestamp WHERE "user_id" = 'litellm-proxy-budget'"#;
const SET_PROXY_RESET_LATER_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "budget_reset_at" = '2031-01-01T00:00:00'::timestamp, "spend" = 3.0 WHERE "user_id" = 'litellm-proxy-budget'"#;
const SEED_PROXY_ROW_SQL: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend", "max_budget", "budget_duration") VALUES ('litellm-proxy-budget', 4.5, 20, '30d')"#;
const SEED_SCHEDULED_PROXY_ROW_SQL: &str = r#"INSERT INTO "LiteLLM_UserTable" ("user_id", "spend", "max_budget", "budget_duration", "budget_reset_at") VALUES ('litellm-proxy-budget', 2.5, 25, '30d', '2031-01-01T00:00:00'::timestamp)"#;

fn proxy_reset() -> Arc<dyn BudgetResetCalculator> {
    Arc::new(FixedReset {
        reset: fixed_reset(),
    })
}

async fn run_proxy_seed(
    store: &Arc<DatabaseProxyBudget>,
    reset: &Arc<dyn BudgetResetCalculator>,
    max_budget: Decimal,
) {
    let tasks = TaskTracker::new();
    let budget = ProxyBudget {
        max_budget,
        budget_duration: Some("30d"),
        database: DatabasePresence::Present,
    };
    let concrete = Arc::clone(store);
    let task_store: Arc<dyn ProxyBudgetStore> = concrete;
    let task_reset: Arc<dyn BudgetResetCalculator> = Arc::clone(reset);
    seed_proxy_budget(&budget, task_store, task_reset, &tasks).unwrap();
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn proxy_budget_fresh_insert_sets_the_computed_reset_and_amount() {
    let case = Case::new().await;
    let store = DatabaseProxyBudget {
        database: case.handle(),
        reset: proxy_reset(),
        deadline_seconds: 5.0_f64,
    };
    store
        .upsert_proxy_budget(LITELLM_PROXY_BUDGET_NAME, Decimal::new(50, 0), "30d")
        .await
        .unwrap();
    assert_eq!(query_i64(&case.store, COUNT_PROXY_SQL).await, 1_i64);
    assert_eq!(
        query_decimal(&case.store, PROXY_MAX_TEXT_SQL).await,
        Some(Decimal::new(50, 0))
    );
    assert_eq!(
        query_decimal(&case.store, PROXY_SPEND_TEXT_SQL).await,
        Some(Decimal::ZERO)
    );
    assert_eq!(
        query_text(&case.store, PROXY_DURATION_SQL).await.as_deref(),
        Some("30d")
    );
    assert!(query_bool(&case.store, PROXY_RESET_COMPUTED_SQL).await);
    case.close().await;
}

#[tokio::test]
async fn proxy_budget_seeded_twice_leaves_one_row() {
    let case = Case::new().await;
    let reset = proxy_reset();
    let store = Arc::new(DatabaseProxyBudget {
        database: case.handle(),
        reset: Arc::clone(&reset),
        deadline_seconds: 5.0_f64,
    });
    run_proxy_seed(&store, &reset, Decimal::new(50, 0)).await;
    case.execute(SET_PROXY_SPEND_RESET_SQL).await;
    run_proxy_seed(&store, &reset, Decimal::new(75, 0)).await;
    assert_eq!(query_i64(&case.store, COUNT_PROXY_SQL).await, 1_i64);
    assert_eq!(
        query_decimal(&case.store, PROXY_MAX_TEXT_SQL).await,
        Some(Decimal::new(75, 0))
    );
    assert_eq!(
        query_decimal(&case.store, PROXY_SPEND_TEXT_SQL).await,
        Some(Decimal::new(35, 1))
    );
    assert_eq!(
        query_text(&case.store, PROXY_DURATION_SQL).await.as_deref(),
        Some("30d")
    );
    assert!(query_bool(&case.store, PROXY_RESET_PRESERVED_SQL).await);
    case.close().await;
}

#[tokio::test]
async fn proxy_budget_invalid_duration_writes_nothing() {
    let case = Case::new().await;
    let store = DatabaseProxyBudget {
        database: case.handle(),
        reset: proxy_reset(),
        deadline_seconds: 5.0_f64,
    };
    let fresh_error = store
        .upsert_proxy_budget(LITELLM_PROXY_BUDGET_NAME, Decimal::new(50, 0), "2mo")
        .await
        .unwrap_err();
    assert_eq!(fresh_error.message, "invalid budget duration");
    assert_eq!(query_i64(&case.store, COUNT_PROXY_SQL).await, 0_i64);
    case.execute(SEED_SCHEDULED_PROXY_ROW_SQL).await;
    let existing_error = store
        .upsert_proxy_budget(LITELLM_PROXY_BUDGET_NAME, Decimal::new(90, 0), "2mo")
        .await
        .unwrap_err();
    assert_eq!(existing_error.message, "invalid budget duration");
    assert_proxy_budget_amount(&case, Decimal::new(25, 0)).await;
    assert!(query_bool(&case.store, PROXY_RESET_LATER_SQL).await);
    case.close().await;
}

#[tokio::test]
async fn null_budget_reset_at_is_backfilled() {
    let case = Case::new().await;
    case.execute(SEED_PROXY_ROW_SQL).await;
    let store = DatabaseProxyBudget {
        database: case.handle(),
        reset: proxy_reset(),
        deadline_seconds: 5.0_f64,
    };
    store
        .backfill_null_budget_reset(LITELLM_PROXY_BUDGET_NAME, fixed_reset())
        .await
        .unwrap();
    assert!(query_bool(&case.store, PROXY_RESET_COMPUTED_SQL).await);
    assert_eq!(
        query_decimal(&case.store, PROXY_SPEND_TEXT_SQL).await,
        Some(Decimal::ZERO)
    );
    case.execute(SET_PROXY_RESET_LATER_SQL).await;
    store
        .backfill_null_budget_reset(LITELLM_PROXY_BUDGET_NAME, fixed_reset())
        .await
        .unwrap();
    assert!(query_bool(&case.store, PROXY_RESET_LATER_SQL).await);
    assert_eq!(
        query_decimal(&case.store, PROXY_SPEND_TEXT_SQL).await,
        Some(Decimal::new(30, 1))
    );
    case.close().await;
}

#[tokio::test]
async fn proxy_budget_deadline_bounds_an_exhausted_pool() {
    let case = Case::new().await;
    let store = DatabaseProxyBudget {
        database: case.handle(),
        reset: proxy_reset(),
        deadline_seconds: 0.05_f64,
    };
    let held = {
        let pool = case.store.pool.as_ref().unwrap();
        let first = pool.get().await.unwrap();
        let second = pool.get().await.unwrap();
        (first, second)
    };
    let upsert_error = store
        .upsert_proxy_budget(LITELLM_PROXY_BUDGET_NAME, Decimal::new(50, 0), "30d")
        .await
        .unwrap_err();
    assert!(
        upsert_error
            .message
            .contains("proxy budget upsert did not finish within 0.05s"),
        "{}",
        upsert_error.message
    );
    let backfill_error = store
        .backfill_null_budget_reset(LITELLM_PROXY_BUDGET_NAME, fixed_reset())
        .await
        .unwrap_err();
    assert!(
        backfill_error
            .message
            .contains("proxy budget reset backfill did not finish within 0.05s"),
        "{}",
        backfill_error.message
    );
    drop(held);
    case.close().await;
}

async fn assert_unrepresentable_deadline<Request>(request: Request, operation: &str)
where
    Request: Future<Output = Result<(), PortError>>,
{
    let error = timeout(Duration::from_secs(1), request)
        .await
        .expect("an unrepresentable deadline does not wait on the exhausted pool")
        .unwrap_err();
    let prefix = format!("{operation} has an unrepresentable deadline");
    assert!(error.message.contains(prefix.as_str()), "{}", error.message);
}

#[tokio::test]
async fn proxy_budget_rejects_an_unrepresentable_deadline() {
    let case = Case::new().await;
    let store = DatabaseProxyBudget {
        database: case.handle(),
        reset: proxy_reset(),
        deadline_seconds: 1.0e30_f64,
    };
    let held = {
        let pool = case.store.pool.as_ref().unwrap();
        (pool.get().await.unwrap(), pool.get().await.unwrap())
    };
    assert_unrepresentable_deadline(
        store.upsert_proxy_budget(LITELLM_PROXY_BUDGET_NAME, Decimal::new(50, 0), "30d"),
        "proxy budget upsert",
    )
    .await;
    assert_unrepresentable_deadline(
        store.backfill_null_budget_reset(LITELLM_PROXY_BUDGET_NAME, fixed_reset()),
        "proxy budget reset backfill",
    )
    .await;
    drop(held);
    case.close().await;
}

#[tokio::test]
async fn proxy_budget_deadline_rolls_back_a_row_locked_write() {
    let case = Case::new().await;
    case.execute(SEED_SCHEDULED_PROXY_ROW_SQL).await;
    let holder = case.store.session().await.unwrap();
    holder.batch_execute("BEGIN").await.unwrap();
    holder
        .batch_execute(
            r#"SELECT 1 FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget' FOR UPDATE"#,
        )
        .await
        .unwrap();
    let store = DatabaseProxyBudget {
        database: case.handle(),
        reset: proxy_reset(),
        deadline_seconds: 0.05_f64,
    };
    let error = timeout(
        Duration::from_secs(1),
        store.upsert_proxy_budget(LITELLM_PROXY_BUDGET_NAME, Decimal::new(90, 0), "30d"),
    )
    .await
    .expect("the row-locked write stops at the deadline")
    .unwrap_err();
    assert!(
        error.message.contains("proxy budget upsert") || error.message == "db error",
        "{}",
        error.message
    );
    sleep(Duration::from_millis(100)).await;
    holder.batch_execute("ROLLBACK").await.unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(
        query_decimal(&case.store, PROXY_MAX_TEXT_SQL).await,
        Some(Decimal::new(25, 0))
    );
    drop(holder);
    case.close().await;
}

#[tokio::test]
async fn proxy_budget_keeps_a_shorter_configured_lock_timeout() {
    let case = Case::new().await;
    case.execute(SEED_SCHEDULED_PROXY_ROW_SQL).await;
    let proxy_store = case.separate_store(1);
    proxy_store
        .session()
        .await
        .unwrap()
        .batch_execute("SET lock_timeout = '10ms'")
        .await
        .unwrap();
    let holder = case.store.session().await.unwrap();
    holder.batch_execute("BEGIN").await.unwrap();
    holder
        .query_one(
            r#"SELECT "user_id" FROM "LiteLLM_UserTable" WHERE "user_id" = 'litellm-proxy-budget' FOR UPDATE"#,
            &[],
        )
        .await
        .unwrap();
    let mut database = case.handle();
    database.store = Arc::clone(&proxy_store);
    let store = DatabaseProxyBudget {
        database,
        reset: proxy_reset(),
        deadline_seconds: 2.0_f64,
    };
    let started = Instant::now();
    let error = store
        .upsert_proxy_budget(LITELLM_PROXY_BUDGET_NAME, Decimal::new(90, 0), "30d")
        .await
        .unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(error.message, "db error");
    holder.batch_execute("ROLLBACK").await.unwrap();
    assert_proxy_budget_amount(&case, Decimal::new(25, 0)).await;
    proxy_store.pool.as_ref().unwrap().close();
    drop(holder);
    case.close().await;
}
