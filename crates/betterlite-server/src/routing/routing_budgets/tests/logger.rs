use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_router::routing_budget_state::spend_redis::{SpendRead, SpendRedis as _};
use rstest::rstest;
use rust_decimal::Decimal;

use super::{BUDGETS, event, installed_at, payload, shutdown};
use crate::routing::routing_budgets::logger::{BudgetLogger, CALLBACK_NAME};
use crate::state::ServerState;

const PROVIDER_KEY: &str = "provider_spend:openai:1d";
const DEPLOYMENT_KEY: &str = "deployment_spend:dep-1:1d";
const TAG_KEY: &str = "tag_spend:team:1d";

fn logger(state: &ServerState) -> BudgetLogger {
    let installed = state.routing_budgets.get().unwrap().as_ref().unwrap();
    BudgetLogger {
        runtime: Arc::clone(&installed.runtime),
    }
}

async fn spends(logger: &BudgetLogger, keys: &[&str]) -> SpendRead {
    let owned: Vec<String> = keys.iter().map(|key| (*key).to_owned()).collect();
    logger.runtime.increments.cache.read_spends(&owned).await
}

#[tokio::test]
async fn a_success_spends_the_provider_deployment_and_tag_windows() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let budget = logger(&state);
    assert_eq!(budget.callback_name(), CALLBACK_NAME);
    budget
        .async_log_success_event(event(payload()))
        .await
        .unwrap();
    let expected = BTreeMap::from([
        (PROVIDER_KEY.to_owned(), Some(Decimal::TWO)),
        (DEPLOYMENT_KEY.to_owned(), Some(Decimal::TWO)),
        (TAG_KEY.to_owned(), Some(Decimal::TWO)),
    ]);
    assert_eq!(
        spends(&budget, &[PROVIDER_KEY, DEPLOYMENT_KEY, TAG_KEY]).await,
        SpendRead::Values(expected)
    );
    shutdown(&tasks).await;
}

#[rstest]
#[case::responses_websocket("_aresponses_websocket")]
#[case::realtime("_arealtime")]
#[tokio::test]
async fn the_websocket_wrappers_spend_nothing(#[case] call_type: &str) {
    let (state, tasks) = installed_at(BUDGETS).await;
    let budget = logger(&state);
    let mut wrapper = payload();
    wrapper.call_type = call_type.to_owned();
    budget
        .async_log_success_event(event(wrapper))
        .await
        .unwrap();
    // install opened the provider window at zero; the deployment and tag windows open on a first spend
    let expected = BTreeMap::from([(PROVIDER_KEY.to_owned(), Some(Decimal::ZERO))]);
    assert_eq!(
        spends(&budget, &[PROVIDER_KEY, DEPLOYMENT_KEY, TAG_KEY]).await,
        SpendRead::Values(expected)
    );
    shutdown(&tasks).await;
}

#[tokio::test]
async fn a_provider_without_a_budget_opens_no_window() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let budget = logger(&state);
    let mut other = payload();
    other.custom_llm_provider = Some("anthropic".to_owned());
    other.model_id = None;
    other.request_tags = Vec::new();
    budget.async_log_success_event(event(other)).await.unwrap();
    let keys = [
        "provider_spend:anthropic:None",
        "provider_spend:anthropic:1d",
        PROVIDER_KEY,
        DEPLOYMENT_KEY,
    ];
    let expected = BTreeMap::from([(PROVIDER_KEY.to_owned(), Some(Decimal::ZERO))]);
    assert_eq!(spends(&budget, &keys).await, SpendRead::Values(expected));
    shutdown(&tasks).await;
}

#[tokio::test]
async fn a_failed_spend_names_the_callback() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let budget = logger(&state);
    // a value that is no spend makes the provider increment fail, as a corrupt window would
    budget
        .runtime
        .increments
        .cache
        .memory
        .lock()
        .unwrap()
        .set(PROVIDER_KEY, CacheValue::Boolean(true), None)
        .unwrap();
    let error = budget
        .async_log_success_event(event(payload()))
        .await
        .unwrap_err();
    let LoggerError::Delivery { callback, message } = error;
    assert_eq!(callback, CALLBACK_NAME);
    assert_eq!(
        message,
        "the budget spend increment for provider_spend:openai:1d failed"
    );
    shutdown(&tasks).await;
}
