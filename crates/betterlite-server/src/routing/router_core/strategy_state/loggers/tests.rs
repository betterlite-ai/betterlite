#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_models::decisions::Json;
use betterlite_router::cost_routing::keys::minute_label;
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::{WindowCounters, WindowUsage};
use betterlite_router::latency_observations::samples::{LatencySamples, MinuteUsage};
use betterlite_router::least_busy::identity::request_count_key;
use betterlite_router::routing_value_store::{RouteKey, RouteValue, StoreRead};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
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
use super::selectors::{registration_order, usage_ttl};
use super::usage::{UsageLogger, UsageV2Logger};
use super::{COST_NAME, LATENCY_NAME, LEAST_BUSY_NAME, SelectorLoggers, USAGE_NAME, USAGE_V2_NAME};
use crate::app::inference::router_completion::tests::startup::loaded_state;
use crate::app::tests::started_state;
use crate::routing::least_busy::build;
use crate::routing::prompt_affinity::tests::{cache_at, clock, payload};
use crate::routing::router_core::rpm::windows::CacheWindows;
use crate::routing::router_core::strategy_state::StrategyState;
use crate::routing::router_core::strategy_state::tests::{
    fixed_minute, groups, names, strategy_config,
};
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
fn logged(call_type: &str, deployment: &str, seconds: i64) -> Arc<LoggerEvent> {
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
    let loggers = SelectorLoggers {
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
    pre_call.log_pre_api_call(&routed(ROUTED)).await;
    pre_call.log_pre_api_call(&routed(ROUTED)).await;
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
    hooks(&logger, true).log_pre_api_call(&routed(ROUTED)).await;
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
#[tokio::test]
async fn least_busy_pre_call_without_a_deployment_counts_nothing(#[case] request: &str) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    hooks(&logger, true)
        .log_pre_api_call(&routed(request))
        .await;
    assert_eq!(in_flight(&logger), None);
}

// Logging.pre_call reads litellm.input_callback per call, so an unlisted selector counts nothing
#[rstest]
#[case::listed(true, Some(1))]
#[case::unlisted(false, None)]
#[tokio::test]
async fn input_hooks_count_only_a_listed_least_busy_selector(
    #[case] listed: bool,
    #[case] expected: Option<i64>,
) {
    let logger = least_busy(&strategy_config("least-busy", ""));
    hooks(&logger, listed)
        .log_pre_api_call(&routed(ROUTED))
        .await;
    assert_eq!(in_flight(&logger), expected);
}

// the in-flight counts exist under simple-shuffle too, so a later switch to least-busy counts through the same hooks
#[tokio::test]
async fn input_hooks_count_from_a_server_started_under_simple_shuffle() {
    let config = strategy_config("simple-shuffle", "");
    let state = loaded_state(&config, &BTreeMap::new());
    let pre_call = InputHooks::of_server(&state);
    let logger = pre_call.least_busy.as_ref().map(Arc::clone).unwrap();
    pre_call.log_pre_api_call(&routed(ROUTED)).await;
    assert_eq!(in_flight(&logger), None);
    let loggers = SelectorLoggers {
        least_busy: Some(Arc::clone(&logger)),
        latency: None,
        usage: None,
        usage_v2: None,
        cost: None,
        order: vec![RoutingStrategy::LeastBusy],
    };
    loggers.register(&mut state.shared.callbacks.write().unwrap());
    pre_call.log_pre_api_call(&routed(ROUTED)).await;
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
#[tokio::test]
async fn latency_failure_penalizes_only_a_timeout(#[case] error: &str, #[case] expected: Vec<f64>) {
    let logger = latency();
    let mut failed = (*excluded(&logged("acompletion", DEPLOYMENT, 1_i64))).clone();
    let mut failed_payload = (*failed.payload).clone();
    failed_payload.error_information = Some(serde_json::from_str(error).unwrap());
    failed.payload = Arc::new(failed_payload);
    logger
        .async_log_failure_event(Arc::new(failed))
        .await
        .unwrap();
    assert_eq!(recorded(&logger).latency, expected);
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
    assert_eq!(usage_ttl(&config, &BTreeMap::new()).unwrap(), expected);
}

const NOT_SECONDS: &str = "router_settings.routing_groups.0.routing_strategy_args.ttl must be a whole number of seconds, not negative";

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
fn usage_ttl_resolves_the_group_ttl(
    #[case] ttl: &str,
    #[case] variable: &str,
    #[case] expected: i64,
) {
    let environment = BTreeMap::from([("USAGE_TTL".to_owned(), variable.to_owned())]);
    let config = strategy_config("simple-shuffle", &TTL_GROUP.replace("GIVEN", ttl));
    assert_eq!(usage_ttl(&config, &environment).unwrap(), expected);
}

// RoutingArgs(**routing_strategy_args) raises in Router.__init__ on a ttl that isn't whole seconds, so startup stops
#[rstest]
#[case::missing_variable(
    "os.environ/ABSENT_TTL",
    "router_settings.routing_groups.0.routing_strategy_args.ttl reads the environment variable ABSENT_TTL, which is not set"
)]
#[case::variable_not_a_number(
    "os.environ/USAGE_TTL",
    "environment variable USAGE_TTL must be a number"
)]
#[case::negative_variable("os.environ/NEGATIVE_TTL", NOT_SECONDS)]
#[case::negative_number("-1", NOT_SECONDS)]
#[case::fraction("1.5", NOT_SECONDS)]
#[case::word("soon", NOT_SECONDS)]
#[case::flag("true", NOT_SECONDS)]
#[case::list("[5]", NOT_SECONDS)]
fn usage_ttl_refuses_a_ttl_that_is_not_seconds(#[case] ttl: &str, #[case] message: &str) {
    let environment = BTreeMap::from([
        ("USAGE_TTL".to_owned(), "soon".to_owned()),
        ("NEGATIVE_TTL".to_owned(), "-3".to_owned()),
    ]);
    let config = strategy_config("simple-shuffle", &TTL_GROUP.replace("GIVEN", ttl));
    let error = usage_ttl(&config, &environment).unwrap_err();
    assert_eq!(error.to_string(), message);
}

// a group of another strategy keeps its args unread, and a later usage group's ttl is still checked under its own index
#[rstest]
#[case::later_seconds("7", Ok(7_i64))]
#[case::later_word(
    "soon",
    Err(
        "router_settings.routing_groups.1.routing_strategy_args.ttl must be a whole number of seconds, not negative"
    )
)]
fn usage_ttl_skips_the_args_of_other_groups(
    #[case] ttl: &str,
    #[case] expected: Result<i64, &str>,
) {
    let latency = "    - group_name: pool-latency\n      models: [chat]\n      routing_strategy: latency-based-routing\n      routing_strategy_args:\n        ttl: soon\n";
    let later = TTL_GROUP
        .replace("GIVEN", ttl)
        .replace("  routing_groups:\n", latency);
    let listed = format!("  routing_groups:\n{later}");
    let config = strategy_config("simple-shuffle", &listed);
    let read = usage_ttl(&config, &BTreeMap::new()).map_err(|error| error.to_string());
    assert_eq!(read, expected.map_err(str::to_owned));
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
    let loggers = SelectorLoggers {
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
    let event = excluded(&logged(call_type, DEPLOYMENT, 1_i64));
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
#[case::lar1("lar1", None, false)]
#[case::provider_budget("provider-budget-routing", None, false)]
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
