use std::sync::Arc;

use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_redis_fixture::server::RedisFixture;
use chrono::{DateTime, Utc};
use rstest::rstest;
use rust_decimal::Decimal;

use super::{BUDGETS, event, installed_at, payload, redis_state, shutdown};
use crate::routes::tests::{empty_config, state_for};
use crate::routing::routing_budgets::logger::BudgetLogger;
use crate::routing::routing_budgets::provider_reads;
use crate::state::ServerState;

const PROVIDER_KEY: &str = "provider_spend:openai:1d";
// 2024-01-01T00:00:00Z, the moment the route stamps its reset times from
const NOW_SECONDS: i64 = 1_704_067_200;

async fn log_success(state: &ServerState) {
    let installed = state.routing_budgets.get().unwrap().as_ref().unwrap();
    let logger = BudgetLogger {
        runtime: Arc::clone(&installed.runtime),
    };
    logger
        .async_log_success_event(event(payload()))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_logged_success_reads_back_as_provider_spend() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let reads = provider_reads(&state).unwrap();
    assert_eq!(
        reads.current_provider_spend("openai").await.unwrap(),
        Some(Decimal::ZERO)
    );
    log_success(&state).await;
    assert_eq!(
        reads.current_provider_spend("openai").await.unwrap(),
        Some(Decimal::TWO)
    );
    shutdown(&tasks).await;
}

#[tokio::test]
async fn an_unconfigured_provider_reads_none() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let reads = provider_reads(&state).unwrap();
    let now = DateTime::<Utc>::from_timestamp(NOW_SECONDS, 0).unwrap();
    assert_eq!(
        reads.current_provider_spend("anthropic").await.unwrap(),
        None
    );
    assert_eq!(
        reads
            .provider_budget_reset_at("anthropic", now)
            .await
            .unwrap(),
        None
    );
    shutdown(&tasks).await;
}

#[tokio::test]
async fn the_reset_time_is_the_window_ttl_from_now() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let reads = provider_reads(&state).unwrap();
    let now = DateTime::<Utc>::from_timestamp(NOW_SECONDS, 0).unwrap();
    // install opened the one-day window at the fixed clock, so the whole day is left
    assert_eq!(
        reads
            .provider_budget_reset_at("openai", now)
            .await
            .unwrap()
            .as_deref(),
        Some("2024-01-02T00:00:00+00:00")
    );
    shutdown(&tasks).await;
}

#[rstest]
#[case::expired(-1.0_f64, None)]
#[case::half_second(0.5_f64, Some("2024-01-01T00:00:00.500000+00:00"))]
#[tokio::test]
async fn the_reset_time_counts_what_is_left_of_the_window(
    #[case] ttl: f64,
    #[case] expected: Option<&str>,
) {
    let (state, tasks) = installed_at(BUDGETS).await;
    let installed = state.routing_budgets.get().unwrap().as_ref().unwrap();
    let memory = &installed.runtime.increments.cache.memory;
    memory.lock().unwrap().delete(PROVIDER_KEY);
    memory
        .lock()
        .unwrap()
        .set(PROVIDER_KEY, CacheValue::Integer(0), Some(ttl))
        .unwrap();
    let reads = provider_reads(&state).unwrap();
    let now = DateTime::<Utc>::from_timestamp(NOW_SECONDS, 0).unwrap();
    assert_eq!(
        reads
            .provider_budget_reset_at("openai", now)
            .await
            .unwrap()
            .as_deref(),
        expected
    );
    shutdown(&tasks).await;
}

#[tokio::test]
async fn no_runtime_serves_no_reads() {
    let state = state_for(&empty_config());
    assert!(provider_reads(&state).is_none());
    let (unbudgeted, tasks) = installed_at("").await;
    assert!(unbudgeted.routing_budgets.get().unwrap().is_none());
    assert!(provider_reads(&unbudgeted).is_none());
    shutdown(&tasks).await;
}

#[tokio::test]
async fn redis_answers_the_reads_when_it_is_set() {
    let fixture = RedisFixture::start().await.unwrap();
    let (state, tasks) = redis_state(
        &fixture,
        "router_settings:\n  redis_url: os.environ/REDIS_URL\n  provider_budget_config:\n    openai: {budget_limit: 10, time_period: 1d}",
    )
    .await;
    let reads = provider_reads(&state).unwrap();
    log_success(&state).await;
    // the increment still waits in the queue, so Redis holds the zero install wrote
    assert_eq!(
        reads.current_provider_spend("openai").await.unwrap(),
        Some(Decimal::ZERO)
    );
    let now = DateTime::<Utc>::from_timestamp(NOW_SECONDS, 0).unwrap();
    let reset = reads
        .provider_budget_reset_at("openai", now)
        .await
        .unwrap()
        .unwrap();
    assert!(["2024-01-01T23:59:59+00:00", "2024-01-02T00:00:00+00:00"].contains(&reset.as_str()));
    shutdown(&tasks).await;
    assert_eq!(
        reads.current_provider_spend("openai").await.unwrap(),
        Some(Decimal::TWO)
    );
}
