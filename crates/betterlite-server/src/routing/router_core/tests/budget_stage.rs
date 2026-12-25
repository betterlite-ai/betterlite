use betterlite_logging::registry::phases::CallbackList;
use betterlite_router::router_core::candidates::CandidateSet;
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::routing_budget_state::spend_redis::set_local_spend;
use betterlite_router::routing_budgets::BudgetPosition;
use rstest::rstest;
use rust_decimal::Decimal;

use super::{config, prompt_inputs, spec_with_id};
use crate::routes::tests::state_for;
use crate::routing::router_core::RouterServices;
use crate::routing::routing_budgets::tests::observer::{list_callback, remaining};
use crate::routing::routing_budgets::tests::{installed_at, shutdown};

// a provider budget makes should_init_router_budget_limiter true, so Router.__init__ appends the check
const BUDGETS: &str = "model_list: []\nrouter_settings:\n  provider_budget_config:\n    openai: {budget_limit: 1, time_period: 1d}\n";

#[rstest]
#[case::appended("", BudgetPosition::AfterAffinity)]
#[case::listed_after_prompt_caching(
    "  optional_pre_call_checks: [prompt_caching, router_budget_limiting]\n",
    BudgetPosition::AfterAffinity
)]
#[case::listed_before_prompt_caching(
    "  optional_pre_call_checks: [router_budget_limiting, prompt_caching]\n",
    BudgetPosition::BeforePromptAffinity
)]
#[case::group_affinity_alone(
    "  model_group_affinity_config: {g: [deployment_affinity]}\n",
    BudgetPosition::BeforeAffinity
)]
#[case::global_affinity_first(
    "  optional_pre_call_checks: [deployment_affinity]\n  model_group_affinity_config: {g: [deployment_affinity]}\n",
    BudgetPosition::AfterAffinity
)]
#[tokio::test]
async fn budget_stage_takes_the_position_litellm_callbacks_give_it(
    #[case] extra: &str,
    #[case] position: BudgetPosition,
) {
    let source = format!("{BUDGETS}{extra}");
    let (state, tasks) = installed_at(&source).await;
    let loaded = config(&source);
    let services = RouterServices::from_config(&loaded, prompt_inputs())
        .unwrap()
        .with_routing_budgets(&state);
    assert_eq!(services.routing_budgets().unwrap().position, position);
    shutdown(&tasks).await;
}

#[tokio::test]
async fn budget_stage_drops_a_spent_provider_over_the_installed_runtime() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let installed = state.routing_budgets.current.load_full().unwrap();
    let cache = installed.runtime.increments.cache.as_ref();
    set_local_spend(cache, "provider_spend:openai:1d", Decimal::ONE).unwrap();
    let loaded = config(BUDGETS);
    let services = RouterServices::from_config(&loaded, prompt_inputs())
        .unwrap()
        .with_routing_budgets(&state);
    let pool = CandidateSet {
        deployments: vec![
            spec_with_id("openai/gpt-4o", "dep-1"),
            spec_with_id("azure/gpt-4o", "dep-2"),
        ],
    };
    let budgets = services.routing_budgets().unwrap();
    let kept = budgets.filter.filter(pool, &[]).await.unwrap();
    assert_eq!(kept.deployments, [spec_with_id("azure/gpt-4o", "dep-2")]);
    shutdown(&tasks).await;
}

#[test]
fn budget_stage_is_absent_without_an_installed_runtime() {
    let loaded = config(BUDGETS);
    let state = state_for(&loaded);
    let services = RouterServices::from_config(&loaded, prompt_inputs())
        .unwrap()
        .with_routing_budgets(&state);
    assert!(services.routing_budgets().is_none());
}

#[tokio::test]
async fn budget_stage_appears_once_the_slot_installs_after_assembly() {
    let (state, tasks) = installed_at(BUDGETS).await;
    let loaded = config(BUDGETS);
    let empty = state_for(&loaded);
    let services = RouterServices::from_config(&loaded, prompt_inputs())
        .unwrap()
        .with_routing_budgets(&empty);
    assert!(services.routing_budgets().is_none());
    empty
        .routing_budgets
        .current
        .store(state.routing_budgets.current.load_full());
    assert!(services.routing_budgets().is_some());
    shutdown(&tasks).await;
}

#[tokio::test]
async fn budget_stage_sets_the_provider_gauge_while_prometheus_is_listed() {
    let (state, tasks) = installed_at(BUDGETS).await;
    list_callback(&state, "PrometheusLogger", CallbackList::Success);
    let installed = state.routing_budgets.current.load_full().unwrap();
    let cache = installed.runtime.increments.cache.as_ref();
    set_local_spend(cache, "provider_spend:openai:1d", Decimal::new(25, 2)).unwrap();
    let loaded = config(BUDGETS);
    let services = RouterServices::from_config(&loaded, prompt_inputs())
        .unwrap()
        .with_routing_budgets(&state);
    let pool = CandidateSet {
        deployments: vec![spec_with_id("openai/gpt-4o", "dep-1")],
    };
    let budgets = services.routing_budgets().unwrap();
    let kept = budgets.filter.filter(pool, &[]).await.unwrap();
    assert_eq!(kept.deployments, [spec_with_id("openai/gpt-4o", "dep-1")]);
    assert_eq!(
        remaining(&state),
        [(vec!["openai".to_owned()], Decimal::new(75, 2))]
    );
    shutdown(&tasks).await;
}
