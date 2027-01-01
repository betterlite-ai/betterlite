use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_error::error::details::RateLimitDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_error::rate_limit::RateLimitCategory;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prometheus::collector_factory::collector::MetricValue;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_router::cooldown_policy::event::{CooldownEvent, notify};
use betterlite_router::fallback_observations::observer::{
    FallbackEvent, FallbackOutcome, log_fallback_event,
};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tracing::Level;

use crate::api::anthropic_messages_routes::tests::support::config;
use crate::app::callbacks::prometheus_hook::router_events::{attach, register_fallback_observer};
use crate::app::inference::chat_stream::tests::{booted, config as model_config};
use crate::app::start;
use crate::routes::tests::state_for;
use crate::routing::fallback_observations::FallbackObservations;
use crate::shared_ports::tests::support::capture_async_logs;
use crate::state::ServerState;

const PROMETHEUS_CALLBACKS: &str = "litellm_settings:\n  callbacks: [prometheus]\n";
const DEPLOYMENT_STATE: &str = "litellm_deployment_state";
const COOLED_DOWN: &str = "litellm_deployment_cooled_down";
const SUCCESSFUL_FALLBACKS: &str = "litellm_deployment_successful_fallbacks";
const FAILED_FALLBACKS: &str = "litellm_deployment_failed_fallbacks";

fn observations() -> FallbackObservations {
    FallbackObservations {
        redactor: Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()),
        observers: Vec::new(),
    }
}

fn totals(state: &ServerState, metric: &str) -> Vec<MetricValue> {
    let Some(collector) = state.shared.prometheus_registry.get(metric) else {
        return Vec::new();
    };
    collector
        .series_in_use_order()
        .into_iter()
        .map(|(_labels, sample)| sample.total)
        .collect()
}

fn first_label(state: &ServerState, metric: &str, name: &str) -> String {
    let collector = state.shared.prometheus_registry.get(metric).unwrap();
    let position = collector
        .description
        .label_names
        .iter()
        .position(|label| label == name)
        .unwrap();
    let series = collector.series_in_use_order();
    let (values, _sample) = series.first().unwrap();
    values[position].clone()
}

fn provider_rate_limit() -> ErrorClass {
    ErrorClass::RateLimit(Box::new(RateLimitDetails {
        context: ErrorContext {
            message: "slow down".to_owned(),
            model: Some("gpt-prometheus-upstream".to_owned()),
            provider: Some("openai".to_owned()),
            max_retries: None,
            num_retries: None,
            body_type: None,
            body_param: None,
            body_code: None,
        },
        category: RateLimitCategory::VendorRateLimit,
        dimension: None,
        headers: BTreeMap::new(),
    }))
}

#[rstest]
#[case::callbacks("litellm_settings:\n  callbacks: [prometheus]\n", 1)]
#[case::success_callback("litellm_settings:\n  success_callback: [prometheus]\n", 1)]
#[case::failure_callback_only("litellm_settings:\n  failure_callback: [prometheus]\n", 0)]
#[case::not_listed("litellm_settings:\n  callbacks: [pagerduty]\n", 0)]
#[tokio::test]
async fn a_listed_logger_watches_the_router_cooldowns_once(
    #[case] source: &str,
    #[case] attached: usize,
) {
    let state = state_for(&config(source));
    let runtime = state.token_limits.as_ref().unwrap();
    let count = || {
        runtime
            .cooldowns
            .observers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    };
    let before = count();
    attach(&state);
    attach(&state);
    assert_eq!(before.checked_add(attached), Some(count()));
}

// the fallback events reach the one shared hooks from any callback list, once
#[rstest]
#[case::callbacks("litellm_settings:\n  callbacks: [prometheus]\n", 1)]
#[case::success_callback("litellm_settings:\n  success_callback: [prometheus]\n", 1)]
#[case::failure_callback("litellm_settings:\n  failure_callback: [prometheus]\n", 1)]
#[case::every_list(
    "litellm_settings:\n  callbacks: [prometheus]\n  success_callback: [prometheus]\n  failure_callback: [prometheus]\n",
    1
)]
#[case::not_listed("litellm_settings:\n  callbacks: [pagerduty]\n", 0)]
#[tokio::test]
async fn a_listed_logger_observes_the_router_fallbacks_once(
    #[case] source: &str,
    #[case] registered: usize,
) {
    let state = state_for(&config(source));
    let mut observations = observations();
    register_fallback_observer(&state, &mut observations);
    register_fallback_observer(&state, &mut observations);
    assert_eq!(observations.observers.len(), registered);
}

// startup attaches the logger to the runtime's cooldown service, so no test call stands in for that registration
#[tokio::test]
async fn a_cooldown_sets_the_complete_outage_state_and_counts_one_cooldown() {
    let (_app, state) = booted(&model_config("127.0.0.1:9", PROMETHEUS_CALLBACKS)).await;
    start(&state).await.unwrap();
    let observers = state
        .token_limits
        .as_ref()
        .unwrap()
        .cooldowns
        .observers
        .read()
        .unwrap()
        .clone();
    let event = CooldownEvent {
        model_name: "prometheus-chat",
        model_id: "deployment-1",
        api_base: "",
        provider: "openai",
        exception_status: "429",
    };
    notify(&observers, &event);
    assert_eq!(
        totals(&state, DEPLOYMENT_STATE),
        [MetricValue::Finite(Decimal::TWO)]
    );
    assert_eq!(
        totals(&state, COOLED_DOWN),
        [MetricValue::Finite(Decimal::ONE)]
    );
    let cooled = |name: &str| first_label(&state, COOLED_DOWN, name);
    let outage = |name: &str| first_label(&state, DEPLOYMENT_STATE, name);
    assert_eq!(cooled("exception_status"), "429");
    assert_eq!(cooled("litellm_model_name"), "prometheus-chat");
    assert_eq!(outage("litellm_model_name"), "prometheus-chat");
    assert_eq!(cooled("model_id"), "deployment-1");
    assert_eq!(outage("model_id"), "deployment-1");
    assert_eq!(cooled("api_base"), "");
    assert_eq!(outage("api_base"), "");
    assert_eq!(cooled("api_provider"), "openai");
    assert_eq!(outage("api_provider"), "openai");
}

#[rstest]
#[case::success(FallbackOutcome::Success, SUCCESSFUL_FALLBACKS, FAILED_FALLBACKS)]
#[case::failure(FallbackOutcome::Failure, FAILED_FALLBACKS, SUCCESSFUL_FALLBACKS)]
#[tokio::test]
async fn a_fallback_outcome_reaches_its_own_counter(
    #[case] outcome: FallbackOutcome,
    #[case] counted: &str,
    #[case] untouched: &str,
) {
    let state = state_for(&config(PROMETHEUS_CALLBACKS));
    let mut observations = observations();
    register_fallback_observer(&state, &mut observations);
    let request = JsonObject::from([("model".to_owned(), Json::Text("gpt-fallback".to_owned()))]);
    let exception = provider_rate_limit();
    let event = FallbackEvent {
        original_model_group: "prometheus-chat",
        request: &request,
        exception: &exception,
    };
    log_fallback_event(&observations.observers, outcome, event).await;
    assert_eq!(totals(&state, counted), [MetricValue::Finite(Decimal::ONE)]);
    assert!(totals(&state, untouched).is_empty());
    let label = |name: &str| first_label(&state, counted, name);
    assert_eq!(label("fallback_model"), "gpt-fallback");
    assert_eq!(label("exception_status"), "429");
    assert_eq!(label("exception_class"), "Openai.RateLimitError");
}

// a metadata field of the wrong type fails the Prometheus record, and the walk logs it as LiteLLM's loop does
#[rstest]
#[case::success(
    FallbackOutcome::Success,
    SUCCESSFUL_FALLBACKS,
    "Error in log_success_fallback_event: "
)]
#[case::failure(
    FallbackOutcome::Failure,
    FAILED_FALLBACKS,
    "Error in log_failure_fallback_event: "
)]
#[tokio::test]
async fn a_failing_fallback_record_is_only_logged(
    #[case] outcome: FallbackOutcome,
    #[case] counter: &str,
    #[case] logged: &str,
) {
    let state = state_for(&config(PROMETHEUS_CALLBACKS));
    let mut observations = observations();
    register_fallback_observer(&state, &mut observations);
    let metadata = IndexMap::from([("user_api_key_alias".to_owned(), Json::Bool(true))]);
    let request = JsonObject::from([
        ("model".to_owned(), Json::Text("gpt-fallback".to_owned())),
        ("metadata".to_owned(), Json::Object(metadata)),
    ]);
    let exception = provider_rate_limit();
    let event = FallbackEvent {
        original_model_group: "prometheus-chat",
        request: &request,
        exception: &exception,
    };
    let ((), lines) =
        capture_async_logs(log_fallback_event(&observations.observers, outcome, event)).await;
    let errors: Vec<&str> = lines
        .iter()
        .filter(|line| line.level == Level::ERROR)
        .map(|line| line.message.as_str())
        .collect();
    let expected = format!(
        "{logged}the standard logging metadata field `user_api_key_alias` has the wrong type"
    );
    assert_eq!(errors, [expected.as_str()]);
    assert!(totals(&state, counter).is_empty());
}
