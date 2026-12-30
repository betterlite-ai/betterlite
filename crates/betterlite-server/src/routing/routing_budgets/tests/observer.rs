use std::sync::Arc;

use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_prometheus::collector_factory::collector::MetricValue;
use betterlite_router::routing_budgets::BudgetObserver as _;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::routes::tests::{empty_config, state_for};
use crate::routing::routing_budgets::observer::ProviderBudgetGauge;
use crate::state::ServerState;

const PROVIDER_REMAINING: &str = "litellm_provider_remaining_budget_metric";

// one entry in a litellm callback list, under the class name or the string name the lookup matches
pub(crate) fn list_callback(state: &ServerState, class_name: &str, list: CallbackList) {
    let identity = CallbackIdentity {
        class_name: class_name.to_owned(),
        attributes: IndexMap::new(),
    };
    let registration =
        state
            .shared
            .callbacks
            .write()
            .unwrap()
            .register(identity, CallbackSink::Tracing, list);
    assert_eq!(registration, Registration::Registered);
}

// the provider remaining budget series with their labels, in the order they were first set
pub(crate) fn remaining(state: &ServerState) -> Vec<(Vec<String>, Decimal)> {
    let Some(metric) = state.shared.prometheus_registry.get(PROVIDER_REMAINING) else {
        return Vec::new();
    };
    metric
        .series_in_use_order()
        .into_iter()
        .filter_map(|(labels, sample)| match sample.total {
            MetricValue::Finite(amount) => Some((labels, amount)),
            MetricValue::PositiveInfinity
            | MetricValue::NegativeInfinity
            | MetricValue::NotANumber => None,
        })
        .collect()
}

#[rstest]
#[case::success_list("PrometheusLogger", CallbackList::Success, true)]
#[case::global_list("PrometheusLogger", CallbackList::Callbacks, true)]
#[case::string_name("prometheus", CallbackList::Success, true)]
#[case::failure_list_only("PrometheusLogger", CallbackList::Failure, false)]
#[case::another_logger("DataDogLogger", CallbackList::Success, false)]
#[test]
fn the_gauge_is_set_only_while_prometheus_is_a_success_callback(
    #[case] class_name: &str,
    #[case] list: CallbackList,
    #[case] set: bool,
) {
    let state = state_for(&empty_config());
    list_callback(&state, class_name, list);
    let gauge = ProviderBudgetGauge {
        state: Arc::downgrade(&state),
    };
    gauge.provider_budget("openai", Decimal::new(30, 0), Decimal::new(100, 0));
    let expected = if set {
        vec![(vec!["openai".to_owned()], Decimal::new(70, 0))]
    } else {
        Vec::new()
    };
    assert_eq!(remaining(&state), expected);
}

#[test]
fn the_gauge_reads_the_registry_on_every_call() {
    let state = state_for(&empty_config());
    let gauge = ProviderBudgetGauge {
        state: Arc::downgrade(&state),
    };
    gauge.provider_budget("openai", Decimal::new(10, 0), Decimal::new(100, 0));
    assert!(remaining(&state).is_empty());
    list_callback(&state, "PrometheusLogger", CallbackList::Success);
    gauge.provider_budget("openai", Decimal::new(40, 0), Decimal::new(100, 0));
    assert_eq!(
        remaining(&state),
        [(vec!["openai".to_owned()], Decimal::new(60, 0))]
    );
}
