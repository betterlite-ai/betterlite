#![cfg(test)]

use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger as _, PreCallEvent};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::keys::minute_label;
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::{WindowCounters, WindowUsage};
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::routing_value_store::{RouteKey, RouteValue, StoreRead};
use betterlite_router::usage_routing::window::{Counts, UsageWindows as _, window_keys};
use betterlite_router::usage_v2_accounting::keys::window_keys as v2_window_keys;
use betterlite_router_ports::router_caches::RouterCaches;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::cost::CostLogger;
use super::latency::LatencyLogger;
use super::least_busy::{InputHooks, LeastBusyLogger};
use super::usage::{UsageLogger, UsageV2Logger};
use super::{COST_NAME, LATENCY_NAME, LEAST_BUSY_NAME, SelectorLoggers, USAGE_NAME, USAGE_V2_NAME};
use crate::app::tests::started_state;
use crate::routing::least_busy::build;
use crate::routing::prompt_affinity::tests::{cache_at, clock, payload};
use crate::routing::router_core::rpm::windows::CacheWindows;
use crate::routing::router_core::strategy_state::StrategyState;
use crate::routing::router_core::strategy_state::tests::{fixed_minute, names, strategy_config};
use crate::routing::routing_budgets::logger::CALLBACK_NAME;
use crate::state::logging_wiring::Slot;

const GROUP: &str = "chat";
const DEPLOYMENT: &str = "dep-a";
const PROVIDER_MODEL: &str = "gpt-4o";
const ROUTED_DETAILS: &str = r#"{"call_type": "acompletion", "litellm_params": {"metadata": {"model_group": "chat"}, "model_info": {"id": "dep-a"}}}"#;
const BUDGETS: &str =
    "  provider_budget_config:\n    openai: {budget_limit: 10, time_period: 1d}\n";

#[derive(Clone, Copy)]
enum Outcome {
    SyncSuccess,
    SyncFailure,
    AsyncSuccess,
    AsyncFailure,
}

// a routed reply from the deployment in group chat: the given seconds long, four completion and five total tokens
pub(crate) fn logged(call_type: &str, deployment: &str, seconds: i64) -> Arc<LoggerEvent> {
    let mut reply = payload();
    call_type.clone_into(&mut reply.call_type);
    reply.completion_tokens = 4_i64;
    reply.model_id = Some(deployment.to_owned());
    reply.end_time = reply
        .start_time
        .checked_add(Decimal::from(seconds))
        .unwrap();
    reply.model_group = Some(GROUP.to_owned());
    reply.hidden_params.litellm_model_name = Some(PROVIDER_MODEL.to_owned());
    Arc::new(LoggerEvent {
        payload: Arc::new(reply),
        dynamic_params: Arc::new(Json::Null),
        litellm_metadata: Arc::new(IndexMap::from([(
            "model_group".to_owned(),
            Json::Text(GROUP.to_owned()),
        )])),
        stream: false,
        guardrail_snapshot: None,
    })
}

fn least_busy(config: &Config) -> Arc<LeastBusyLogger> {
    Arc::new(LeastBusyLogger {
        service: build(config).unwrap(),
        tracker: TaskTracker::new(),
    })
}

fn in_flight(logger: &LeastBusyLogger) -> Option<i64> {
    let key = request_count_key(GROUP, DEPLOYMENT).unwrap();
    let mut counts = logger.service.local_count_values(&[key]).unwrap();
    counts.pop().flatten()
}

fn pre_call(logger: &LeastBusyLogger, source: &str) {
    let details: Json = serde_json::from_str(source).unwrap();
    let event = PreCallEvent {
        model: PROVIDER_MODEL,
        messages: &Json::Null,
        details: &details,
    };
    logger.log_pre_api_call(&event).unwrap();
}

async fn finish(logger: &LeastBusyLogger, outcome: Outcome) {
    let event = logged("acompletion", DEPLOYMENT, 1_i64);
    match outcome {
        Outcome::SyncSuccess => logger.log_success_event(&event).unwrap(),
        Outcome::SyncFailure => logger.log_failure_event(&event).unwrap(),
        Outcome::AsyncSuccess => logger.async_log_success_event(event).await.unwrap(),
        Outcome::AsyncFailure => logger.async_log_failure_event(event).await.unwrap(),
    }
}

#[rstest]
#[case::sync_success(Outcome::SyncSuccess)]
#[case::sync_failure(Outcome::SyncFailure)]
#[case::async_success(Outcome::AsyncSuccess)]
#[case::async_failure(Outcome::AsyncFailure)]
#[tokio::test]
async fn least_busy_counts_a_pre_call_until_its_outcome(#[case] outcome: Outcome) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    pre_call(&logger, ROUTED_DETAILS);
    pre_call(&logger, ROUTED_DETAILS);
    assert_eq!(in_flight(&logger), Some(2));
    finish(&logger, outcome).await;
    assert_eq!(in_flight(&logger), Some(1));
}

#[rstest]
#[case::batch_retrieve(
    r#"{"call_type": "aretrieve_batch", "litellm_params": {"metadata": {"model_group": "chat"}, "model_info": {"id": "dep-a"}}}"#
)]
#[case::no_deployment(
    r#"{"call_type": "acompletion", "litellm_params": {"metadata": {"model_group": "chat"}}}"#
)]
#[case::no_group(
    r#"{"call_type": "acompletion", "litellm_params": {"model_info": {"id": "dep-a"}}}"#
)]
#[case::no_params(r#"{"call_type": "acompletion", "litellm_params": []}"#)]
#[case::no_details("[]")]
fn least_busy_pre_call_without_a_deployment_counts_nothing(#[case] details: &str) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    pre_call(&logger, details);
    assert_eq!(in_flight(&logger), None);
}

#[rstest]
#[case::listed(true, Some(1))]
#[case::unlisted(false, None)]
fn input_hooks_count_only_a_listed_least_busy_selector(
    #[case] listed: bool,
    #[case] expected: Option<i64>,
) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(8)));
    let loggers = SelectorLoggers {
        least_busy: Some(Arc::clone(&logger)),
        latency: None,
        usage: None,
        usage_v2: None,
        cost: None,
    };
    if listed {
        loggers.register(&mut registry.write().unwrap());
    }
    let hooks = InputHooks {
        registry,
        least_busy: Some(Arc::clone(&logger)),
    };
    let request: IndexMap<String, Json> = serde_json::from_str(
        r#"{"model": "gpt-4o", "messages": [], "metadata": {"model_group": "chat"}, "model_info": {"id": "dep-a"}}"#,
    )
    .unwrap();
    hooks.log_pre_api_call(&request);
    assert_eq!(in_flight(&logger), expected);
}

fn built(strategy: &str) -> (StrategyState, RouterCaches) {
    let config = strategy_config(strategy, "");
    let caches = RouterCaches::new(&config, None, Arc::new(|| 0.0_f64)).unwrap();
    let state = StrategyState::build(&config, &caches, None, Arc::new(fixed_minute));
    (state, caches)
}

fn latencies(logger: &LatencyLogger) -> Vec<f64> {
    let samples = logger.observations.samples(GROUP).unwrap();
    samples
        .deployments
        .get(DEPLOYMENT)
        .map(|deployment| deployment.latency.clone())
        .unwrap_or_default()
}

fn latency() -> LatencyLogger {
    let (state, _caches) = built("latency-based-routing");
    LatencyLogger {
        observations: state.latency.unwrap(),
    }
}

// a chat reply's second is spread over its four completion tokens, any other reply keeps the raw second
#[rstest]
#[case::async_chat("acompletion", false, 0.25_f64)]
#[case::sync_chat("completion", true, 0.25_f64)]
#[case::embedding("aembedding", false, 1.0_f64)]
#[tokio::test]
async fn latency_success_appends_the_sample(
    #[case] call_type: &str,
    #[case] sync: bool,
    #[case] expected: f64,
) {
    let logger = latency();
    let event = logged(call_type, DEPLOYMENT, 1_i64);
    if sync {
        logger.log_success_event(&event).unwrap();
    } else {
        logger.async_log_success_event(event).await.unwrap();
    }
    assert_eq!(latencies(&logger), vec![expected]);
}

#[rstest]
#[case::timeout(r#"{"error_class": "Timeout"}"#, vec![1000.0_f64])]
#[case::rate_limit(r#"{"error_class": "RateLimitError"}"#, vec![])]
#[tokio::test]
async fn latency_failure_penalizes_only_a_timeout(#[case] error: &str, #[case] expected: Vec<f64>) {
    let logger = latency();
    let mut failed = (*logged("acompletion", DEPLOYMENT, 1_i64)).clone();
    let mut failed_payload = (*failed.payload).clone();
    failed_payload.error_information = Some(serde_json::from_str(error).unwrap());
    failed.payload = Arc::new(failed_payload);
    logger
        .async_log_failure_event(Arc::new(failed))
        .await
        .unwrap();
    assert_eq!(latencies(&logger), expected);
}

#[rstest]
#[case::sync_hook(true)]
#[case::async_hook(false)]
#[tokio::test]
async fn usage_success_counts_the_tokens_and_the_request(#[case] sync: bool) {
    let windows = Arc::new(CacheWindows {
        cache: cache_at(clock()),
    });
    let logger = UsageLogger {
        windows: Arc::<CacheWindows>::clone(&windows),
        ttl_seconds: 60_i64,
        clock: Arc::new(fixed_minute),
    };
    let event = logged("acompletion", DEPLOYMENT, 1_i64);
    if sync {
        logger.log_success_event(&event).unwrap();
    } else {
        logger.async_log_success_event(event).await.unwrap();
    }
    let (tokens, requests) = window_keys(GROUP, fixed_minute());
    let tokens_counted = Counts::from([(DEPLOYMENT.to_owned(), 5_i64)]);
    let requests_counted = Counts::from([(DEPLOYMENT.to_owned(), 1_i64)]);
    assert_eq!(windows.read(&tokens).unwrap(), Some(tokens_counted));
    assert_eq!(windows.read(&requests).unwrap(), Some(requests_counted));
}

// the async hook adds a spend through the counters, the sync one stages a counter in the same window
#[rstest]
#[case::sync_hook(true, RouteValue::Counter(5_i64))]
#[case::async_hook(false, RouteValue::Spend(Decimal::from(5_i64)))]
#[tokio::test]
async fn usage_v2_success_counts_the_deployments_tokens(
    #[case] sync: bool,
    #[case] expected: RouteValue,
) {
    let (state, caches) = built("usage-based-routing-v2");
    let logger = UsageV2Logger {
        check: state.pre_call.unwrap(),
    };
    let event = logged("acompletion", DEPLOYMENT, 1_i64);
    if sync {
        logger.log_success_event(&event).unwrap();
    } else {
        logger.async_log_success_event(event).await.unwrap();
    }
    let key = v2_window_keys(DEPLOYMENT, PROVIDER_MODEL, fixed_minute()).tpm;
    let stored = caches.local.get(&RouteKey::parse(&key).unwrap()).unwrap();
    assert_eq!(stored, StoreRead::Value(expected));
}

fn cost_minute() -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_secs(1_700_000_000_u64))
        .unwrap()
}

// a chat reply counts its tokens and one request, any other reply only the request
#[rstest]
#[case::sync_chat("completion", true, 5_i64)]
#[case::async_chat("acompletion", false, 5_i64)]
#[case::embedding("aembedding", false, 0_i64)]
#[tokio::test]
async fn cost_success_counts_the_minute(
    #[case] call_type: &str,
    #[case] sync: bool,
    #[case] tokens: i64,
) {
    let (_state, caches) = built("cost-based-routing");
    let windows = WindowCounters {
        counters: Arc::clone(&caches.counters),
        values: Arc::clone(&caches.local),
    };
    let tracker = TaskTracker::new();
    let logger = CostLogger {
        router: Arc::new(CostRouter::new(windows, Arc::new(cost_minute))),
        tracker: tracker.clone(),
    };
    let event = logged(call_type, DEPLOYMENT, 1_i64);
    if sync {
        logger.log_success_event(&event).unwrap();
        tracker.close();
        tracker.wait().await;
    } else {
        logger.async_log_success_event(event).await.unwrap();
    }
    let entries = logger.router.entries(GROUP, &minute_label(cost_minute()));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].deployment_id, DEPLOYMENT);
    assert_eq!(
        entries[0].usage,
        WindowUsage {
            tokens,
            requests: 1
        }
    );
}

// Router.__init__ registers the configured selector before the budget limiter, least-busy in input_callback too
#[rstest]
#[case::least_busy("least-busy", Some(LEAST_BUSY_NAME), true)]
#[case::latency("latency-based-routing", Some(LATENCY_NAME), false)]
#[case::usage("usage-based-routing", Some(USAGE_NAME), false)]
#[case::usage_v2("usage-based-routing-v2", Some(USAGE_V2_NAME), false)]
#[case::cost("cost-based-routing", Some(COST_NAME), false)]
#[case::simple_shuffle("simple-shuffle", None, false)]
#[tokio::test]
async fn startup_registers_the_configured_selector_before_the_budget_limiter(
    #[case] strategy: &str,
    #[case] selector: Option<&str>,
    #[case] input: bool,
) {
    let state = started_state(&strategy_config(strategy, BUDGETS)).await;
    let registry = state.shared.callbacks.read().unwrap();
    let callbacks = names(&registry, CallbackList::Callbacks);
    let inputs = names(&registry, CallbackList::Input);
    drop(registry);
    let selectors = [
        LEAST_BUSY_NAME,
        LATENCY_NAME,
        USAGE_NAME,
        USAGE_V2_NAME,
        COST_NAME,
    ];
    let listed: Vec<&str> = selectors
        .into_iter()
        .filter(|name| callbacks.iter().any(|entry| entry == name))
        .collect();
    assert_eq!(
        listed,
        selector.into_iter().collect::<Vec<_>>(),
        "{callbacks:?}"
    );
    let budget = callbacks.iter().position(|entry| entry == CALLBACK_NAME);
    if let Some(name) = selector {
        let position = callbacks.iter().position(|entry| entry == name);
        assert!(position < budget, "{callbacks:?}");
    }
    let in_input = inputs.iter().any(|entry| entry == LEAST_BUSY_NAME);
    assert_eq!(in_input, input, "{inputs:?}");
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}
