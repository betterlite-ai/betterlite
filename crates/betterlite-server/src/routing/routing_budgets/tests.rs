#![cfg(test)]

use std::collections::BTreeMap;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_router::routing_budget_state::event::{CallType, SuccessEvent};
use betterlite_router::routing_budget_state::spend_redis::{SpendRead, SpendRedis as _};
use rust_decimal::Decimal;
use tokio::task::yield_now;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::filter;
use crate::routes::tests::{empty_config, state_for};
use crate::state::audit_sink::Slot;

#[tokio::test(start_paused = true)]
async fn routing_budgets_shutdown() {
    let mut config = empty_config();
    let off = state_for(&config);
    let tasks = TaskTracker::new();
    Slot::install(&off, &tasks).await;
    assert!(off.routing_budgets.get().unwrap().is_none());
    config.sections.routing_budgets.enabled = true;
    let state = state_for(&config);
    Slot::install(&state, &tasks).await;
    let runtime = state.routing_budgets.get().unwrap().as_ref().unwrap();
    yield_now().await;
    assert!(!runtime.flushes.is_closed());
    assert!(runtime.increments.cache.redis.is_none());
    tasks.close();
    timeout(Duration::from_secs(1), tasks.wait()).await.unwrap();
    assert!(runtime.flushes.is_closed());
}

#[tokio::test]
async fn routing_budgets_spend() {
    let fixture = RedisFixture::start().await.unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::from([("REDIS_URL".to_owned(), fixture.as_ref().to_owned())]),
    }
    .load("router_settings:\n  redis_url: os.environ/REDIS_URL\n  provider_budget_config:\n    openai: {budget_limit: 1, time_period: 1d}")
    .unwrap();
    let state = state_for(&config);
    let tasks = TaskTracker::new();
    Slot::install(&state, &tasks).await;
    let runtime = state.routing_budgets.get().unwrap().as_ref().unwrap();
    runtime.cancel_sync_task();
    let redis = runtime.increments.cache.redis.as_ref().unwrap();
    let key = "provider_spend:openai:1d".to_owned();
    let keys = [key.clone()];
    let policy = filter(&state, None).unwrap();
    let expected = |amount| SpendRead::Values(BTreeMap::from([(key.clone(), Some(amount))]));
    assert_eq!(
        policy.cache.read_spends(&keys).await,
        expected(Decimal::ZERO)
    );
    let event = SuccessEvent {
        call_type: CallType::Absent,
        response_cost: Decimal::ONE,
        model_id: None,
        custom_llm_provider: Some("openai"),
        tags: &[],
    };
    runtime.log_success(&event).await.unwrap();
    assert_eq!(
        policy.cache.read_spends(&keys).await,
        expected(Decimal::ONE)
    );
    tasks.close();
    tasks.wait().await;
    assert_eq!(redis.read_spends(&keys).await, expected(Decimal::ONE));
    runtime.increments.cache.memory.lock().unwrap().delete(&key);
    assert_eq!(
        policy.cache.read_spends(&keys).await,
        expected(Decimal::ONE)
    );
}
