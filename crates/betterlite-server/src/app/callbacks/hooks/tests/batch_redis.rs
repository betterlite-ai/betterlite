use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::configuration::cache::{Backend, Cache};
use betterlite_cache::handler::retrieve::ReplacedRead as _;
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_cache::types::call_type::CachingSupportedCallType;
use betterlite_config::loader::ConfigLoader;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis_fixture::server::RedisFixture;
use redis::cmd;

use super::{configured_hooks, start, state_with};
use crate::app::callbacks::hooks::batch_redis::BatchRedisHook;
use crate::app::inference::response_cache::Found;
use crate::app::inference::response_cache::step::{
    AttemptInput, CallTarget, ResponseCacheStep, epoch_now,
};
use crate::app::inference::response_cache::tests::{
    cache_over, chat_dict, deployment, memory_cache,
};
use crate::app::tests::started_state;
use crate::cache_routes::live::LiveCache;
use crate::guardrails::callback_caps::traits::ProxyCallback as _;
use crate::proxy_logging::state::CallbackEntry;
use crate::proxy_logging::v3_limiter::tests::support::{raw_connection, redis_cache};
use crate::routes::tests::{empty_config, state_for};
use crate::state::{ServerState, logging_wiring};

const NAMESPACE: &str = "litellm:hashed-token:acompletion";
const ACOMPLETION: HookCallType = HookCallType::Known(CallType::Acompletion);

fn hold(state: &ServerState, cache: Arc<Cache>) -> Arc<Cache> {
    *state
        .shared
        .response_cache
        .held
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(LiveCache {
        cache: Arc::clone(&cache),
        redis: RedisOverrides::default(),
    });
    cache
}

async fn redis_response_cache(fixture: &RedisFixture) -> Arc<Cache> {
    let redis = Arc::into_inner(redis_cache(fixture).await).unwrap();
    cache_over(Backend::Redis(Box::new(redis)), LiteLlmCacheType::Redis)
}

async fn seed_redis(fixture: &RedisFixture, key: &str, value: &str) {
    let mut connection = raw_connection(fixture).await;
    cmd("SET")
        .arg(key)
        .arg(value)
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
}

fn caller() -> UserAPIKeyAuth {
    let token = JsonData::String("hashed-token".to_owned());
    let fields = BTreeMap::from([("api_key".to_owned(), token)]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn request() -> JsonMap {
    serde_json::from_str(r#"{"model":"gpt","metadata":{}}"#).unwrap()
}

fn answer(text: &str) -> CacheValue {
    CacheValue::Object(BTreeMap::from([(
        "answer".to_owned(),
        CacheValue::Text(text.to_owned()),
    )]))
}

// the user_api_key_cache memory tier, which the hook warms
fn remembered(state: &ServerState, key: &str) -> Option<CacheValue> {
    let memory = state.shared.auth_cache.in_memory_cache_for("");
    memory.get_cache(key).unwrap()
}

// how long each namespace key lives after `started`, since the memory tier stores absolute expiries
fn warmed_lifetimes(state: &ServerState, started: f64) -> Vec<f64> {
    let memory = state.shared.auth_cache.in_memory_cache_for("");
    let entries = memory.ttl_entries().unwrap();
    // float_arithmetic is denied; a fused multiply-add computes expiry - started
    entries
        .into_iter()
        .filter(|(key, _)| key.starts_with(NAMESPACE))
        .map(|(_, expiry)| started.mul_add(-1.0_f64, expiry))
        .collect()
}

// a chat call whose preset cache key is one only the auth cache memory holds
fn keyed_chat() -> JsonMap {
    let body = r#"{"model":"cached-group","messages":[],"caching":true,"cache_key":"preset-key"}"#;
    serde_json::from_str(body).unwrap()
}

// the response cache step's lookup for one chat call, as the chat route runs it
async fn step_lookup(state: &ServerState) -> Found {
    let step = ResponseCacheStep::new(state).unwrap();
    let deployment = deployment();
    let data = keyed_chat();
    let input = AttemptInput {
        call_type: CachingSupportedCallType::Acompletion,
        target: CallTarget::Routed(&deployment),
        data: &data,
        logging: None,
    };
    let mut attempt = step.begin(input).unwrap();
    attempt.found().await
}

// the hook built over a memory response cache, its first pre-call run, and a chat answer held only in the auth cache memory
async fn remembered_chat(state: &ServerState) -> Arc<BatchRedisHook> {
    hold(state, memory_cache());
    let hook = BatchRedisHook::build(state);
    hook.pre_call(&caller(), &mut request(), ACOMPLETION)
        .await
        .unwrap();
    let memory = state.shared.auth_cache.in_memory_cache_for("");
    memory
        .set_cache("preset-key", chat_dict("remembered"), Some(60.0_f64))
        .unwrap();
    hook
}

#[tokio::test]
async fn configured_builds_one_batch_redis_hook_for_the_name() {
    let state = state_with(
        "litellm_settings:\n  callbacks: [batch_redis_requests, prometheus, batch_redis_requests]\n",
    );
    let hooks = configured_hooks(&state).await.unwrap();
    let [(first, listed), (middle, metrics), (second, again)] = hooks.as_slice() else {
        panic!("both positions of the name get the hook");
    };
    assert_eq!(middle, "prometheus");
    assert_eq!(metrics.class_name(), "PrometheusLogger");
    assert_eq!([first, second], ["batch_redis_requests"; 2]);
    assert!(Arc::ptr_eq(listed, again));
    assert_eq!(listed.class_name(), "_PROXY_BatchRedisRequests");
}

#[tokio::test]
async fn startup_puts_the_hook_where_its_name_is_listed() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  callbacks: [batch_redis_requests]\n")
    .unwrap();
    let state = started_state(&config).await;
    start(&state).await.unwrap();
    // clippy counts a borrowed named guard as held across the await even after drop()
    let listed = state
        .shared
        .proxy_logging
        .callbacks
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|entry| match entry {
            CallbackEntry::Built(callback) => callback.class_name() == "_PROXY_BatchRedisRequests",
            CallbackEntry::Named(_) => false,
        });
    assert!(listed);
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
}

#[tokio::test]
async fn pre_call_warms_the_namespace_keys_from_redis_and_names_the_namespace() {
    let fixture = RedisFixture::start().await.unwrap();
    seed_redis(&fixture, &format!("{NAMESPACE}:one"), r#"{"answer":"one"}"#).await;
    seed_redis(&fixture, &format!("{NAMESPACE}:two"), r#"{"answer":"two"}"#).await;
    seed_redis(
        &fixture,
        "litellm:other:acompletion:three",
        r#"{"answer":"x"}"#,
    )
    .await;
    let state = state_for(&empty_config());
    hold(&state, redis_response_cache(&fixture).await);
    let hook = BatchRedisHook::build(&state);
    let mut data = request();
    let started = epoch_now();
    hook.pre_call(&caller(), &mut data, ACOMPLETION)
        .await
        .unwrap();
    let one = remembered(&state, &format!("{NAMESPACE}:one"));
    assert_eq!(one, Some(answer("one")));
    let two = remembered(&state, &format!("{NAMESPACE}:two"));
    assert_eq!(two, Some(answer("two")));
    assert_eq!(remembered(&state, "litellm:other:acompletion:three"), None);
    assert_eq!(data["metadata"]["redis_namespace"], NAMESPACE);
    let lifetimes = warmed_lifetimes(&state, started);
    assert_eq!(lifetimes.len(), 2);
    let a_minute = 59.0_f64..=61.0_f64;
    assert!(lifetimes.iter().all(|lifetime| a_minute.contains(lifetime)));
}

#[tokio::test]
async fn a_remembered_namespace_key_skips_the_redis_scan() {
    let fixture = RedisFixture::start().await.unwrap();
    seed_redis(&fixture, &format!("{NAMESPACE}:one"), r#"{"answer":"one"}"#).await;
    let state = state_for(&empty_config());
    hold(&state, redis_response_cache(&fixture).await);
    let memory = state.shared.auth_cache.in_memory_cache_for("");
    let seen = format!("{NAMESPACE}:seen");
    memory
        .set_cache(&seen, answer("seen"), Some(60.0_f64))
        .unwrap();
    let hook = BatchRedisHook::build(&state);
    let mut data = request();
    hook.pre_call(&caller(), &mut data, ACOMPLETION)
        .await
        .unwrap();
    assert_eq!(remembered(&state, &format!("{NAMESPACE}:one")), None);
    assert_eq!(data["metadata"]["redis_namespace"], NAMESPACE);
}

#[tokio::test]
async fn a_memory_response_cache_is_not_scanned_and_still_names_the_namespace() {
    let state = state_for(&empty_config());
    hold(&state, memory_cache());
    let hook = BatchRedisHook::build(&state);
    let mut data = request();
    let started = epoch_now();
    hook.pre_call(&caller(), &mut data, ACOMPLETION)
        .await
        .unwrap();
    assert_eq!(data["metadata"]["redis_namespace"], NAMESPACE);
    assert!(warmed_lifetimes(&state, started).is_empty());
}

#[tokio::test]
async fn the_replaced_read_misses_before_a_pre_call_then_reads_memory_before_redis() {
    let fixture = RedisFixture::start().await.unwrap();
    seed_redis(&fixture, "stored-key", r#"{"answer":"redis"}"#).await;
    let state = state_for(&empty_config());
    hold(&state, redis_response_cache(&fixture).await);
    let hook = BatchRedisHook::build(&state);
    assert_eq!(hook.read("stored-key", None).await, None);
    hook.pre_call(&caller(), &mut request(), ACOMPLETION)
        .await
        .unwrap();
    let memory = state.shared.auth_cache.in_memory_cache_for("");
    memory
        .set_cache("memory-key", answer("memory"), Some(60.0_f64))
        .unwrap();
    assert_eq!(hook.read("memory-key", None).await, Some(answer("memory")));
    assert_eq!(remembered(&state, "stored-key"), None);
    assert_eq!(hook.read("stored-key", None).await, Some(answer("redis")));
    assert_eq!(remembered(&state, "stored-key"), Some(answer("redis")));
}

#[tokio::test]
async fn the_step_lookup_serves_an_answer_only_the_auth_cache_memory_holds() {
    let state = state_for(&empty_config());
    let _hook = remembered_chat(&state).await;
    let Found::Hit { cache_key, .. } = step_lookup(&state).await else {
        panic!("the replaced read serves the answer the auth cache memory holds");
    };
    assert_eq!(cache_key.as_deref(), Some("preset-key"));
}

#[tokio::test]
async fn the_step_lookup_reads_a_cache_installed_after_the_hook_its_own_way() {
    let state = state_for(&empty_config());
    let _hook = remembered_chat(&state).await;
    hold(&state, memory_cache());
    assert!(matches!(step_lookup(&state).await, Found::Miss));
}

#[tokio::test]
async fn a_hook_built_before_any_response_cache_replaces_no_read() {
    let state = state_for(&empty_config());
    let _hook = BatchRedisHook::build(&state);
    let later = hold(&state, memory_cache());
    assert!(state.shared.response_cache.replaced_read(&later).is_none());
}
