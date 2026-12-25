#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::credential::safe_hash_api_key;
use betterlite_auth::session_budget::settings::{DEFAULT_TTL_SECONDS, TTL_VARIABLE};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache, Ttl};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis_fixture::server::RedisFixture;
use rust_decimal::Decimal;

mod concurrency;
mod keys;
mod ports;
mod principal;
mod support;
mod tool_call_callers;

use self::support::{
    BUDGET_AGENT, ClosedGate, FREE_AGENT, HALF_BUDGET_AGENT, INVALID_BUDGET_AGENT,
    NULL_BUDGET_AGENT, auth_fields, environment, hooks_for, key_auth, logger_event, memory_usage,
    raw_set, redis_cache, redis_spend, redis_with, registry, request, session_agent,
    session_request, success_call_with, success_call_without_params,
};
use super::SessionHooks;
use crate::guardrails::callback_caps::errors::{ProxyHookError, is_client_error};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback, RequestHooks,
    StreamingHooks,
};
use crate::guardrails::hook_execution::sensitive_route::SensitiveRouting as _;

fn pre_call_only_overrides() -> HookOverrides {
    HookOverrides {
        apply_guardrail: false,
        filter_listed_models: false,
        request: RequestHooks {
            pre_call: true,
            moderation: false,
        },
        post_call: PostCallHooks {
            success: false,
            failure: false,
        },
        headers: HeaderHooks {
            response_headers: false,
            accepts_call_info: false,
        },
        streaming: StreamingHooks {
            chunk: false,
            iterator: false,
        },
    }
}

fn spend_key(session_id: &str) -> String {
    format!("{{session_budget:{session_id}}}:spend")
}

fn routing_key(tenant: &str, session_id: &str) -> String {
    format!("{{sensitive_route_v2:{tenant}:{session_id}}}:model")
}

fn keyed_routing_key(api_key: &str, session_id: &str) -> String {
    let normalized = safe_hash_api_key(api_key);
    let digest = hash_token(&format!("sensitive-routing-key:{normalized}"));
    format!("{{sensitive_route_v2:key:{digest}:{session_id}}}:model")
}

fn model_of(data: &JsonMap) -> Option<&str> {
    data.get("model").and_then(JsonValue::as_str)
}

fn metadata_of(data: &JsonMap) -> &JsonMap {
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("the routing metadata");
    };
    metadata
}

fn assert_applied(data: &JsonMap) {
    assert_eq!(
        metadata_of(data).get("sensitive_data_routing_applied"),
        Some(&JsonValue::Bool(true))
    );
}

fn assert_expiry(ttl: Ttl, max: f64) {
    let Ttl::Expiry(seconds) = ttl else {
        panic!("a memory expiry ttl");
    };
    assert!(seconds > 0.0_f64 && seconds <= max);
}

fn assert_rate_limited(error: &ProxyHookError, expected_message: &str) {
    assert!(is_client_error(error));
    let ProxyHookError::Proxy(exception) = error else {
        panic!("a 429 proxy exception");
    };
    assert_eq!(exception.message, expected_message);
    assert_eq!(exception.error_type, "throttling_error");
    assert_eq!(exception.code, "429");
    assert_eq!(exception.openai_code.as_deref(), Some("429"));
    assert_eq!(exception.param, None);
    assert!(exception.headers.is_empty());
    assert!(exception.provider_specific_fields.is_empty());
}

async fn pre_call_passes(callback: &dyn ProxyCallback, auth: &UserAPIKeyAuth, data: &mut JsonMap) {
    let outcome = callback
        .pre_call(auth, data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the passing pre-call");
    assert_eq!(outcome, PreCallReturn::Unchanged);
}

async fn budget_rejection(
    hooks: &SessionHooks,
    auth: &UserAPIKeyAuth,
    data: &mut JsonMap,
) -> ProxyHookError {
    hooks
        .session_budget
        .pre_call(auth, data, HookCallType::Known(CallType::Completion))
        .await
        .expect_err("the session budget rejection")
}

async fn assert_budget_rejected(
    hooks: &SessionHooks,
    auth: &UserAPIKeyAuth,
    session_id: &str,
    expected_message: &str,
) {
    let mut data = session_request(session_id);
    let before = data.clone();
    let error = budget_rejection(hooks, auth, &mut data).await;
    assert_eq!(data, before);
    assert_rate_limited(&error, expected_message);
}

async fn charge_params(hooks: &SessionHooks, cost: &str, litellm_params: &str) {
    hooks
        .session_budget
        .async_log_success_call(logger_event(cost), success_call_with(litellm_params))
        .await
        .expect("the success callback log");
}

async fn charge(hooks: &SessionHooks, cost: &str, session_id: &str, agent_id: &str) {
    let litellm_params =
        format!(r#"{{"metadata":{{"session_id":"{session_id}","agent_id":"{agent_id}"}}}}"#);
    charge_params(hooks, cost, &litellm_params).await;
}

async fn assert_no_spend(hooks: &SessionHooks, session_id: &str) {
    let key = spend_key(session_id);
    let cache = &hooks.session_budget.handler.cache.cache;
    assert_eq!(cache.async_get_cache(&key, true).await, None);
    assert_eq!(
        cache.async_get_ttl(&key).await.expect("the memory ttl"),
        None
    );
}

async fn assert_memory_text(cache: &Arc<DualCache<LocalMemoryOps>>, key: &str, expected: &str) {
    assert_eq!(
        cache.async_get_cache(key, true).await,
        Some(Json::Text(expected.to_owned()))
    );
}

async fn assert_memory_ttl(cache: &Arc<DualCache<LocalMemoryOps>>, key: &str, expected: Ttl) {
    assert_eq!(
        cache.async_get_ttl(key).await.expect("the memory ttl"),
        Some(expected)
    );
}

async fn route_session(
    hooks: &SessionHooks,
    session_id: &str,
    model: &str,
    auth: Option<&UserAPIKeyAuth>,
) {
    hooks
        .sensitive_routing
        .set_session_routing(session_id, model, auth, Some("pii"))
        .await;
}

fn agent_hooks(
    agents: &[&str],
    environment: Arc<dyn EnvironmentLookup>,
) -> (Arc<DualCache<LocalMemoryOps>>, SessionHooks) {
    let cache = memory_usage();
    let hooks = hooks_for(
        &cache,
        &registry(agents),
        environment,
        SensitiveRoutingSettings::default(),
    );
    (cache, hooks)
}

fn attach_hooks(
    cache: &Arc<DualCache<LocalMemoryOps>>,
    redis: &Arc<RedisCache>,
    ttl: Option<&str>,
    settings: SensitiveRoutingSettings,
) -> SessionHooks {
    cache.attach_redis_cache(Some(Arc::clone(redis)), None);
    let env = ttl.map_or_else(
        || environment(&[]),
        |value| environment(&[(TTL_VARIABLE, value)]),
    );
    hooks_for(cache, &registry(&[BUDGET_AGENT]), env, settings)
}

fn ttl_for(raw: Option<&str>) -> Duration {
    let env = raw.map_or_else(
        || environment(&[]),
        |value| environment(&[(TTL_VARIABLE, value)]),
    );
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], env);
    hooks.session_budget.handler.ttl
}

#[test]
fn session_hooks_callbacks_declare_names_and_overrides() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let budget: &dyn ProxyCallback = hooks.session_budget.as_ref();
    let logger: &dyn CallbackLogger = hooks.session_budget.as_ref();
    let routing: &dyn ProxyCallback = hooks.sensitive_routing.as_ref();
    let expected = pre_call_only_overrides();
    assert_eq!(budget.class_name(), "_PROXY_MaxBudgetPerSessionHandler");
    assert_eq!(routing.class_name(), "_PROXY_SensitiveDataRoutingHandler");
    assert_eq!(logger.callback_name(), "_PROXY_MaxBudgetPerSessionHandler");
    assert!(logger.reads_call_details());
    assert_eq!(budget.overrides(), expected);
    assert_eq!(routing.overrides(), expected);
    assert!(!budget.is_base_logger());
    assert!(!budget.enforces_request_content());
    assert!(!budget.use_native_lifecycle_hooks());
    assert!(budget.guardrail().is_none());
    assert!(!routing.is_base_logger());
    assert!(!routing.enforces_request_content());
    assert!(!routing.use_native_lifecycle_hooks());
    assert!(routing.guardrail().is_none());
}

#[tokio::test]
async fn session_hooks_budget_rejects_session_over_agent_budget() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT, FREE_AGENT], environment(&[]));
    let auth = session_agent("agent-1");
    let mut first = session_request("session-1");
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut first).await;
    charge(&hooks, "1.25", "session-1", "agent-1").await;
    let key = spend_key("session-1");
    assert_memory_text(&cache, &key, "1.25").await;
    assert_memory_ttl(&cache, &key, Ttl::Expiry(3600.0_f64)).await;
    assert_budget_rejected(
        &hooks,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.2500, max_budget_per_session: $1.00.",
    )
    .await;
    let mut other = session_request("session-2");
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut other).await;
    let free = session_agent("agent-free");
    let mut free_session = session_request("session-1");
    pre_call_passes(hooks.session_budget.as_ref(), &free, &mut free_session).await;
}

#[tokio::test]
async fn session_hooks_budget_rejects_at_the_budget_and_passes_below() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT, HALF_BUDGET_AGENT], environment(&[]));
    let full = session_agent("agent-1");
    charge(&hooks, "0.99", "session-1", "agent-1").await;
    let mut below = session_request("session-1");
    pre_call_passes(hooks.session_budget.as_ref(), &full, &mut below).await;
    charge(&hooks, "0.01", "session-1", "agent-1").await;
    assert_budget_rejected(
        &hooks,
        &full,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.0000, max_budget_per_session: $1.00.",
    )
    .await;
    let half = session_agent("agent-half");
    charge(&hooks, "0.74", "session-2", "agent-half").await;
    let mut half_below = session_request("session-2");
    pre_call_passes(hooks.session_budget.as_ref(), &half, &mut half_below).await;
    charge(&hooks, "0.01", "session-2", "agent-half").await;
    assert_budget_rejected(
        &hooks,
        &half,
        "session-2",
        "Session budget exceeded for session session-2. Current spend: $0.7500, max_budget_per_session: $0.75.",
    )
    .await;
}

#[tokio::test]
async fn session_hooks_budget_accumulates_successful_costs() {
    let (cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = session_agent("agent-1");
    charge(&hooks, "0.4", "session-1", "agent-1").await;
    let key = spend_key("session-1");
    assert_memory_text(&cache, &key, "0.4").await;
    charge(&hooks, "0.6", "session-1", "agent-1").await;
    assert_memory_text(&cache, &key, "1.0").await;
    assert_budget_rejected(
        &hooks,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.0000, max_budget_per_session: $1.00.",
    )
    .await;
}

#[tokio::test]
async fn session_hooks_budget_logger_skips_nonpositive_and_unbudgeted_costs() {
    let (_cache, hooks) = agent_hooks(
        &[BUDGET_AGENT, FREE_AGENT, NULL_BUDGET_AGENT],
        environment(&[]),
    );
    charge(&hooks, "0", "session-1", "agent-1").await;
    charge(&hooks, "-0.5", "session-2", "agent-1").await;
    charge(&hooks, "1.25", "session-3", "agent-free").await;
    charge(&hooks, "1.25", "session-4", "agent-null").await;
    assert_no_spend(&hooks, "session-1").await;
    assert_no_spend(&hooks, "session-2").await;
    assert_no_spend(&hooks, "session-3").await;
    assert_no_spend(&hooks, "session-4").await;
}

#[tokio::test]
async fn session_hooks_budget_logger_skips_incomplete_metadata() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    hooks
        .session_budget
        .async_log_success_call(logger_event("1.25"), success_call_without_params())
        .await
        .expect("the success callback log");
    hooks
        .session_budget
        .async_log_success_call(logger_event("1.25"), success_call_with("[]"))
        .await
        .expect("the success callback log");
    hooks
        .session_budget
        .async_log_success_call(
            logger_event("1.25"),
            success_call_with(r#"{"metadata":"oops"}"#),
        )
        .await
        .expect("the success callback log");
    charge_params(&hooks, "1.25", r#"{"metadata":{"session_id":"session-1"}}"#).await;
    charge_params(&hooks, "1.25", r#"{"metadata":{"agent_id":"agent-1"}}"#).await;
    charge(&hooks, "1.25", "session-1", "agent-missing").await;
    assert_no_spend(&hooks, "session-1").await;
}

#[tokio::test]
async fn session_hooks_budget_pre_call_invalid_budget_names_the_agent() {
    let (_cache, hooks) = agent_hooks(&[INVALID_BUDGET_AGENT], environment(&[]));
    let invalid = session_agent("agent-invalid");
    let mut data = session_request("session-1");
    let before = data.clone();
    let error = budget_rejection(&hooks, &invalid, &mut data).await;
    assert_eq!(data, before);
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 500_u16,
            detail: "agent agent-invalid has a max_budget_per_session that is not a number"
                .to_owned(),
        }
    );
    assert!(!is_client_error(&error));
}

#[tokio::test]
async fn session_hooks_budget_pre_call_passes_without_enforceable_budget() {
    let (_cache, hooks) = agent_hooks(
        &[BUDGET_AGENT, NULL_BUDGET_AGENT, FREE_AGENT],
        environment(&[]),
    );
    let keyless = auth_fields(&[]);
    let mut null_budget = session_request("session-1");
    pre_call_passes(
        hooks.session_budget.as_ref(),
        &session_agent("agent-null"),
        &mut null_budget,
    )
    .await;
    let mut free = session_request("session-1");
    pre_call_passes(
        hooks.session_budget.as_ref(),
        &session_agent("agent-free"),
        &mut free,
    )
    .await;
    let mut unknown = session_request("session-1");
    pre_call_passes(
        hooks.session_budget.as_ref(),
        &session_agent("agent-unknown"),
        &mut unknown,
    )
    .await;
    let mut no_agent = session_request("session-1");
    pre_call_passes(hooks.session_budget.as_ref(), &keyless, &mut no_agent).await;
    let mut no_session = request(r#"{"model":"gpt-4o"}"#);
    pre_call_passes(
        hooks.session_budget.as_ref(),
        &session_agent("agent-1"),
        &mut no_session,
    )
    .await;
}

#[tokio::test]
async fn session_hooks_budget_pre_call_reads_litellm_metadata_while_charging_ignores_it() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = session_agent("agent-1");
    charge(&hooks, "1.00", "session-1", "agent-1").await;
    let mut blocked =
        request(r#"{"model":"gpt-4o","litellm_metadata":{"session_id":"session-1"}}"#);
    let error = budget_rejection(&hooks, &auth, &mut blocked).await;
    assert_rate_limited(
        &error,
        "Session budget exceeded for session session-1. Current spend: $1.0000, max_budget_per_session: $1.00.",
    );
    let mut other = request(r#"{"model":"gpt-4o","litellm_metadata":{"session_id":"session-2"}}"#);
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut other).await;
    charge_params(
        &hooks,
        "1.25",
        r#"{"litellm_metadata":{"session_id":"session-2","agent_id":"agent-1"}}"#,
    )
    .await;
    assert_no_spend(&hooks, "session-2").await;
}

#[test]
fn session_hooks_budget_ttl_comes_from_environment_with_defaults() {
    let default_ttl = Duration::from_secs(DEFAULT_TTL_SECONDS);
    assert_eq!(ttl_for(None), default_ttl);
    assert_eq!(ttl_for(Some("")), default_ttl);
    assert_eq!(ttl_for(Some("soon")), default_ttl);
    assert_eq!(ttl_for(Some("-1")), default_ttl);
    assert_eq!(ttl_for(Some("42")), Duration::from_secs(42));
    assert_eq!(ttl_for(Some(" 42 ")), Duration::from_secs(42));
    assert_eq!(ttl_for(Some("0")), Duration::ZERO);
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    assert!(hooks.session_budget.handler.script.is_none());
}

#[tokio::test]
async fn session_hooks_budget_increments_the_redis_counter() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(
        &cache,
        &redis,
        Some("42"),
        SensitiveRoutingSettings::default(),
    );
    assert!(hooks.session_budget.handler.script.is_some());
    assert_eq!(hooks.session_budget.handler.ttl, Duration::from_secs(42));
    let auth = session_agent("agent-1");
    let mut first = session_request("session-1");
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut first).await;
    charge(&hooks, "0.75", "session-1", "agent-1").await;
    let key = spend_key("session-1");
    assert_eq!(
        redis_spend(&redis, &key).await,
        Some(Decimal::new(75_i64, 2_u32))
    );
    let seconds = redis
        .async_get_ttl(&key)
        .await
        .expect("the redis ttl")
        .expect("a ttl");
    assert!(seconds > 0_i64 && seconds <= 42_i64);
    assert_eq!(cache.async_get_cache(&key, true).await, None);
    charge(&hooks, "0.25", "session-1", "agent-1").await;
    assert_eq!(redis_spend(&redis, &key).await, Some(Decimal::ONE));
}

#[tokio::test]
async fn session_hooks_budget_rejects_from_the_redis_spend() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let auth = session_agent("agent-1");
    charge(&hooks, "1.00", "session-1", "agent-1").await;
    assert_budget_rejected(
        &hooks,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.0000, max_budget_per_session: $1.00.",
    )
    .await;
    let mut other = session_request("session-2");
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut other).await;
}

#[tokio::test]
async fn session_hooks_budget_reads_redis_spend_from_a_fresh_instance() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let first_cache = memory_usage();
    let first = attach_hooks(
        &first_cache,
        &redis,
        None,
        SensitiveRoutingSettings::default(),
    );
    let auth = session_agent("agent-1");
    charge(&first, "1.25", "session-1", "agent-1").await;
    let fresh_cache = memory_usage();
    let fresh = attach_hooks(
        &fresh_cache,
        &redis,
        None,
        SensitiveRoutingSettings::default(),
    );
    assert_budget_rejected(
        &fresh,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.2500, max_budget_per_session: $1.00.",
    )
    .await;
    let mut other = session_request("session-2");
    pre_call_passes(fresh.session_budget.as_ref(), &auth, &mut other).await;
}

#[tokio::test]
async fn session_hooks_budget_falls_back_to_memory_when_redis_script_fails() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let key = spend_key("session-1");
    let _seeded = redis
        .values
        .async_set_cache(Some(key.as_str()), "not-a-number", None, false)
        .await
        .expect("the bad spend seed");
    charge(&hooks, "1.25", "session-1", "agent-1").await;
    assert_memory_text(&cache, &key, "1.25").await;
    assert_memory_ttl(&cache, &key, Ttl::Expiry(3600.0_f64)).await;
    let auth = session_agent("agent-1");
    assert_budget_rejected(
        &hooks,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.2500, max_budget_per_session: $1.00.",
    )
    .await;
}

#[tokio::test]
async fn session_hooks_budget_falls_back_to_memory_when_breaker_is_open() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let closed = redis_with(&fixture, Arc::new(ClosedGate)).await;
    let open = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(
        &cache,
        &closed,
        Some("42"),
        SensitiveRoutingSettings::default(),
    );
    assert!(hooks.session_budget.handler.script.is_some());
    let auth = session_agent("agent-1");
    let mut first = session_request("session-1");
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut first).await;
    charge(&hooks, "1.25", "session-1", "agent-1").await;
    let key = spend_key("session-1");
    assert_memory_text(&cache, &key, "1.25").await;
    assert_memory_ttl(&cache, &key, Ttl::Expiry(42.0_f64)).await;
    assert_eq!(redis_spend(&open, &key).await, None);
    assert_budget_rejected(
        &hooks,
        &auth,
        "session-1",
        "Session budget exceeded for session session-1. Current spend: $1.2500, max_budget_per_session: $1.00.",
    )
    .await;
}

#[tokio::test]
async fn session_hooks_budget_redis_missing_key_ignores_memory_spend() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let key = spend_key("session-1");
    let stored = Json::Text("\"1.25\"".to_owned());
    let options = CacheOptions {
        ttl: Some(3600.0_f64),
        local_only: true,
        refresh_ttl: false,
    };
    cache.async_set_cache(&key, &stored, options).await;
    let auth = session_agent("agent-1");
    let mut data = session_request("session-1");
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut data).await;
    assert_eq!(redis_spend(&redis, &key).await, None);
}

#[tokio::test]
async fn session_hooks_sticky_reroute_changes_only_that_session() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = key_auth("sk-first");
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let mut routed = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("routed-model"));
    assert_applied(&routed);
    let metadata = metadata_of(&routed);
    assert_eq!(
        metadata
            .get("sensitive_data_routing_original_model")
            .and_then(JsonValue::as_str),
        Some("gpt-4o")
    );
    assert_eq!(
        metadata.get("session_id").and_then(JsonValue::as_str),
        Some("session-1")
    );
    let mut other = session_request("session-2");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut other).await;
    assert_eq!(model_of(&other), Some("gpt-4o"));
    assert_eq!(
        metadata_of(&other).get("sensitive_data_routing_applied"),
        None
    );
    let other_auth = key_auth("sk-second");
    let mut other_key = session_request("session-1");
    pre_call_passes(
        hooks.sensitive_routing.as_ref(),
        &other_auth,
        &mut other_key,
    )
    .await;
    assert_eq!(model_of(&other_key), Some("gpt-4o"));
}

#[tokio::test]
async fn session_hooks_sensitive_routing_creates_metadata_and_records_original() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = key_auth("sk-first");
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let mut created =
        request(r#"{"model":"gpt-4o","litellm_session_id":"session-1","metadata":null}"#);
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut created).await;
    assert_eq!(model_of(&created), Some("routed-model"));
    assert_applied(&created);
    let metadata = metadata_of(&created);
    assert_eq!(
        metadata
            .get("sensitive_data_routing_original_model")
            .and_then(JsonValue::as_str),
        Some("gpt-4o")
    );
}

#[tokio::test]
async fn session_hooks_sensitive_routing_rejects_non_object_metadata() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = key_auth("sk-first");
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let mut rejected =
        request(r#"{"model":"gpt-4o","litellm_session_id":"session-1","metadata":"oops"}"#);
    let before = rejected.clone();
    let error = hooks
        .sensitive_routing
        .pre_call(
            &auth,
            &mut rejected,
            HookCallType::Known(CallType::Completion),
        )
        .await
        .expect_err("the non-object metadata");
    assert_eq!(rejected, before);
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 500_u16,
            detail: "metadata must be a JSON object to record the sensitive data routing override"
                .to_owned(),
        }
    );
    let mut already = request(r#"{"model":"routed-model","metadata":{"session_id":"session-1"}}"#);
    let before_already = already.clone();
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut already).await;
    assert_eq!(already, before_already);
}

#[tokio::test]
async fn session_hooks_sensitive_routing_without_session_changes_nothing() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = key_auth("sk-first");
    route_session(&hooks, "session-1", "routed-model", Some(&auth)).await;
    let mut data = request(r#"{"model":"gpt-4o","metadata":{}}"#);
    let before = data.clone();
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut data).await;
    assert_eq!(data, before);
}

#[tokio::test]
async fn session_hooks_sensitive_routing_scopes_sessions_by_principal() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let routing: &dyn ProxyCallback = hooks.sensitive_routing.as_ref();
    let claims = auth_fields(&[
        ("user_id", "user-1"),
        ("team_id", "team-1"),
        ("org_id", "org-1"),
    ]);
    route_session(&hooks, "session-1", "claim-model", Some(&claims)).await;
    let mut same = session_request("session-1");
    pre_call_passes(routing, &claims, &mut same).await;
    assert_eq!(model_of(&same), Some("claim-model"));
    let partial = auth_fields(&[("user_id", "user-1")]);
    let mut partial_call = session_request("session-1");
    pre_call_passes(routing, &partial, &mut partial_call).await;
    assert_eq!(model_of(&partial_call), Some("gpt-4o"));
    let keyed = key_auth("sk-first");
    let mut keyed_call = session_request("session-1");
    pre_call_passes(routing, &keyed, &mut keyed_call).await;
    assert_eq!(model_of(&keyed_call), Some("gpt-4o"));
    route_session(&hooks, "session-2", "default-model", None).await;
    let anonymous = auth_fields(&[]);
    let mut default_call = session_request("session-2");
    pre_call_passes(routing, &anonymous, &mut default_call).await;
    assert_eq!(model_of(&default_call), Some("default-model"));
    let mut claim_on_default = session_request("session-2");
    pre_call_passes(routing, &claims, &mut claim_on_default).await;
    assert_eq!(model_of(&claim_on_default), Some("gpt-4o"));
}

#[tokio::test]
async fn session_hooks_sensitive_routing_prefers_the_hashed_key_over_claims() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let keyed_claims = auth_fields(&[("api_key", "sk-first"), ("user_id", "user-1")]);
    route_session(&hooks, "session-4", "key-first-model", Some(&keyed_claims)).await;
    let keyed = key_auth("sk-first");
    let mut keyed_call = session_request("session-4");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &keyed, &mut keyed_call).await;
    assert_eq!(model_of(&keyed_call), Some("key-first-model"));
    let claims = auth_fields(&[("user_id", "user-1")]);
    let mut claims_call = session_request("session-4");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &claims, &mut claims_call).await;
    assert_eq!(model_of(&claims_call), Some("gpt-4o"));
    let other_key = key_auth("sk-second");
    let mut other_call = session_request("session-4");
    pre_call_passes(
        hooks.sensitive_routing.as_ref(),
        &other_key,
        &mut other_call,
    )
    .await;
    assert_eq!(model_of(&other_call), Some("gpt-4o"));
}

#[tokio::test]
async fn session_hooks_sensitive_routing_uses_settings_ttl_for_memory_entries() {
    let cache = memory_usage();
    let hooks = hooks_for(
        &cache,
        &registry(&[BUDGET_AGENT]),
        environment(&[]),
        SensitiveRoutingSettings {
            ttl_seconds: 77_u64,
        },
    );
    assert_eq!(hooks.sensitive_routing.handler.ttl_seconds, 77_u64);
    route_session(&hooks, "session-1", "staged-model", None).await;
    let key = routing_key("default", "session-1");
    assert_memory_text(&cache, &key, "staged-model").await;
    assert_memory_ttl(&cache, &key, Ttl::Expiry(77.0_f64)).await;
    let anonymous = auth_fields(&[]);
    let mut data = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &anonymous, &mut data).await;
    assert_eq!(model_of(&data), Some("staged-model"));
}

#[test]
fn session_hooks_sensitive_routing_defaults_ttl_to_3600() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    assert_eq!(hooks.sensitive_routing.handler.ttl_seconds, 3600_u64);
}

#[tokio::test]
async fn session_hooks_sensitive_routing_writes_redis_and_memory() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let auth = key_auth("sk-first");
    route_session(&hooks, "session-1", "redis-model", Some(&auth)).await;
    let key = keyed_routing_key("sk-first", "session-1");
    assert_eq!(
        redis.async_get_cache(&key).await.expect("the redis read"),
        Some(CachedValue::Text("redis-model".to_owned()))
    );
    let seconds = redis
        .async_get_ttl(&key)
        .await
        .expect("the redis ttl")
        .expect("a ttl");
    assert!(seconds > 0_i64 && seconds <= 3600_i64);
    assert_memory_text(&cache, &key, "redis-model").await;
    assert_memory_ttl(&cache, &key, Ttl::Expiry(3600.0_f64)).await;
}

#[tokio::test]
async fn session_hooks_sensitive_routing_reads_redis_from_a_fresh_instance() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let first_cache = memory_usage();
    let first = attach_hooks(
        &first_cache,
        &redis,
        None,
        SensitiveRoutingSettings::default(),
    );
    let auth = key_auth("sk-first");
    route_session(&first, "session-1", "redis-model", Some(&auth)).await;
    let fresh_cache = memory_usage();
    let fresh = attach_hooks(
        &fresh_cache,
        &redis,
        None,
        SensitiveRoutingSettings::default(),
    );
    let mut routed = session_request("session-1");
    pre_call_passes(fresh.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("redis-model"));
    assert_applied(&routed);
    let mut other = session_request("session-2");
    pre_call_passes(fresh.sensitive_routing.as_ref(), &auth, &mut other).await;
    assert_eq!(model_of(&other), Some("gpt-4o"));
}

#[tokio::test]
async fn session_hooks_sensitive_routing_backfills_memory_from_redis() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let first_cache = memory_usage();
    let first = attach_hooks(
        &first_cache,
        &redis,
        None,
        SensitiveRoutingSettings::default(),
    );
    let auth = key_auth("sk-first");
    route_session(&first, "session-1", "redis-model", Some(&auth)).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &redis, None, SensitiveRoutingSettings::default());
    let key = keyed_routing_key("sk-first", "session-1");
    let mut routed = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("redis-model"));
    assert_memory_text(&cache, &key, "redis-model").await;
    let ttl = cache
        .async_get_ttl(&key)
        .await
        .expect("the memory ttl")
        .expect("a memory ttl");
    assert_expiry(ttl, 3600.0_f64);
}

#[tokio::test]
async fn session_hooks_sensitive_routing_backfills_with_remaining_ttl() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(
        &cache,
        &redis,
        None,
        SensitiveRoutingSettings {
            ttl_seconds: 77_u64,
        },
    );
    let auth = key_auth("sk-first");
    let expiring = keyed_routing_key("sk-first", "session-1");
    let _seeded = redis
        .values
        .async_set_cache(
            Some(expiring.as_str()),
            "redis-model",
            Some(19.0_f64),
            false,
        )
        .await
        .expect("the expiring seed");
    let mut first = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut first).await;
    assert_eq!(model_of(&first), Some("redis-model"));
    let backfilled = cache
        .async_get_ttl(&expiring)
        .await
        .expect("the memory ttl")
        .expect("a backfilled ttl");
    assert_expiry(backfilled, 19.0_f64);
}

#[tokio::test]
async fn session_hooks_sensitive_routing_uses_settings_ttl_for_persistent_redis_hit() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(
        &cache,
        &redis,
        None,
        SensitiveRoutingSettings {
            ttl_seconds: 77_u64,
        },
    );
    let auth = key_auth("sk-first");
    let persistent = keyed_routing_key("sk-first", "session-2");
    raw_set(&fixture, &persistent, "\"no-ttl-model\"").await;
    let mut second = session_request("session-2");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut second).await;
    assert_eq!(model_of(&second), Some("no-ttl-model"));
    assert_memory_text(&cache, &persistent, "no-ttl-model").await;
    assert_memory_ttl(&cache, &persistent, Ttl::Expiry(77.0_f64)).await;
}

#[tokio::test]
async fn session_hooks_sensitive_routing_falls_back_to_memory_when_redis_fails() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let closed = redis_with(&fixture, Arc::new(ClosedGate)).await;
    let open = redis_cache(&fixture).await;
    let cache = memory_usage();
    let hooks = attach_hooks(&cache, &closed, None, SensitiveRoutingSettings::default());
    let auth = key_auth("sk-first");
    route_session(&hooks, "session-1", "memory-model", Some(&auth)).await;
    let key = keyed_routing_key("sk-first", "session-1");
    assert_memory_text(&cache, &key, "memory-model").await;
    assert_memory_ttl(&cache, &key, Ttl::Expiry(3600.0_f64)).await;
    assert_eq!(
        open.async_get_cache(&key).await.expect("the open read"),
        None
    );
    let mut routed = session_request("session-1");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut routed).await;
    assert_eq!(model_of(&routed), Some("memory-model"));
    let mut other = session_request("session-2");
    pre_call_passes(hooks.sensitive_routing.as_ref(), &auth, &mut other).await;
    assert_eq!(model_of(&other), Some("gpt-4o"));
}

#[tokio::test]
async fn session_hooks_budget_prefers_metadata_to_litellm_metadata() {
    let (_cache, hooks) = agent_hooks(&[BUDGET_AGENT], environment(&[]));
    let auth = session_agent("agent-1");
    charge(&hooks, "1.00", "spent", "agent-1").await;
    let mut allowed =
        request(r#"{"metadata":{"session_id":"open"},"litellm_metadata":{"session_id":"spent"}}"#);
    pre_call_passes(hooks.session_budget.as_ref(), &auth, &mut allowed).await;
    let mut denied =
        request(r#"{"metadata":{"session_id":"spent"},"litellm_metadata":{"session_id":"open"}}"#);
    let error = budget_rejection(&hooks, &auth, &mut denied).await;
    assert_rate_limited(
        &error,
        "Session budget exceeded for session spent. Current spend: $1.0000, max_budget_per_session: $1.00.",
    );
}
