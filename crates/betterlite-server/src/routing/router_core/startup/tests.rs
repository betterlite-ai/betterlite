#![cfg(test)]

use std::collections::BTreeMap;
use std::ptr::from_ref;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_cache::dual_cache::CacheOptions;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::Object as PromptObject;
use betterlite_prompts::cache_accounting::dialect::ModelFacts as _;
use betterlite_prompts::cache_defaults::chat::{RouterProjection, messages_with_defaults};
use betterlite_prompts::cache_defaults::{CacheFacts as _, CachePolicy};
use betterlite_prompts::message_content::Message;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::io_token_reservations::clock::minute_label;
use betterlite_router::io_token_reservations::error::{IoChannel, IoPreCallError};
use betterlite_router::io_token_reservations::limits::{IoDeployment, IoLimits, minute_keys};
use betterlite_router::io_token_reservations::reservation::read_reservation;
use betterlite_router::model_rate_limits::error::{ModelRateLimitError, RateLimitChannel};
use betterlite_router::model_rate_limits::keys::cache_keys;
use betterlite_router::prompt_affinity::cache::PinCache as _;
use betterlite_router::prompt_affinity::json::messages_json;
use betterlite_router::prompt_affinity::prefix::prompt_caching_cache_key;
use betterlite_router::prompt_affinity::service::{FilterRequest, SuccessEvent};
use betterlite_router::router_core::services::RouteServices as _;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_state_store::test_support::FakeRedis;
use betterlite_router::routing_value_store::{
    RouteIncrement, RouteKey, RouteValue, RoutingValueStore, StoreRead,
};
use betterlite_router::static_eligibility::rpm::{RpmCounts, RpmUsage};
use betterlite_router::usage_routing::window::window_keys;
use betterlite_tokenizer::reservation::RequestBody;
use chrono::Utc;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use serde_json::Number;

use super::startup_services;
use crate::routing::prompt_affinity::DualCachePins;
use crate::routing::prompt_affinity::facts;
use crate::routing::router_core::RouterServices;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const FLAG_ENV: &str = "LITELLM_ENABLE_ANTHROPIC_PROMPT_CACHING";
const RAW_MESSAGES: &str = r#"[{"role":"user","content":"hello"}]"#;
const PINNED_MESSAGES: &str = r#"[{"role":"system","content":"be brief"},{"role":"user","content":"why is the sky blue","cache_control":{"type":"ephemeral"}}]"#;
const AFFINITY_SOURCE: &str = "model_list: []
litellm_settings:
  anthropic_prompt_caching_ttl: 1h
  model_alias_map:
    claude-alias: claude-sonnet-4-5
router_settings:
  optional_pre_call_checks: [prompt_caching]
";

fn load_with(source: &str, environment: &BTreeMap<String, String>) -> Config {
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap()
}

pub(crate) fn state_with(source: &str, environment: &BTreeMap<String, String>) -> ServerState {
    let config = load_with(source, environment);
    let executor = chat_executor(&config, environment, StdRng::seed_from_u64(1)).unwrap();
    let shared_state = Arc::new(
        shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            environment.clone(),
        )
        .unwrap(),
    );
    ServerState::new(&config, Arc::new(executor), shared_state)
}

pub(crate) fn config_source(checks: &[&str]) -> String {
    let joined = checks.join(", ");
    format!("model_list: []\nrouter_settings:\n  optional_pre_call_checks: [{joined}]\n")
}

fn pin(model_id: &str) -> Json {
    Json::Object(IndexMap::from([(
        "model_id".to_owned(),
        Json::Text(model_id.to_owned()),
    )]))
}

fn deployment(model: &str, id: &str) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert(String::from("model"), Json::Text(model.to_owned()));
    let mut info = JsonObject::new();
    info.insert(String::from("id"), Json::Text(id.to_owned()));
    DeploymentSpec::new(
        String::from("g"),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

pub(crate) fn limit_deployment(field: &str, limit: i64) -> DeploymentSpec {
    let mut params = JsonObject::new();
    params.insert(
        String::from("model"),
        Json::Text(String::from("openai/gpt-4o")),
    );
    params.insert(field.to_owned(), Json::Number(Number::from(limit)));
    let mut info = JsonObject::new();
    info.insert(String::from("id"), Json::Text(String::from("dep-a")));
    DeploymentSpec::new(
        String::from("g"),
        params,
        info,
        JsonObject::new(),
        String::new,
    )
    .unwrap()
}

fn local_counter(local: &RoutingValueStore, key: &str) -> Option<i64> {
    let parsed = RouteKey::parse(key).unwrap();
    match local.get(&parsed).unwrap() {
        StoreRead::Value(RouteValue::Counter(value)) => Some(value),
        StoreRead::Value(
            RouteValue::Spend(_)
            | RouteValue::Pin(_)
            | RouteValue::SchedulerTuple(_)
            | RouteValue::Members(_),
        )
        | StoreRead::Missing => None,
    }
}

fn prompt_body(prompt: &str) -> RequestBody {
    let mut request = RequestBody::new();
    request.insert(String::from("prompt"), Json::Text(String::from(prompt)));
    request
}

fn itpm_counter(local: &RoutingValueStore, limit: i64, before: &str, after: &str) -> Option<i64> {
    let deployment = IoDeployment {
        model_id: Some("dep-a"),
        model: Some("openai/gpt-4o"),
        limits: IoLimits {
            itpm: Some(limit),
            otpm: None,
        },
    };
    [before, after].into_iter().find_map(|minute| {
        let keys = minute_keys(&deployment, minute)?;
        local_counter(local, &keys.itpm)
    })
}

#[rstest]
#[case::no_checks(&[], false, false)]
#[case::prompt_caching(&["prompt_caching"], true, false)]
#[case::model_rate_limits(&["enforce_model_rate_limits"], false, true)]
#[case::both_checks(&["prompt_caching", "enforce_model_rate_limits"], true, true)]
#[tokio::test]
async fn the_configured_optional_checks_are_built(
    #[case] checks: &[&str],
    #[case] prompt_caching: bool,
    #[case] model_rate_limits: bool,
) {
    let state = state_with(&config_source(checks), &BTreeMap::new());
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    assert_eq!(services.prompt_affinity().is_some(), prompt_caching);
    assert_eq!(services.model_rate_limits().is_some(), model_rate_limits);
}

#[tokio::test]
async fn a_state_without_a_runtime_builds_no_model_rate_limit_check() {
    let source = config_source(&["prompt_caching", "enforce_model_rate_limits"]);
    let mut state = state_with(&source, &BTreeMap::new());
    assert!(state.token_limits.is_some());
    assert!(
        startup_services(
            &state,
            &state.config,
            state.token_limits.as_ref(),
            &state.shared.cache
        )
        .unwrap()
        .model_rate_limits()
        .is_some()
    );
    state.token_limits = None;
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    assert!(services.prompt_affinity().is_some());
    assert!(services.model_rate_limits().is_none());
}

#[tokio::test]
async fn the_scheduler_is_the_queue_the_route_reads() {
    let state = state_with(&config_source(&[]), &BTreeMap::new());
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let queue = services.scheduler().unwrap();
    let route_queue = services.request_scheduler().unwrap();
    assert_eq!(from_ref(route_queue), Arc::as_ptr(&queue));
    let again = services.scheduler().unwrap();
    assert!(Arc::ptr_eq(&queue, &again));
}

#[rstest]
#[case::without_override(false)]
#[case::with_override(true)]
#[tokio::test]
async fn the_prompt_caching_check_writes_its_pins_to_the_shared_cache(
    #[case] override_tokens: bool,
) {
    let environment = if override_tokens {
        BTreeMap::from([(
            String::from("MINIMUM_PROMPT_CACHE_TOKEN_COUNT"),
            String::from("1"),
        )])
    } else {
        BTreeMap::new()
    };
    let state = state_with(&config_source(&["prompt_caching"]), &environment);
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let messages: Vec<Json> = serde_json::from_str(PINNED_MESSAGES).unwrap();
    services
        .prompt_affinity()
        .unwrap()
        .record_success(&SuccessEvent {
            call_type: "completion",
            model: "claude-sonnet-4-5",
            messages: Some(messages.as_slice()),
            model_id: Some("dep-a"),
        })
        .await
        .unwrap();
    let truncator = Base64Truncator::new(64).unwrap();
    let key = prompt_caching_cache_key(Some(&messages), None, &truncator)
        .unwrap()
        .unwrap();
    let stored = state.shared.cache.async_get_cache(&key, false).await;
    let expected = override_tokens.then(|| pin("dep-a"));
    assert_eq!(stored, expected);
}

#[rstest]
#[case::unset(None, false)]
#[case::lowercase_true(Some("true"), true)]
#[case::uppercase_true(Some("TRUE"), true)]
#[case::title_case_true(Some("True"), true)]
#[case::false_text(Some("false"), false)]
#[case::numeric(Some("1"), false)]
#[case::padded(Some(" true"), false)]
fn cache_policy_reads_the_prompt_caching_flag(#[case] value: Option<&str>, #[case] expected: bool) {
    let environment = value
        .map(|text| BTreeMap::from([(FLAG_ENV.to_owned(), text.to_owned())]))
        .unwrap_or_default();
    let config = load_with("model_list: []\n", &BTreeMap::new());
    assert_eq!(
        facts::cache_policy(&config, &environment).global_enabled,
        expected
    );
}

#[rstest]
#[case::unset("", None)]
#[case::five_minutes("5m", Some("5m"))]
#[case::one_hour("1h", Some("1h"))]
#[case::unrecognized("2h", None)]
fn cache_policy_reads_the_ttl_from_config(#[case] setting: &str, #[case] expected: Option<&str>) {
    let source = if setting.is_empty() {
        String::from("model_list: []\n")
    } else {
        format!("litellm_settings:\n  anthropic_prompt_caching_ttl: {setting}\n")
    };
    let config = load_with(&source, &BTreeMap::new());
    let policy = facts::cache_policy(&config, &BTreeMap::new());
    assert_eq!(policy.ttl, expected);
}

#[test]
fn the_facts_read_supports_prompt_caching_from_the_cost_map() {
    let facts = facts::bundled_facts().unwrap();
    assert!(facts.supports_prompt_caching("claude-sonnet-4-5", "anthropic"));
    assert!(facts.supports_prompt_caching("anthropic/claude-sonnet-4-5", "anthropic"));
    assert!(!facts.supports_prompt_caching("azure/computer-use-preview", "azure"));
    assert!(!facts.supports_prompt_caching("no-such-model", "anthropic"));
}

#[test]
fn the_facts_read_the_provider_and_breakpoint_flag_from_the_cost_map() {
    let facts = facts::bundled_facts().unwrap();
    assert_eq!(
        facts.provider("anthropic/claude-sonnet-4-5"),
        Some(String::from("anthropic"))
    );
    assert_eq!(
        facts.provider("claude-sonnet-4-5"),
        Some(String::from("anthropic"))
    );
    assert_eq!(
        facts.provider("openrouter/anthropic/claude-sonnet-4.5"),
        Some(String::from("openrouter"))
    );
    assert_eq!(facts.provider("custom/model"), None);
    assert_eq!(facts.cache_breakpoint_flag("gpt-6-astra"), Some(true));
    assert_eq!(facts.cache_breakpoint_flag("claude-sonnet-4-5"), None);
    assert_eq!(facts.cache_breakpoint_flag("no-such-model"), None);
}

fn affinity_state() -> ServerState {
    let environment = BTreeMap::from([
        (FLAG_ENV.to_owned(), String::from("TRUE")),
        (
            String::from("MINIMUM_PROMPT_CACHE_TOKEN_COUNT"),
            String::from("1"),
        ),
    ]);
    state_with(AFFINITY_SOURCE, &environment)
}

fn affinity_injected(
    messages: &[Message],
    alias_map: &BTreeMap<String, String>,
    model_facts: &facts::CatalogCacheFacts,
    request_kwargs: &PromptObject,
) -> Vec<Message> {
    let models = vec![String::from("claude-alias")];
    messages_with_defaults(
        &RouterProjection {
            messages,
            models: models.as_slice(),
            tools: None,
            enable_prompt_caching: Some(false),
            request_kwargs,
            alias_map,
            policy: CachePolicy {
                global_enabled: true,
                ttl: Some("1h"),
            },
        },
        model_facts,
    )
}

async fn affinity_selected(
    services: &RouterServices,
    pool: &[DeploymentSpec],
    messages: &[Message],
    request_kwargs: &PromptObject,
) -> Option<String> {
    let selected = services
        .prompt_affinity()
        .unwrap()
        .filter_deployments(&FilterRequest {
            model: "claude-alias",
            deployments: pool,
            messages: Some(messages),
            request_kwargs: Some(request_kwargs),
            priority_group: false,
            target_order: None,
        })
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    selected[0].id().map(str::to_owned)
}

#[tokio::test]
async fn the_prompt_affinity_reads_the_cache_flag_ttl_and_alias_map() {
    let state = affinity_state();
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let messages: Vec<Message> = serde_json::from_str(RAW_MESSAGES).unwrap();
    let expected_facts = facts::bundled_facts().unwrap();
    let alias_map = BTreeMap::from([(
        String::from("claude-alias"),
        String::from("claude-sonnet-4-5"),
    )]);
    let request_kwargs = PromptObject::new();
    let injected = affinity_injected(&messages, &alias_map, &expected_facts, &request_kwargs);
    assert_ne!(injected, messages);
    let injected_json = messages_json(&injected);
    let truncator = Base64Truncator::new(64).unwrap();
    let key = prompt_caching_cache_key(Some(injected_json.as_slice()), None, &truncator)
        .unwrap()
        .unwrap();
    let pins = DualCachePins {
        cache: Arc::clone(&state.shared.cache),
    };
    pins.store(&key, &pin("dep-a")).await;
    let pool = vec![
        deployment("claude-alias", "dep-a"),
        deployment("claude-alias", "dep-b"),
    ];
    let selected_id = affinity_selected(&services, &pool, &messages, &request_kwargs).await;
    assert_eq!(selected_id, Some(String::from("dep-a")));
}

#[tokio::test]
async fn the_model_rate_limit_check_counts_in_the_runtime_store() {
    let state = state_with(
        &config_source(&["enforce_model_rate_limits"]),
        &BTreeMap::new(),
    );
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let check = services.model_rate_limits().unwrap();
    let deployment = limit_deployment("rpm", 1);
    let before = minute_label(SystemTime::now());
    check
        .pre_call_check(&deployment)
        .expect("the first request fits");
    let after = minute_label(SystemTime::now());
    let local = &state.token_limits.as_ref().unwrap().local;
    let counted = [before.as_str(), after.as_str()].into_iter().any(|minute| {
        let keys = cache_keys(&deployment, minute);
        local_counter(local, &keys.rpm) == Some(1)
    });
    assert!(counted);
    let error = check
        .pre_call_check(&deployment)
        .expect_err("the second request exceeds rpm");
    let ModelRateLimitError::Exceeded(exceeded) = error else {
        panic!("expected a rate limit, got {error:?}");
    };
    assert_eq!(exceeded.channel, RateLimitChannel::Rpm);
}

#[tokio::test]
async fn the_model_rate_limit_check_reserves_io_tokens_through_the_runtime() {
    let state = state_with(
        &config_source(&["enforce_model_rate_limits"]),
        &BTreeMap::new(),
    );
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let check = services.model_rate_limits().unwrap();
    let deployment = limit_deployment("itpm", 1_000_000);
    let mut request = prompt_body("this is a moderately long prompt that reserves several tokens");
    let before = minute_label(SystemTime::now());
    check
        .async_pre_call_check(&deployment, &mut request)
        .await
        .expect("the reservation fits");
    let after = minute_label(SystemTime::now());
    let runtime = state.token_limits.as_ref().unwrap();
    let counted =
        itpm_counter(&runtime.io.local, 1_000_000, &before, &after).is_some_and(|value| value > 1);
    assert!(counted);
}

#[tokio::test]
async fn the_model_rate_limit_check_accumulates_io_reservations_across_requests() {
    let state = state_with(
        &config_source(&["enforce_model_rate_limits"]),
        &BTreeMap::new(),
    );
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let check = services.model_rate_limits().unwrap();
    let deployment = limit_deployment("itpm", 3);
    let mut first = prompt_body("hello world");
    check
        .async_pre_call_check(&deployment, &mut first)
        .await
        .expect("the first request fits");
    let mut second = prompt_body("hello world");
    let error = check
        .async_pre_call_check(&deployment, &mut second)
        .await
        .expect_err("the second request exceeds itpm");
    let ModelRateLimitError::IoToken(IoPreCallError::RateLimit(exceeded)) = error else {
        panic!("expected an itpm rate limit, got {error:?}");
    };
    assert_eq!(exceeded.channel, IoChannel::Itpm);
}

#[tokio::test]
async fn the_model_rate_limit_check_refunds_sync_io_reservations() {
    let state = state_with(
        &config_source(&["enforce_model_rate_limits"]),
        &BTreeMap::new(),
    );
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let check = services.model_rate_limits().unwrap();
    let deployment = limit_deployment("itpm", 3);
    let mut request = prompt_body("hello world");
    let before = minute_label(SystemTime::now());
    check
        .async_pre_call_check(&deployment, &mut request)
        .await
        .expect("the reservation fits");
    check.log_failure_event(&mut request);
    let after = minute_label(SystemTime::now());
    let local = &state.token_limits.as_ref().unwrap().io.local;
    assert_eq!(itpm_counter(local, 3, &before, &after), Some(0));
    assert_eq!(read_reservation(&request), None);
}

#[tokio::test]
async fn the_model_rate_limit_check_refunds_async_io_reservations() {
    let state = state_with(
        &config_source(&["enforce_model_rate_limits"]),
        &BTreeMap::new(),
    );
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let check = services.model_rate_limits().unwrap();
    let deployment = limit_deployment("itpm", 3);
    let mut request = prompt_body("hello world");
    let before = minute_label(SystemTime::now());
    check
        .async_pre_call_check(&deployment, &mut request)
        .await
        .expect("the reservation fits");
    check.async_log_failure_event(&mut request).await;
    let after = minute_label(SystemTime::now());
    let local = &state.token_limits.as_ref().unwrap().io.local;
    assert_eq!(itpm_counter(local, 3, &before, &after), Some(0));
    assert_eq!(read_reservation(&request), None);
}

async fn seed_remote_tpm(
    remote: &RoutingStateStore,
    deployment: &DeploymentSpec,
    now: SystemTime,
    by: i64,
) {
    let key = RouteKey::parse(&cache_keys(deployment, &minute_label(now)).tpm).unwrap();
    remote
        .increment(&key, &RouteIncrement::Counter(by), None)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_model_rate_limit_check_reads_the_runtimes_shared_store() {
    let redis = FakeRedis::try_start().await.unwrap();
    let source = format!(
        "model_list: []\nrouter_settings:\n  redis_host: 127.0.0.1\n  redis_port: {}\n  optional_pre_call_checks: [enforce_model_rate_limits]\n",
        redis.port()
    );
    let state = state_with(&source, &BTreeMap::new());
    let runtime = state.token_limits.as_ref().unwrap();
    let remote = runtime.io.remote.as_ref().unwrap();
    let deployment = limit_deployment("tpm", 5);
    let now = SystemTime::now();
    seed_remote_tpm(remote, &deployment, now, 5).await;
    seed_remote_tpm(
        remote,
        &deployment,
        now.checked_add(Duration::from_secs(60)).unwrap(),
        5,
    )
    .await;
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    let error = services
        .model_rate_limits()
        .unwrap()
        .async_pre_call_check(&deployment, &mut RequestBody::new())
        .await
        .expect_err("the shared tpm count reaches the limit");
    let ModelRateLimitError::Exceeded(exceeded) = error else {
        panic!("expected a rate limit, got {error:?}");
    };
    assert_eq!(exceeded.channel, RateLimitChannel::Tpm);
}

#[tokio::test]
async fn the_route_services_read_the_runtimes_request_counter() {
    let mut state = state_with("model_list: []\n", &BTreeMap::new());
    let runtime = state.token_limits.as_ref().unwrap();
    runtime
        .counters
        .write("dep-a", 3, Some(Duration::from_secs(60)));
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    assert_eq!(
        services.rpm_counts("dep-a", "g"),
        RpmUsage::Counted(RpmCounts {
            local: 3,
            window: 0
        })
    );
    assert_eq!(
        services.rpm_counts("dep-b", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
    state.token_limits = None;
    let without_runtime = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    assert_eq!(
        without_runtime.rpm_counts("dep-a", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
}

#[tokio::test]
async fn the_route_services_read_the_group_window_from_the_router_cache() {
    let state = state_with("model_list: []\n", &BTreeMap::new());
    let now = Utc::now();
    let window = Json::Object(IndexMap::from([(
        "dep-a".to_owned(),
        Json::Number(Number::from(4_i64)),
    )]));
    let next = now
        .checked_add_signed(chrono::TimeDelta::minutes(1))
        .unwrap();
    let (_tokens, this_minute) = window_keys("g", now);
    let (_next_tokens, next_minute) = window_keys("g", next);
    let cache = &state.shared.cache;
    cache.set_cache(&this_minute, &window, CacheOptions::default());
    cache.set_cache(&next_minute, &window, CacheOptions::default());
    let services = startup_services(
        &state,
        &state.config,
        state.token_limits.as_ref(),
        &state.shared.cache,
    )
    .unwrap();
    assert_eq!(
        services.rpm_counts("dep-a", "g"),
        RpmUsage::Counted(RpmCounts {
            local: 0,
            window: 4
        })
    );
    assert_eq!(
        services.rpm_counts("dep-b", "g"),
        RpmUsage::Counted(RpmCounts::default())
    );
    assert_eq!(
        services.rpm_counts("dep-a", "other"),
        RpmUsage::Counted(RpmCounts::default())
    );
}
