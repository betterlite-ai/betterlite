#![cfg(test)]

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::logging_pre_post::hooks::{ApiCallLogger as _, PreCallEvent};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::keys::minute_label;
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::{WindowCounters, WindowUsage};
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::latency_observations::samples::{LatencySamples, MinuteUsage};
use betterlite_router::latency_observations::settings::Settings;
use betterlite_router::least_busy::SharedCounts;
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::routing_state_store::test_support::FakeRedis;
use betterlite_router::routing_value_store::{RouteKey, RouteValue, StoreRead};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::usage_routing::window::{Counts, UsageWindows as _, window_keys};
use betterlite_router::usage_v2_accounting::keys::window_keys as v2_window_keys;
use betterlite_router_ports::router_caches::RouterCaches;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::sync::Notify;
use tokio_util::task::TaskTracker;

use super::cost::CostLogger;
use super::latency::LatencyLogger;
use super::least_busy::{InputHooks, LeastBusyLogger};
use super::selectors::{registration_order, usage_ttl};
use super::usage::{UsageLogger, UsageV2Logger};
use super::{COST_NAME, LATENCY_NAME, LEAST_BUSY_NAME, SelectorLoggers, USAGE_NAME, USAGE_V2_NAME};
use crate::app::inference::router_completion::tests::startup::loaded_state;
use crate::app::tests::started_state;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routing::least_busy::build;
use crate::routing::prompt_affinity::tests::{cache_at, clock, payload};
use crate::routing::router_core::rpm::windows::CacheWindows;
use crate::routing::router_core::strategy_state::StrategyState;
use crate::routing::router_core::strategy_state::tests::{
    fixed_minute, groups, names, strategy_config,
};
use crate::routing::router_observations::SUCCESS_CALLBACK_NAME;
use crate::routing::routing_budgets::logger::CALLBACK_NAME;
use crate::state::logging_wiring::Slot;

const GROUP: &str = "chat";
const DEPLOYMENT: &str = "dep-a";
const PROVIDER_MODEL: &str = "gpt-4o";
const ROUTED: &str = r#"{"model": "gpt-4o", "messages": [], "metadata": {"model_group": "chat"}, "model_info": {"id": "dep-a"}}"#;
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
pub(in crate::routing::router_core::strategy_state) fn logged(
    call_type: &str,
    deployment: &str,
    seconds: i64,
) -> Arc<LoggerEvent> {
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
    let model_info = IndexMap::from([("id".to_owned(), Json::Text(deployment.to_owned()))]);
    Arc::new(LoggerEvent {
        payload: Arc::new(reply),
        dynamic_params: Arc::new(Json::Null),
        litellm_metadata: Arc::new(IndexMap::from([
            ("model_group".to_owned(), Json::Text(GROUP.to_owned())),
            ("model_info".to_owned(), Json::Object(model_info)),
        ])),
        stream: false,
        guardrail_snapshot: None,
    })
}

// standard_logging_payload_excluded_fields: [model_id] strips the payload's copy, and the metadata keeps the router's
fn excluded(event: &LoggerEvent) -> Arc<LoggerEvent> {
    let mut stripped = (*event.payload).clone();
    stripped.model_id = None;
    let mut redacted = event.clone();
    redacted.payload = Arc::new(stripped);
    Arc::new(redacted)
}

fn least_busy(config: &Config) -> Arc<LeastBusyLogger> {
    Arc::new(LeastBusyLogger {
        service: build(config).unwrap(),
        tracker: TaskTracker::new(),
        writes: Arc::default(),
    })
}

fn in_flight(logger: &LeastBusyLogger) -> Option<i64> {
    let key = request_count_key(GROUP, DEPLOYMENT).unwrap();
    let mut counts = logger.service.local_count_values(&[key]).unwrap();
    counts.pop().flatten()
}

// the pre-call hooks over a registry whose input list holds the least-busy selector, or holds nothing
fn hooks(logger: &Arc<LeastBusyLogger>, listed: bool) -> InputHooks {
    let registry = Arc::new(RwLock::new(CallbackRegistry::new(8)));
    let mut loggers = SelectorLoggers {
        least_busy: Some(Arc::clone(logger)),
        latency: None,
        usage: None,
        usage_v2: None,
        cost: None,
        order: vec![RoutingStrategy::LeastBusy],
    };
    if listed {
        loggers.register(&mut registry.write().unwrap());
    }
    InputHooks {
        registry,
        least_busy: Some(Arc::clone(logger)),
    }
}

fn routed(source: &str) -> IndexMap<String, Json> {
    serde_json::from_str(source).unwrap()
}

async fn finish(logger: &LeastBusyLogger, outcome: Outcome, event: Arc<LoggerEvent>) {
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
    let pre_call = hooks(&logger, true);
    pre_call.log_pre_api_call(&routed(ROUTED));
    pre_call.log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(&logger), Some(2));
    let event = logged("acompletion", DEPLOYMENT, 1_i64);
    finish(&logger, outcome, excluded(&event)).await;
    assert_eq!(in_flight(&logger), Some(1));
}

// a batch retrieve, or an outcome naming no group, holds no counter and releases nothing
#[rstest]
#[case::batch_retrieve("aretrieve_batch", true)]
#[case::no_group("acompletion", false)]
#[tokio::test]
async fn least_busy_outcome_without_a_counter_releases_nothing(
    #[case] call_type: &str,
    #[case] grouped: bool,
) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    hooks(&logger, true).log_pre_api_call(&routed(ROUTED));
    let mut event = (*logged(call_type, DEPLOYMENT, 1_i64)).clone();
    if !grouped {
        event.litellm_metadata = Arc::new(IndexMap::new());
    }
    finish(&logger, Outcome::AsyncSuccess, Arc::new(event)).await;
    assert_eq!(in_flight(&logger), Some(1));
}

#[rstest]
#[case::no_deployment(r#"{"metadata": {"model_group": "chat"}}"#)]
#[case::no_group(r#"{"metadata": {}, "model_info": {"id": "dep-a"}}"#)]
#[case::no_metadata(r#"{"metadata": [], "model_info": {"id": "dep-a"}}"#)]
fn least_busy_pre_call_without_a_deployment_counts_nothing(#[case] request: &str) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    hooks(&logger, true).log_pre_api_call(&routed(request));
    assert_eq!(in_flight(&logger), None);
}

#[rstest]
#[case::chat("acompletion", Some(1))]
#[case::async_batch("aretrieve_batch", None)]
#[case::sync_batch("retrieve_batch", None)]
fn least_busy_pre_call_skips_batch_polls(#[case] kind: &str, #[case] expected: Option<i64>) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    let details = Json::Object(IndexMap::from([
        ("call_type".to_owned(), Json::Text(kind.to_owned())),
        ("litellm_params".to_owned(), Json::Object(routed(ROUTED))),
    ]));
    let event = PreCallEvent {
        model: PROVIDER_MODEL,
        messages: &Json::Null,
        details: &details,
    };
    logger.log_pre_api_call(&event).unwrap();
    assert_eq!(in_flight(&logger), expected);
}

// Logging.pre_call reads litellm.input_callback per call, so an unlisted selector counts nothing
#[rstest]
#[case::listed(true, Some(1))]
#[case::unlisted(false, None)]
fn input_hooks_count_only_a_listed_least_busy_selector(
    #[case] listed: bool,
    #[case] expected: Option<i64>,
) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    hooks(&logger, listed).log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(&logger), expected);
}

// the in-flight counts exist under simple-shuffle too, so a later switch to least-busy counts through the same hooks
#[test]
fn input_hooks_count_from_a_server_started_under_simple_shuffle() {
    let config = strategy_config("simple-shuffle", "");
    let state = loaded_state(&config, &BTreeMap::new());
    let pre_call = InputHooks::of_server(&state);
    let logger = pre_call.least_busy.as_ref().map(Arc::clone).unwrap();
    pre_call.log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(&logger), None);
    let mut loggers = SelectorLoggers {
        least_busy: Some(Arc::clone(&logger)),
        latency: None,
        usage: None,
        usage_v2: None,
        cost: None,
        order: vec![RoutingStrategy::LeastBusy],
    };
    loggers.register(&mut state.shared.callbacks.write().unwrap());
    pre_call.log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(&logger), Some(1));
}

fn built(strategy: &str) -> (StrategyState, RouterCaches) {
    let config = strategy_config(strategy, "");
    let caches = RouterCaches::new(&config, None, Arc::new(|| 0.0_f64)).unwrap();
    let state = StrategyState::build(&config, &caches, None, Arc::new(fixed_minute));
    (state, caches)
}

fn recorded(logger: &LatencyLogger) -> LatencySamples {
    let samples = logger.observations.samples(GROUP).unwrap();
    samples
        .deployments
        .get(DEPLOYMENT)
        .cloned()
        .unwrap_or_default()
}

fn minute_counts(samples: &LatencySamples) -> Vec<MinuteUsage> {
    samples.minutes.values().copied().collect()
}

fn latency() -> LatencyLogger {
    let (state, _caches) = built("latency-based-routing");
    LatencyLogger {
        observations: state.latency.unwrap(),
    }
}

#[test]
fn latency_replacement_shares_samples_but_sets_deadlines_for_new_entries() {
    let now = clock();
    let read = Arc::clone(&now);
    let observations =
        LatencyObservations::new(Settings::default(), Arc::new(move || *read.lock().unwrap()))
            .unwrap();
    let initial = LatencyLogger {
        observations: Arc::new(observations),
    };
    initial
        .log_success_event(&logged("acompletion", DEPLOYMENT, 2))
        .unwrap();
    let settings = Settings {
        ttl_seconds: 4.0_f64,
        lowest_latency_buffer: 0.0_f64,
        max_latency_list_size: 2,
        ttft_percentile: None,
    };
    let replacement = LatencyLogger {
        observations: Arc::new(initial.observations.with_settings(settings)),
    };
    assert_eq!(recorded(&replacement).latency, vec![0.5_f64]);
    replacement
        .log_success_event(&logged("acompletion", DEPLOYMENT, 4))
        .unwrap();
    replacement
        .log_success_event(&logged("acompletion", DEPLOYMENT, 8))
        .unwrap();
    *now.lock().unwrap() = 3_600.0_f64;
    assert_eq!(recorded(&initial).latency, vec![1.0_f64, 2.0]);
    *now.lock().unwrap() = 3_601.0_f64;
    assert!(recorded(&replacement).latency.is_empty());
    replacement
        .log_success_event(&logged("acompletion", DEPLOYMENT, 12))
        .unwrap();
    *now.lock().unwrap() = 3_605.0_f64;
    assert_eq!(recorded(&initial).latency, vec![3.0_f64]);
    *now.lock().unwrap() = 3_605.001_f64;
    assert!(recorded(&initial).latency.is_empty());
}

// a chat reply's second is spread over its four completion tokens and counts its five tokens, any other reply keeps the raw second
#[rstest]
#[case::async_chat("acompletion", false, 0.25_f64, 5_i64)]
#[case::sync_chat("completion", true, 0.25_f64, 5_i64)]
#[case::embedding("aembedding", false, 1.0_f64, 0_i64)]
#[tokio::test]
async fn latency_success_appends_the_sample(
    #[case] call_type: &str,
    #[case] sync: bool,
    #[case] expected: f64,
    #[case] tpm: i64,
) {
    let logger = latency();
    let event = excluded(&logged(call_type, DEPLOYMENT, 1_i64));
    if sync {
        logger.log_success_event(&event).unwrap();
    } else {
        logger.async_log_success_event(event).await.unwrap();
    }
    let samples = recorded(&logger);
    assert_eq!(samples.latency, vec![expected]);
    assert_eq!(samples.time_to_first_token_seconds, Vec::<f64>::new());
    assert!(samples.minutes.contains_key("2023-11-14-22-13"));
    assert_eq!(minute_counts(&samples), vec![MinuteUsage { tpm, rpm: 1 }]);
}

// a streamed reply also records the second its first token took, completionStartTime less startTime
#[tokio::test]
async fn latency_stream_success_records_the_first_token() {
    let logger = latency();
    let mut streamed = (*logged("acompletion", DEPLOYMENT, 2_i64)).clone();
    streamed.stream = true;
    logger
        .async_log_success_event(Arc::new(streamed))
        .await
        .unwrap();
    let samples = recorded(&logger);
    assert_eq!(samples.latency, vec![0.5_f64]);
    assert_eq!(samples.time_to_first_token_seconds, vec![1.0_f64]);
}

#[rstest]
#[case::timeout(r#"{"error_class": "Timeout"}"#, vec![1000.0_f64])]
#[case::rate_limit(r#"{"error_class": "RateLimitError"}"#, vec![])]
#[case::redacted("{}", vec![])]
#[tokio::test]
async fn latency_failure_penalizes_only_a_timeout(#[case] error: &str, #[case] expected: Vec<f64>) {
    let logger = latency();
    let mut failed = (*excluded(&logged("acompletion", DEPLOYMENT, 1_i64))).clone();
    let mut failed_payload = (*failed.payload).clone();
    failed_payload.error_information = Some(serde_json::from_str(error).unwrap());
    failed.payload = Arc::new(failed_payload);
    logger.log_failure_event(&failed).unwrap();
    assert!(recorded(&logger).latency.is_empty());
    logger
        .async_log_failure_event(Arc::new(failed))
        .await
        .unwrap();
    assert_eq!(recorded(&logger).latency, expected);
}

// Increasing durations make it possible to tell which reply the rolling window evicted.
fn zero_token_history(replies: i64) -> LatencySamples {
    let logger = latency();
    for seconds in 1..=replies {
        let mut event = logged("acompletion", DEPLOYMENT, seconds);
        let raw = Arc::make_mut(&mut event);
        Arc::make_mut(&mut raw.payload).completion_tokens = 0;
        logger.log_success_event(&event).unwrap();
    }
    recorded(&logger)
}

#[rstest]
#[case::first_reply(1, 1..=1)]
#[case::below_capacity(9, 1..=9)]
#[case::at_capacity(10, 1..=10)]
#[case::oldest_evicted(11, 2..=11)]
fn latency_preserves_elapsed_time_at_zero_tokens_and_bounds_the_window(
    #[case] replies: i64,
    #[case] retained: RangeInclusive<i32>,
) {
    let samples = zero_token_history(replies);
    let expected: Vec<_> = retained.map(f64::from).collect();
    assert_eq!(samples.latency, expected);
}

fn usage() -> (UsageLogger, Arc<CacheWindows>) {
    let windows = Arc::new(CacheWindows {
        cache: cache_at(clock()),
    });
    let logger = UsageLogger {
        windows: Arc::<CacheWindows>::clone(&windows),
        ttl_seconds: 60_i64,
        clock: Arc::new(fixed_minute),
    };
    (logger, windows)
}

// the group's token and request windows for the deployment, None where nothing was written
fn usage_counts(windows: &CacheWindows) -> (Option<i64>, Option<i64>) {
    let (tokens, requests) = window_keys(GROUP, fixed_minute());
    let count = |key: &str| {
        windows
            .read(key)
            .unwrap()
            .and_then(|counts| counts.get(DEPLOYMENT).copied())
    };
    (count(&tokens), count(&requests))
}

#[tokio::test]
async fn usage_logger_records_in_the_routing_clocks_minute() {
    let config = strategy_config("usage-based-routing", "");
    let mut state = loaded_state(&config, &BTreeMap::new());
    let (strategies, _caches) = built("usage-based-routing");
    state.token_limits.as_mut().unwrap().strategies = Arc::new(strategies);
    let logger = SelectorLoggers::of_server(&state).usage.unwrap();
    assert_eq!((logger.clock)(), fixed_minute());
    logger
        .log_success_event(&excluded(&logged("acompletion", DEPLOYMENT, 1)))
        .unwrap();
    let windows = CacheWindows {
        cache: Arc::clone(&state.shared.cache),
    };
    assert_eq!(usage_counts(&windows), (Some(5), Some(1)));
}

#[rstest]
#[case::sync_hook(true)]
#[case::async_hook(false)]
#[tokio::test]
async fn usage_success_counts_the_tokens_and_the_request(#[case] sync: bool) {
    let (logger, windows) = usage();
    let event = excluded(&logged("acompletion", DEPLOYMENT, 1_i64));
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

// response_obj["usage"]["total_tokens"] raises on a reply without it, so that reply counts neither window
#[rstest]
#[case::with_total(r#"{"usage": {"total_tokens": 3}}"#, (Some(3_i64), Some(1_i64)))]
#[case::no_usage(r#"{"id": "chatcmpl-1"}"#, (None, None))]
#[case::null_usage(r#"{"usage": null}"#, (None, None))]
#[case::no_total(r#"{"usage": {"prompt_tokens": 2}}"#, (None, None))]
#[case::text_total(r#"{"usage": {"total_tokens": "3"}}"#, (None, None))]
#[case::not_an_object(r#"["chatcmpl-1"]"#, (None, None))]
#[tokio::test]
async fn usage_success_reads_the_reply_usage(
    #[case] response: &str,
    #[case] expected: (Option<i64>, Option<i64>),
) {
    let (logger, windows) = usage();
    let mut event = (*logged("acompletion", DEPLOYMENT, 1_i64)).clone();
    let mut reply = (*event.payload).clone();
    reply.response = Some(serde_json::from_str(response).unwrap());
    event.payload = Arc::new(reply);
    logger
        .async_log_success_event(Arc::new(event))
        .await
        .unwrap();
    assert_eq!(usage_counts(&windows), expected);
}

// the proxy's delivery hands the handler the reply itself, so an excluded payload response still decides the count
#[rstest]
#[case::missing_usage(r#"{"id": "chatcmpl-1"}"#, (None, None))]
#[case::zero_tokens(r#"{"usage": {"total_tokens": 0}}"#, (Some(0_i64), Some(1_i64)))]
#[tokio::test]
async fn usage_success_call_reads_the_reply_an_excluded_payload_hides(
    #[case] response: &str,
    #[case] expected: (Option<i64>, Option<i64>),
) {
    let (logger, windows) = usage();
    assert!(logger.reads_call_details());
    let event = logged("acompletion", DEPLOYMENT, 1_i64);
    assert_eq!(event.payload.response, None);
    let call = Arc::new(SuccessCall {
        call_details: IndexMap::new(),
        response: serde_json::from_str(response).unwrap(),
        message_logging_redacted: false,
        upstream: None,
    });
    logger.async_log_success_call(event, call).await.unwrap();
    assert_eq!(usage_counts(&windows), expected);
}

#[tokio::test]
async fn usage_success_call_uses_the_attempts_routed_identity() {
    let (logger, windows) = usage();
    let event = logged("acompletion", "stale-id", 1);
    let call = Arc::new(SuccessCall {
        call_details: IndexMap::from([("litellm_params".to_owned(), Json::Object(routed(ROUTED)))]),
        response: serde_json::from_str(r#"{"usage":{"total_tokens":7}}"#).unwrap(),
        message_logging_redacted: false,
        upstream: None,
    });
    logger.async_log_success_call(event, call).await.unwrap();
    assert_eq!(usage_counts(&windows), (Some(7), Some(1)));
}

const USAGE_GROUP: &str = "    - group_name: pool-usage\n      models: [chat]\n      routing_strategy: usage-based-routing\n      routing_strategy_args:\n        ttl: 5\n";
const SECOND_USAGE_GROUP: &str = "    - group_name: pool-later\n      models: [chat]\n      routing_strategy: usage-based-routing\n      routing_strategy_args:\n        ttl: 9\n";
const BARE_USAGE_GROUP: &str = "    - group_name: pool-bare\n      models: [chat]\n      routing_strategy: usage-based-routing\n";
const LATENCY_GROUP: &str = "    - group_name: pool-latency\n      models: [chat]\n      routing_strategy: latency-based-routing\n      routing_strategy_args:\n        ttl: 7\n";
const DEFAULT_TTL: &str = "  routing_strategy_args:\n    ttl: 30\n";

// the first LowestTPMLoggingHandler registered wins the class-name dedup, so its routing_strategy_args carry the ttl
#[rstest]
#[case::default_selector("usage-based-routing", DEFAULT_TTL, &[USAGE_GROUP], 30_i64)]
#[case::default_without_args("usage-based-routing", "", &[USAGE_GROUP], 60_i64)]
#[case::first_usage_group("simple-shuffle", "", &[LATENCY_GROUP, USAGE_GROUP, SECOND_USAGE_GROUP], 5_i64)]
#[case::group_without_args("simple-shuffle", "", &[BARE_USAGE_GROUP, USAGE_GROUP], 60_i64)]
#[case::no_usage_selector("simple-shuffle", DEFAULT_TTL, &[LATENCY_GROUP], 60_i64)]
fn usage_ttl_comes_from_the_registering_selector(
    #[case] strategy: &str,
    #[case] settings: &str,
    #[case] entries: &[&str],
    #[case] expected: i64,
) {
    let listed = format!("{settings}  routing_groups:\n{}", entries.concat());
    let config = strategy_config(strategy, &listed);
    assert_eq!(usage_ttl(&config), expected);
}

const TTL_PATH: &str = "router_settings.routing_groups.0.routing_strategy_args.ttl";

const TTL_GROUP: &str = "  routing_groups:\n    - group_name: pool-usage\n      models: [chat]\n      routing_strategy: usage-based-routing\n      routing_strategy_args:\n        ttl: GIVEN\n";

// proxy_server resolves an os.environ/ ttl before RoutingArgs reads it as an int; null or an empty variable keeps the minute
#[rstest]
#[case::environment_reference("os.environ/USAGE_TTL", "5", 5_i64)]
#[case::padded_variable("os.environ/USAGE_TTL", " 12 ", 12_i64)]
#[case::zero_variable("os.environ/USAGE_TTL", "0", 0_i64)]
#[case::empty_variable("os.environ/USAGE_TTL", "", 60_i64)]
#[case::null_ttl("null", "5", 60_i64)]
#[case::quoted_seconds("'8'", "5", 8_i64)]
#[case::zero_seconds("0", "5", 0_i64)]
#[case::whole_float("42.0", "5", 42_i64)]
#[case::largest("9223372036854775807", "5", i64::MAX)]
fn usage_ttl_resolves_the_group_ttl(
    #[case] ttl: &str,
    #[case] variable: &str,
    #[case] expected: i64,
) {
    let lookup = BTreeMap::from([("USAGE_TTL".to_owned(), variable.to_owned())]);
    let source = format!("router_settings:\n{}", TTL_GROUP.replace("GIVEN", ttl));
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    assert_eq!(usage_ttl(&config), expected);
}

// The loader validates every usage group, even when the default already has its own selector.
#[rstest]
#[case::missing_variable("os.environ/ABSENT_TTL", "ABSENT_TTL")]
#[case::variable_not_a_number("os.environ/USAGE_TTL", "USAGE_TTL")]
#[case::negative_variable("os.environ/NEGATIVE_TTL", TTL_PATH)]
#[case::negative_number("-1", TTL_PATH)]
#[case::fraction("1.5", TTL_PATH)]
#[case::overflow("9223372036854775808", TTL_PATH)]
#[case::word("soon", TTL_PATH)]
#[case::flag("true", TTL_PATH)]
#[case::list("[5]", TTL_PATH)]
#[case::map("{}", TTL_PATH)]
fn usage_ttl_refuses_a_ttl_that_is_not_seconds(#[case] ttl: &str, #[case] field: &str) {
    let lookup = BTreeMap::from([
        ("USAGE_TTL".to_owned(), "soon".to_owned()),
        ("NEGATIVE_TTL".to_owned(), "-3".to_owned()),
    ]);
    let source = format!(
        "router_settings:\n  routing_strategy: usage-based-routing\n{}",
        TTL_GROUP.replace("GIVEN", ttl)
    );
    let error = ConfigLoader { lookup }.load(&source).unwrap_err();
    assert!(error.to_string().contains(field), "{error}");
}

#[rstest]
#[case::later_seconds("7", Some(7_i64))]
#[case::later_word("soon", None)]
fn usage_ttl_skips_the_args_of_other_groups(#[case] ttl: &str, #[case] expected: Option<i64>) {
    let latency = "    - group_name: pool-latency\n      models: [chat]\n      routing_strategy: latency-based-routing\n      routing_strategy_args:\n        ttl: soon\n";
    let later = TTL_GROUP
        .replace("GIVEN", ttl)
        .replace("  routing_groups:\n", latency);
    let source = format!("router_settings:\n  routing_groups:\n{later}");
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let loaded = loader.load(&source);
    if let Some(seconds) = expected {
        assert_eq!(usage_ttl(&loaded.unwrap()), seconds);
    } else {
        let error = loaded.unwrap_err();
        assert!(matches!(error, ConfigError::InvalidInteger { path, .. }
            if path == "router_settings.routing_groups.1.routing_strategy_args.ttl"));
    }
}

// Router.__init__ registers the default strategy, then each group's once, in config order, skipping a name it can't build
#[rstest]
#[case::default_first("cost-based-routing", &["latency-based-routing"], &[RoutingStrategy::CostBasedRouting, RoutingStrategy::LatencyBasedRouting])]
#[case::deduplicated("simple-shuffle", &["least-busy", "cost-based-routing", "least-busy", "simple-shuffle"], &[RoutingStrategy::SimpleShuffle, RoutingStrategy::LeastBusy, RoutingStrategy::CostBasedRouting])]
#[case::unknown_skipped("simple-shuffle", &["priority", "latency-based-routing"], &[RoutingStrategy::SimpleShuffle, RoutingStrategy::LatencyBasedRouting])]
fn registration_puts_the_default_selector_before_the_groups(
    #[case] strategy: &str,
    #[case] kinds: &[&str],
    #[case] expected: &[RoutingStrategy],
) {
    let config = strategy_config(strategy, &groups(kinds));
    assert_eq!(registration_order(&config), expected);
}

// the registry keeps the order SelectorLoggers registers in, so the default cost selector lists before the latency group's
#[tokio::test]
async fn register_lists_the_selectors_in_registration_order() {
    let (_state, caches) = built("cost-based-routing");
    let windows = WindowCounters {
        counters: Arc::clone(&caches.counters),
        values: Arc::clone(&caches.local),
    };
    let cost = CostLogger {
        router: Arc::new(CostRouter::new(windows, Arc::new(cost_minute))),
        tracker: TaskTracker::new(),
    };
    let config = strategy_config("cost-based-routing", &groups(&["latency-based-routing"]));
    let mut loggers = SelectorLoggers {
        least_busy: None,
        latency: Some(Arc::new(latency())),
        usage: None,
        usage_v2: None,
        cost: Some(Arc::new(cost)),
        order: registration_order(&config),
    };
    let mut registry = CallbackRegistry::new(8);
    loggers.register(&mut registry);
    assert_eq!(
        names(&registry, CallbackList::Callbacks),
        vec![COST_NAME.to_owned(), LATENCY_NAME.to_owned()]
    );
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

#[rstest]
#[case::sync_batch("retrieve_batch", true)]
#[case::async_batch("aretrieve_batch", true)]
#[case::unrouted("acompletion", false)]
#[tokio::test]
async fn selectors_skip_batch_polls_and_unrouted_successes(
    #[case] call_type: &str,
    #[case] routed_call: bool,
) {
    let mut event = logged(call_type, DEPLOYMENT, 1);
    if !routed_call {
        let raw = Arc::make_mut(&mut event);
        raw.litellm_metadata = Arc::new(IndexMap::new());
        Arc::make_mut(&mut raw.payload).model_group = None;
    }
    let latency_logger = latency();
    latency_logger
        .async_log_success_event(Arc::clone(&event))
        .await
        .unwrap();
    assert!(recorded(&latency_logger).latency.is_empty());
    let (usage_logger, windows) = usage();
    usage_logger
        .async_log_success_event(Arc::clone(&event))
        .await
        .unwrap();
    assert_eq!(usage_counts(&windows), (None, None));
    let (usage_state, caches) = built("usage-based-routing-v2");
    let v2 = UsageV2Logger {
        check: usage_state.pre_call.unwrap(),
    };
    v2.async_log_success_event(Arc::clone(&event))
        .await
        .unwrap();
    let key = v2_window_keys(DEPLOYMENT, PROVIDER_MODEL, fixed_minute()).tpm;
    let stored = caches.local.get(&RouteKey::parse(&key).unwrap()).unwrap();
    assert_eq!(stored, StoreRead::Missing);
    let (cost_state, _cost_caches) = built("cost-based-routing");
    let cost = CostLogger {
        router: cost_state.cost.into_inner().unwrap(),
        tracker: TaskTracker::new(),
    };
    cost.async_log_success_event(event).await.unwrap();
    assert!(
        cost.router
            .entries(GROUP, &minute_label(cost_minute()))
            .is_empty()
    );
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
    let (state, _caches) = built("cost-based-routing");
    let logger = CostLogger {
        router: state.cost.into_inner().unwrap(),
        tracker: TaskTracker::new(),
    };
    let event = excluded(&logged(call_type, DEPLOYMENT, 1_i64));
    if sync {
        logger.log_success_event(&event).unwrap();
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
#[case::least_busy("least-busy", Some("LeastBusyLoggingHandler"), true)]
#[case::latency("latency-based-routing", Some("LowestLatencyLoggingHandler"), false)]
#[case::usage("usage-based-routing", Some("LowestTPMLoggingHandler"), false)]
#[case::usage_v2("usage-based-routing-v2", Some("LowestTPMLoggingHandler_v2"), false)]
#[case::cost("cost-based-routing", Some("LowestCostLoggingHandler"), false)]
#[case::simple_shuffle("simple-shuffle", None, false)]
#[case::lar1("lar1", None, false)]
#[case::provider_budget("provider-budget-routing", None, false)]
#[tokio::test]
async fn startup_registers_the_configured_selector_before_the_budget_limiter(
    #[case] strategy: &str,
    #[case] selector: Option<&str>,
    #[case] input: bool,
) {
    let state = started_state(&strategy_config(strategy, BUDGETS)).await;
    let (callbacks, inputs, success) = {
        let registry = state.shared.callbacks.read().unwrap();
        let order: Vec<_> = registry
            .phase_identities(CallbackPhase::Success)
            .map(|entry| entry.class_name.clone())
            .collect();
        (
            names(&registry, CallbackList::Callbacks),
            names(&registry, CallbackList::Input),
            order,
        )
    };
    let selectors = [
        LEAST_BUSY_NAME,
        LATENCY_NAME,
        USAGE_NAME,
        USAGE_V2_NAME,
        COST_NAME,
    ];
    let listed = |list: Vec<String>| {
        list.into_iter()
            .filter(|name| selectors.contains(&name.as_str()))
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(callbacks), selector.into_iter().collect::<Vec<_>>());
    assert_eq!(
        listed(inputs),
        input
            .then_some(LEAST_BUSY_NAME)
            .into_iter()
            .collect::<Vec<_>>()
    );
    let position = |name: &str| success.iter().position(|entry| entry == name).unwrap();
    let deployment = position(SUCCESS_CALLBACK_NAME);
    assert!(deployment < position(CALLBACK_NAME), "{success:?}");
    if let Some(name) = selector {
        assert!(position(name) < deployment, "{success:?}");
    }
    Slot::wiring(&state).unwrap().pipeline.stop().await;
}

#[rstest]
#[case::success(Outcome::AsyncSuccess)]
#[case::failure(Outcome::AsyncFailure)]
#[case::sync_success(Outcome::SyncSuccess)]
#[case::sync_failure(Outcome::SyncFailure)]
#[tokio::test]
async fn least_busy_counts_both_tiers_and_drains_shared_writes(#[case] outcome: Outcome) {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let logger = least_busy(&strategy_config("least-busy", &settings));
    let pre = hooks(&logger, true);
    pre.log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(&logger), Some(1));
    logger.tracker.close();
    logger.tracker.wait().await;
    let keys = [request_count_key(GROUP, DEPLOYMENT).unwrap()];
    let held = logger.service.shared_counts(&keys).await;
    assert!(matches!(held, SharedCounts::Values(counts) if counts == [Some(1)]));
    logger.tracker.reopen();
    finish(&logger, outcome, logged("acompletion", DEPLOYMENT, 1)).await;
    assert_eq!(in_flight(&logger), Some(0));
    logger.tracker.close();
    logger.tracker.wait().await;
    let released = logger.service.shared_counts(&keys).await;
    assert!(matches!(released, SharedCounts::Values(counts) if counts == [Some(0)]));
}

#[tokio::test]
async fn least_busy_redis_failure_leaves_the_local_count_usable() {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let logger = least_busy(&strategy_config("least-busy", &settings));
    redis.set_down(true);
    hooks(&logger, true).log_pre_api_call(&routed(ROUTED));
    logger.tracker.close();
    logger.tracker.wait().await;
    assert_eq!(in_flight(&logger), Some(1));
    finish(
        &logger,
        Outcome::AsyncFailure,
        logged("acompletion", DEPLOYMENT, 1),
    )
    .await;
    assert_eq!(in_flight(&logger), Some(0));
}

// Hold the shared queue until the attempt has already returned. A release must wait behind its pre-call.
#[rstest]
#[case::success(Outcome::AsyncSuccess)]
#[case::failure(Outcome::AsyncFailure)]
#[case::sync_success(Outcome::SyncSuccess)]
#[case::sync_failure(Outcome::SyncFailure)]
#[tokio::test]
async fn least_busy_redis_release_waits_for_the_queued_increment(#[case] outcome: Outcome) {
    let redis = FakeRedis::try_start().await.unwrap();
    let settings = format!("  redis_host: 127.0.0.1\n  redis_port: {}\n", redis.port());
    let state = loaded_state(&strategy_config("least-busy", &settings), &BTreeMap::new());
    let mut loggers = SelectorLoggers::of_server(&state);
    loggers.register(&mut state.shared.callbacks.write().unwrap());
    let logger = loggers.least_busy.as_ref().unwrap();
    let keys = [request_count_key(GROUP, DEPLOYMENT).unwrap()];
    let hold = Arc::new(Notify::new());
    let before = logger
        .writes
        .lock()
        .unwrap()
        .insert(keys[0].clone(), Arc::clone(&hold));
    assert!(before.is_none());
    InputHooks::of_server(&state).log_pre_api_call(&routed(ROUTED));
    assert_eq!(in_flight(logger), Some(1));
    let mut release = Box::pin(finish(
        logger,
        outcome,
        logged("acompletion", DEPLOYMENT, 1),
    ));
    let pending = release.as_mut().now_or_never().is_none();
    assert_eq!(
        pending,
        matches!(outcome, Outcome::AsyncSuccess | Outcome::AsyncFailure)
    );
    assert_eq!(in_flight(logger), Some(0));
    let delayed = logger.service.shared_counts(&keys).await;
    assert!(matches!(delayed, SharedCounts::Values(counts) if counts == [None]));
    hold.notify_one();
    if pending {
        release.await;
    }
    drain_tasks(&state).await;
    let released = logger.service.shared_counts(&keys).await;
    assert!(matches!(released, SharedCounts::Values(counts) if counts == [Some(0)]));
    assert!(logger.writes.lock().unwrap().is_empty());
}
