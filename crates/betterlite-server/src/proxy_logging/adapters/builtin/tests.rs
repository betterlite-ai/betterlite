#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error;
use std::ptr::addr_eq;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::rejection_provider::{DeploymentSnapshot as _, ProviderResolution as _};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, Ttl};
use betterlite_config::loader::{ConfigLoader, EnvironmentLookup};
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_config::types::Config;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::{
    InvalidRateLimitHeader, ProxyRateLimitError, ProxyRateLimitErrorInit,
};
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::atomic_counter::value::CounterValueError;
use betterlite_rate_limit::limiter_records::CacheCounterValue;
use betterlite_rate_limit::session_iteration_limits::INCREMENT_ITERATIONS_SCRIPT;
use betterlite_rate_limit::session_iteration_limits::error::SessionIterationLimitError;
use betterlite_redact::structured::Payload;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis_fixture::server::RedisFixture;
use indexmap::IndexMap;
use redis::{Client, cmd};

use super::iterations::{iterations_error, iterations_request, iterations_ttl};
use super::{BuiltinHookInputs, BuiltinHooks, builtin_hooks};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback, RequestHooks,
    StreamingHooks,
};
use crate::proxy_logging::adapters::limiter::shared::CLASS_NAME as LIMITER_CLASS;
use crate::proxy_logging::adapters::prompt_cache::prompt_cache_hook;
use crate::proxy_logging::adapters::skills::skills_hook;
use crate::proxy_logging::session_hooks::router_ports::{
    HandleDeploymentSnapshot, HandleProviderResolution,
};
use crate::proxy_logging::session_hooks::{SessionHookInputs, session_hooks};
use crate::proxy_logging::startup::{self, PROXY_HOOKS};
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::callbacks;
use crate::proxy_logging::testing;
use crate::proxy_logging::v3_limiter::scripts::script_registrar;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_from_config;
use crate::routes::tests::{empty_config, state_for};
use crate::routing::routing_baselines::AutoRouterBaselineCache;

const CACHE_CONTROL_CLASS: &str = "_PROXY_CacheControlCheck";
const RESPONSES_ID_CLASS: &str = "ResponsesIDSecurity";
const SKILLS_CLASS: &str = "SkillsInjectionHook";
const ITERATIONS_CLASS: &str = "_PROXY_MaxIterationsHandler";
const BUDGET_CLASS: &str = "_PROXY_MaxBudgetPerSessionHandler";
const ROUTING_CLASS: &str = "_PROXY_SensitiveDataRoutingHandler";
const PROMPT_CACHE_CLASS: &str = "PromptCacheObserver";
const AUTO_ROUTER_CLASS: &str = "AutoRouterBaselineCache";
const EXPECTED_CLASSES: [&str; 8] = [
    LIMITER_CLASS,
    CACHE_CONTROL_CLASS,
    RESPONSES_ID_CLASS,
    SKILLS_CLASS,
    ITERATIONS_CLASS,
    BUDGET_CLASS,
    ROUTING_CLASS,
    PROMPT_CACHE_CLASS,
];
const NO_CACHE_REQUEST: &str = r#"{"model":"gpt-4o","cache":{"no-cache":true}}"#;
const NO_CACHE_DETAIL: &str =
    "Not allowed to set no-cache as a cache control. Contact admin to change permissions.";
const ROUTER_CONFIG: &str = r#"
model_list:
  - model_name: "chat"
    litellm_params:
      model: "openai/gpt-4o-mini"
      api_key: "sk-secret-router-key"
    model_info:
      id: "deployment-one"
  - model_name: "other"
    litellm_params:
      model: "openai/gpt-4o-mini"
    model_info:
      id: "deployment-two"
"#;
const EXPECTED_PRE_CALL_HOOKS: HookOverrides = HookOverrides {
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
};

struct NoHooks;

impl ServiceHooks for NoHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

struct OpenGate;

impl BreakerGate for OpenGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

fn memory_usage() -> Arc<DualCache<LocalMemoryOps>> {
    let memory = LocalMemoryOps::new(1_024_i64, Arc::new(|| 0.0_f64)).expect("the memory cache");
    Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1_000_usize,
            redis_delete_chunk_size: 1_000_usize,
        },
    ))
}

fn environment(pairs: &[(&str, &str)]) -> Arc<dyn EnvironmentLookup> {
    let mut values = BTreeMap::new();
    for &(name, value) in pairs {
        let _previous = values.insert(name.to_owned(), value.to_owned());
    }
    Arc::new(values)
}

fn empty_environment() -> Arc<dyn EnvironmentLookup> {
    let pairs: [(&str, &str); 0] = [];
    environment(&pairs)
}

fn registry(records: &[&str]) -> Arc<AgentRegistry> {
    let registry = AgentRegistry::default();
    for record in records {
        let agent: AgentResponse = serde_json::from_str(record).expect("the agent record");
        registry.register_agent(agent);
    }
    Arc::new(registry)
}

fn router_handle() -> Arc<RouterHandle> {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config: Config = ConfigLoader { lookup }
        .load(ROUTER_CONFIG)
        .expect("the router config loads");
    let handle = RouterHandle::default();
    assert!(handle.install(router_from_config(&config, false)));
    Arc::new(handle)
}

fn inputs_with(
    environment: Arc<dyn EnvironmentLookup>,
    agents: Arc<AgentRegistry>,
) -> BuiltinHookInputs {
    let usage_cache = memory_usage();
    let router = Arc::new(RouterHandle::default());
    let sessions = session_hooks(SessionHookInputs {
        usage_cache: Arc::clone(&usage_cache),
        router: Arc::clone(&router),
        agents: Arc::clone(&agents),
        environment: Arc::clone(&environment),
        sensitive_data_routing: SensitiveRoutingSettings::default(),
    });
    let state = state_for(&empty_config());
    let skills = skills_hook(&state);
    let prompt_cache = prompt_cache_hook(Arc::clone(&usage_cache));
    BuiltinHookInputs {
        autorouter_baseline_cache: AutoRouterBaselineCache(Arc::clone(&usage_cache)),
        usage_cache,
        router,
        agents,
        environment,
        session_hooks: sessions,
        skills_hook: skills,
        prompt_cache_hook: prompt_cache,
    }
}

fn builtin_inputs() -> BuiltinHookInputs {
    let empty_agents = Arc::new(AgentRegistry::default());
    inputs_with(empty_environment(), empty_agents)
}

fn auth(text: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(text).expect("the auth fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key auth")
}

fn request(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the request data")
}

fn entry_callback(hooks: &BuiltinHooks, name: &str) -> Arc<dyn ProxyCallback> {
    let cache = memory_usage();
    let entry = hooks.entries.get(name).expect("the hook entry");
    entry(&cache)
}

fn assert_pre_call_only(callback: &dyn ProxyCallback) {
    assert_eq!(callback.overrides(), EXPECTED_PRE_CALL_HOOKS);
    assert!(!callback.is_base_logger());
    assert!(!callback.enforces_request_content());
    assert!(!callback.use_native_lifecycle_hooks());
    assert!(callback.guardrail().is_none());
}

async fn assert_every_proxy_hook_registered(logging: &ProxyLogging, database: bool) {
    for (name, requires_database) in PROXY_HOOKS {
        assert_eq!(
            callbacks::get_proxy_hook(logging, name).is_some(),
            !requires_database || database,
            "{name}"
        );
    }
    let listed = callbacks::callbacks(logging).await;
    let classes: Vec<&str> = listed.iter().map(|hook| hook.class_name()).collect();
    let mut expected = EXPECTED_CLASSES.to_vec();
    if database {
        expected.push(AUTO_ROUTER_CLASS);
    }
    assert_eq!(classes, expected);
}

async fn redis_cache(fixture: &RedisFixture) -> Arc<RedisCache> {
    let url = serde_json::to_string(fixture.as_ref()).expect("the fixture url");
    let overrides: RedisOverrides =
        serde_json::from_str(&format!(r#"{{"url":{url}}}"#)).expect("the redis overrides");
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoHooks),
        gate: Arc::new(OpenGate),
    };
    let cache = connect(options, &BTreeMap::new())
        .await
        .expect("a connected cache");
    Arc::new(cache)
}

async fn redis_value(fixture: &RedisFixture, key: &str) -> String {
    let mut connection = Client::open(fixture.as_ref())
        .expect("the redis url")
        .get_multiplexed_async_connection()
        .await
        .expect("the raw connection");
    cmd("GET")
        .arg(key)
        .query_async::<Option<String>>(&mut connection)
        .await
        .expect("the raw get")
        .expect("the counted key")
}

fn port_pair(router: &Arc<RouterHandle>) -> (HandleProviderResolution, HandleDeploymentSnapshot) {
    let resolver = HandleProviderResolution {
        router: Arc::clone(router),
    };
    let snapshot = HandleDeploymentSnapshot {
        router: Arc::clone(router),
    };
    (resolver, snapshot)
}

#[tokio::test]
async fn builtin_init_callbacks_registers_every_proxy_hook_in_order() {
    let harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let hooks = builtin_hooks(builtin_inputs());
    harness
        .logging
        .install_builtin_hooks(hooks)
        .expect("the first install succeeds");
    startup::init_callbacks(&harness.logging, Vec::new()).expect("the callbacks register");
    assert_every_proxy_hook_registered(&harness.logging, false).await;
}

#[tokio::test]
async fn builtin_init_callbacks_registers_every_proxy_hook_with_a_database() {
    let mut harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let logging = Arc::get_mut(&mut harness.logging).expect("the harness owns its logging");
    logging.database_present = true;
    let hooks = builtin_hooks(builtin_inputs());
    harness
        .logging
        .install_builtin_hooks(hooks)
        .expect("the first install succeeds");
    startup::init_callbacks(&harness.logging, Vec::new()).expect("the callbacks register");
    assert_every_proxy_hook_registered(&harness.logging, true).await;
}

#[test]
fn builtin_second_install_fails_and_keeps_the_first() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let first = builtin_hooks(builtin_inputs());
    let first_skills = first
        .skills
        .as_ref()
        .map(Arc::clone)
        .expect("the built skills hook");
    harness
        .logging
        .install_builtin_hooks(first)
        .expect("the first install succeeds");
    let second = builtin_hooks(builtin_inputs());
    let error = harness
        .logging
        .install_builtin_hooks(second)
        .expect_err("the second install fails");
    let RegistryError::UnavailableAdapter { name } = error else {
        panic!("the error names the installed builtin hooks");
    };
    assert_eq!(name, "builtin_hooks");
    let installed = harness
        .logging
        .skills_hook()
        .expect("the first skills hook");
    assert!(addr_eq(Arc::as_ptr(&installed), Arc::as_ptr(&first_skills)));
}

#[test]
fn builtin_empty_hooks_answer_no_skills_routing_or_entries() {
    let hooks = BuiltinHooks {
        entries: BTreeMap::new(),
        loggers: Vec::new(),
        skills: None,
        routing: None,
    };
    assert!(hooks.skills.is_none());
    assert!(hooks.sensitive_routing().is_none());
    assert!(!hooks.entries.contains_key("cache_control_check"));
}

fn assert_every_entry_answers_the_same_arc(
    hooks: &BuiltinHooks,
    cache: &Arc<DualCache<LocalMemoryOps>>,
) {
    for name in [
        "cache_control_check",
        "responses_id_security",
        "litellm_skills",
        "max_iterations_limiter",
        "max_budget_per_session_limiter",
        "sensitive_data_routing",
        "prompt_cache_prediction",
        "autorouter_baseline_cache",
    ] {
        let entry = hooks.entries.get(name).expect("the hook entry");
        let first = entry(cache);
        let second = entry(cache);
        assert!(addr_eq(Arc::as_ptr(&first), Arc::as_ptr(&second)));
    }
}

#[test]
fn builtin_entry_closures_answer_the_same_arc_twice() {
    let hooks = builtin_hooks(builtin_inputs());
    let cache = memory_usage();
    assert_every_entry_answers_the_same_arc(&hooks, &cache);
    assert!(!hooks.entries.contains_key("parallel_request_limiter"));
    assert!(hooks.entries.contains_key("autorouter_baseline_cache"));
}

#[test]
fn builtin_autorouter_baseline_cache_is_an_inert_proxy_callback() {
    let hooks = builtin_hooks(builtin_inputs());
    let callback = entry_callback(&hooks, "autorouter_baseline_cache");
    assert_eq!(callback.class_name(), AUTO_ROUTER_CLASS);
    assert_eq!(callback.overrides(), HookOverrides::default());
    assert!(!callback.is_base_logger());
    assert!(!callback.enforces_request_content());
    assert!(!callback.use_native_lifecycle_hooks());
    assert!(callback.guardrail().is_none());
}

#[tokio::test]
async fn builtin_cache_control_check_rejects_a_no_cache_request_without_permission() {
    let hooks = builtin_hooks(builtin_inputs());
    let callback = entry_callback(&hooks, "cache_control_check");
    assert_eq!(callback.class_name(), CACHE_CONTROL_CLASS);
    assert_pre_call_only(callback.as_ref());
    let auth = auth(r#"{"api_key":"sk-test","allowed_cache_controls":["ttl"]}"#);
    let mut data = request(NO_CACHE_REQUEST);
    let before = data.clone();
    let error = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect_err("the forbidden cache control");
    assert_eq!(data, before);
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 403_u16,
            detail: String::from(NO_CACHE_DETAIL),
        }
    );
}

#[tokio::test]
async fn builtin_cache_control_check_passes_a_no_cache_request_with_permission() {
    let hooks = builtin_hooks(builtin_inputs());
    let callback = entry_callback(&hooks, "cache_control_check");
    let auth = auth(r#"{"api_key":"sk-test","allowed_cache_controls":["no-cache"]}"#);
    let mut data = request(NO_CACHE_REQUEST);
    let before = data.clone();
    let returned = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the permitted cache control");
    assert_eq!(returned, PreCallReturn::Unchanged);
    assert_eq!(data, before);
}

#[tokio::test]
async fn builtin_responses_id_security_leaves_the_responses_request_unchanged() {
    let hooks = builtin_hooks(builtin_inputs());
    let callback = entry_callback(&hooks, "responses_id_security");
    assert_eq!(callback.class_name(), RESPONSES_ID_CLASS);
    assert_eq!(callback.overrides(), HookOverrides::default());
    assert!(!callback.is_base_logger());
    assert!(!callback.enforces_request_content());
    assert!(!callback.use_native_lifecycle_hooks());
    assert!(callback.guardrail().is_none());
    let auth = auth(r#"{"api_key":"sk-test"}"#);
    let mut data =
        request(r#"{"model":"gpt-4o","previous_response_id":"resp_encrypted","input":"hi"}"#);
    let before = data.clone();
    let returned = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Responses))
        .await
        .expect("the inert response hook");
    assert_eq!(returned, PreCallReturn::Unchanged);
    assert_eq!(data, before);
}

#[tokio::test]
async fn builtin_max_iterations_limiter_rejects_over_the_key_max_iterations() {
    let hooks = builtin_hooks(builtin_inputs());
    let callback = entry_callback(&hooks, "max_iterations_limiter");
    assert_eq!(callback.class_name(), ITERATIONS_CLASS);
    assert_pre_call_only(callback.as_ref());
    let auth = auth(r#"{"api_key":"sk-test","metadata":{"max_iterations":1}}"#);
    let mut data = request(r#"{"model":"gpt-4o","metadata":{"session_id":"session-1"}}"#);
    let first = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the first call is under the limit");
    assert_eq!(first, PreCallReturn::Unchanged);
    let before = data.clone();
    let error = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect_err("the second call exceeds the limit");
    assert_eq!(data, before);
    let ProxyHookError::Proxy(exception) = error else {
        panic!("the over-limit call answers a proxy exception");
    };
    assert_eq!(
        exception.message,
        "Max iterations exceeded for session session-1. Current count: 2, max_iterations: 1."
    );
    assert_eq!(exception.error_type, "throttling_error");
    assert_eq!(exception.code, "429");
    assert_eq!(exception.openai_code.as_deref(), Some("429"));
    assert_eq!(exception.param, None);
    assert!(exception.headers.is_empty());
    assert!(exception.provider_specific_fields.is_empty());
}

#[tokio::test]
async fn builtin_max_iterations_limiter_rejects_over_the_agent_max_iterations() {
    let agents = registry(&[
        r#"{"agent_id":"agent-1","agent_name":"alpha","agent_card_params":{"model":"gpt-4o"},"litellm_params":{"max_iterations":1}}"#,
    ]);
    let hooks = builtin_hooks(inputs_with(empty_environment(), agents));
    let callback = entry_callback(&hooks, "max_iterations_limiter");
    let auth =
        auth(r#"{"api_key":"sk-test","agent_id":"agent-1","metadata":{"max_iterations":5}}"#);
    let mut data = request(r#"{"model":"gpt-4o","metadata":{"session_id":"agent-session"}}"#);
    let _first = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the first call is under the agent limit");
    let error = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect_err("the second call exceeds the agent limit");
    let ProxyHookError::Proxy(exception) = error else {
        panic!("the over-limit call answers a proxy exception");
    };
    assert_eq!(
        exception.message,
        "Max iterations exceeded for session agent-session. Current count: 2, max_iterations: 1."
    );
}

#[tokio::test]
async fn builtin_max_iterations_limiter_answers_an_invalid_key_limit_with_500() {
    let hooks = builtin_hooks(builtin_inputs());
    let callback = entry_callback(&hooks, "max_iterations_limiter");
    let auth = auth(r#"{"api_key":"sk-test","metadata":{"max_iterations":"soon"}}"#);
    let mut data = request(r#"{"model":"gpt-4o","metadata":{"session_id":"session-invalid"}}"#);
    let error = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect_err("the unreadable key limit");
    assert_eq!(
        error,
        ProxyHookError::Http {
            status: 500_u16,
            detail: String::from("key metadata has a max_iterations that is not an integer"),
        }
    );
}

#[tokio::test]
async fn builtin_max_iterations_limiter_ignores_a_request_without_a_session() {
    let hooks = builtin_hooks(builtin_inputs());
    let callback = entry_callback(&hooks, "max_iterations_limiter");
    let auth = auth(r#"{"api_key":"sk-test","metadata":{"max_iterations":"soon"}}"#);
    let mut data = request(r#"{"model":"gpt-4o","metadata":{"other":"value"}}"#);
    let returned = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the session-less request passes");
    assert_eq!(returned, PreCallReturn::Unchanged);
}

#[tokio::test]
async fn builtin_max_iterations_limiter_takes_its_ttl_from_the_environment() {
    let ttl_environment = environment(&[("LITELLM_MAX_ITERATIONS_TTL", "45")]);
    let inputs = inputs_with(ttl_environment, Arc::new(AgentRegistry::default()));
    let usage_cache = Arc::clone(&inputs.usage_cache);
    let hooks = builtin_hooks(inputs);
    let callback = entry_callback(&hooks, "max_iterations_limiter");
    let auth = auth(r#"{"api_key":"sk-test","metadata":{"max_iterations":5}}"#);
    let mut data = request(r#"{"model":"gpt-4o","metadata":{"session_id":"session-ttl"}}"#);
    let _passed = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the call under the limit");
    let key = "{session_iterations:session-ttl}:count";
    let ttl = usage_cache.async_get_ttl(key).await.expect("the ttl read");
    assert_eq!(ttl, Some(Ttl::Expiry(45.0_f64)));
}

#[tokio::test]
async fn builtin_max_iterations_limiter_uses_the_default_ttl_for_invalid_values() {
    let ttl_environment = environment(&[("LITELLM_MAX_ITERATIONS_TTL", "soon")]);
    let inputs = inputs_with(ttl_environment, Arc::new(AgentRegistry::default()));
    let usage_cache = Arc::clone(&inputs.usage_cache);
    let hooks = builtin_hooks(inputs);
    let callback = entry_callback(&hooks, "max_iterations_limiter");
    let auth = auth(r#"{"api_key":"sk-test","metadata":{"max_iterations":5}}"#);
    let mut data = request(r#"{"model":"gpt-4o","metadata":{"session_id":"session-default"}}"#);
    let _passed = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the call under the limit");
    let key = "{session_iterations:session-default}:count";
    let ttl = usage_cache.async_get_ttl(key).await.expect("the ttl read");
    assert_eq!(ttl, Some(Ttl::Expiry(3_600.0_f64)));
}

#[test]
fn builtin_max_iterations_ttl_reads_valid_values_and_keeps_the_default() {
    assert_eq!(iterations_ttl(Some("45")), Duration::from_secs(45));
    assert_eq!(iterations_ttl(Some("0")), Duration::from_secs(0));
    assert_eq!(iterations_ttl(None), Duration::from_secs(3_600));
    assert_eq!(iterations_ttl(Some("")), Duration::from_secs(3_600));
    assert_eq!(iterations_ttl(Some("soon")), Duration::from_secs(3_600));
    assert_eq!(iterations_ttl(Some("-1")), Duration::from_secs(3_600));
}

#[tokio::test]
async fn builtin_max_iterations_limiter_counts_its_session_in_redis() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let ttl_environment = environment(&[("LITELLM_MAX_ITERATIONS_TTL", "90")]);
    let inputs = inputs_with(ttl_environment, Arc::new(AgentRegistry::default()));
    let usage_cache = Arc::clone(&inputs.usage_cache);
    usage_cache.attach_redis_cache(Some(redis), None);
    let script = script_registrar(&usage_cache)(INCREMENT_ITERATIONS_SCRIPT)
        .expect("the redis counter script");
    assert_eq!(script.source(), INCREMENT_ITERATIONS_SCRIPT);
    let hooks = builtin_hooks(inputs);
    let callback = entry_callback(&hooks, "max_iterations_limiter");
    let auth = auth(r#"{"api_key":"sk-test","metadata":{"max_iterations":1}}"#);
    let mut data = request(r#"{"model":"gpt-4o","metadata":{"session_id":"redis-session"}}"#);
    let _first = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect("the first call is under the limit");
    let error = callback
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Completion))
        .await
        .expect_err("the second call exceeds the limit");
    let ProxyHookError::Proxy(exception) = error else {
        panic!("the over-limit call answers a proxy exception");
    };
    assert_eq!(
        exception.message,
        "Max iterations exceeded for session redis-session. Current count: 2, max_iterations: 1."
    );
    let key = "{session_iterations:redis-session}:count";
    assert_eq!(redis_value(&fixture, key).await, "2");
    let ttl = usage_cache.async_get_ttl(key).await.expect("the ttl read");
    let Some(Ttl::Seconds(seconds)) = ttl else {
        panic!("the redis ttl");
    };
    assert!((80..=90).contains(&seconds));
}

#[test]
fn builtin_iterations_request_projects_model_and_session_ids() {
    let data = request(
        r#"{"model":"gpt-4o","messages":[{"role":"user","content":"large media"}],"metadata":{"session_id":"s1","other":"dropped"},"litellm_metadata":{"session_id":"s2","agent_id":"dropped"},"litellm_session_id":"ignored"}"#,
    );
    let expected: Json = serde_json::from_str(
        r#"{"model":"gpt-4o","metadata":{"session_id":"s1"},"litellm_metadata":{"session_id":"s2"}}"#,
    )
    .expect("the projected JSON");
    assert_eq!(iterations_request(&data), expected);
    let numbers = request(
        r#"{"model":5,"messages":[],"metadata":{"session_id":5},"litellm_metadata":"none"}"#,
    );
    let expected_numbers: Json =
        serde_json::from_str(r#"{"metadata":{"session_id":5}}"#).expect("the projected numbers");
    assert_eq!(iterations_request(&numbers), expected_numbers);
    let skipped =
        request(r#"{"metadata":{"session_id":null},"litellm_metadata":{"session_id":true}}"#);
    assert_eq!(iterations_request(&skipped), Json::Object(IndexMap::new()));
    let buckets =
        request(r#"{"metadata":{"session_id":["a"]},"litellm_metadata":{"session_id":{"x":1}}}"#);
    assert_eq!(iterations_request(&buckets), Json::Object(IndexMap::new()));
}

#[test]
fn builtin_iterations_error_maps_exceeded_to_a_429_proxy_exception() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: Payload::String(String::from("too many iterations")),
        headers: Some(BTreeMap::from([(
            String::from("Retry-After"),
            Payload::String(String::from("30")),
        )])),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("the rate limit error");
    let mapped = iterations_error(&SessionIterationLimitError::Exceeded(Box::new(limited)));
    let expected = ProxyHookError::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: String::from("too many iterations"),
        error_type: String::from("throttling_error"),
        param: None,
        code: ExceptionCode::Status(429_i64),
        headers: BTreeMap::from([(String::from("retry-after"), String::from("30"))]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })));
    assert_eq!(mapped, expected);
}

#[test]
fn builtin_iterations_error_maps_invalid_limits_to_500() {
    let invalid_json = SessionIterationLimitError::IterationsJson {
        agent_id: String::from("agent-1"),
        source: serde_json::from_str::<Json>("oops").expect_err("the invalid JSON"),
    };
    assert_eq!(
        iterations_error(&invalid_json),
        ProxyHookError::Http {
            status: 500_u16,
            detail: String::from("agent agent-1 has a max_iterations that is not valid JSON"),
        }
    );
    let invalid_agent = SessionIterationLimitError::InvalidAgentIterations {
        agent_id: String::from("agent-2"),
    };
    assert_eq!(
        iterations_error(&invalid_agent),
        ProxyHookError::Http {
            status: 500_u16,
            detail: String::from("agent agent-2 has a max_iterations that is not an integer"),
        }
    );
    assert_eq!(
        iterations_error(&SessionIterationLimitError::InvalidKeyIterations),
        ProxyHookError::Http {
            status: 500_u16,
            detail: String::from("key metadata has a max_iterations that is not an integer"),
        }
    );
}

#[test]
fn builtin_iterations_error_maps_local_count_and_rejection_to_500() {
    let local = SessionIterationLimitError::LocalCount(CounterValueError::NotAnInteger {
        position: String::from("{session_iterations:s}:count"),
        value: CacheCounterValue::Float(1.5_f64),
    });
    assert_eq!(
        iterations_error(&local),
        ProxyHookError::Http {
            status: 500_u16,
            detail: local.to_string(),
        }
    );
    let rejection = SessionIterationLimitError::Rejection(InvalidRateLimitHeader::Name {
        name: String::from("bad header"),
    });
    assert_eq!(
        iterations_error(&rejection),
        ProxyHookError::Http {
            status: 500_u16,
            detail: rejection.to_string(),
        }
    );
}

#[test]
fn builtin_router_ports_empty_router_answers_missing() {
    let empty = Arc::new(RouterHandle::default());
    let (resolver, snapshot) = port_pair(&empty);
    let resolution = resolver
        .resolve("openai/gpt-4o-mini")
        .expect_err("the missing provider");
    assert!(matches!(
        resolution,
        ResolutionError::MissingProvider { model } if model == "openai/gpt-4o-mini"
    ));
    assert!(snapshot.model_list().expect("the snapshot reads").is_none());
}

#[test]
fn builtin_router_ports_snapshot_mirrors_deployments() {
    let handle = router_handle();
    let (_resolver, snapshot) = port_pair(&handle);
    let rows = snapshot
        .model_list()
        .expect("the snapshot reads")
        .expect("the snapshot is present");
    let chat: Json = serde_json::from_str(
        r#"{"model_name":"chat","litellm_params":{"model":"openai/gpt-4o-mini"}}"#,
    )
    .expect("the chat row");
    let other: Json = serde_json::from_str(
        r#"{"model_name":"other","litellm_params":{"model":"openai/gpt-4o-mini"}}"#,
    )
    .expect("the other row");
    let expected = vec![chat, other];
    assert_eq!(rows.as_ref(), expected.as_slice());
    let serialized = serde_json::to_string(rows.as_ref()).expect("the snapshot serializes");
    assert!(!serialized.contains("sk-secret-router-key"));
    assert!(!serialized.contains("api_key"));
}

#[test]
fn builtin_router_ports_resolution_mirrors_router() {
    let handle = router_handle();
    let (resolver, _snapshot) = port_pair(&handle);
    let native = resolver
        .resolve("openai/gpt-4o-mini")
        .expect("the native resolution");
    assert_eq!(native.model, "gpt-4o-mini");
    assert_eq!(native.provider.slug(), "openai");
    let missing = resolver
        .resolve("unknown-model")
        .expect_err("the missing provider");
    assert!(matches!(
        missing,
        ResolutionError::MissingProvider { model } if model == "unknown-model"
    ));
}

#[test]
fn builtin_getters_answer_none_before_install_and_installed_objects_after() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    assert!(harness.logging.skills_hook().is_none());
    assert!(harness.logging.sensitive_routing().is_none());
    let inputs = builtin_inputs();
    let original_skills = Arc::clone(&inputs.skills_hook);
    let original_routing = Arc::clone(&inputs.session_hooks.sensitive_routing);
    let hooks = builtin_hooks(inputs);
    let built_skills = hooks
        .skills
        .as_ref()
        .map(Arc::clone)
        .expect("the built skills hook");
    assert!(addr_eq(
        Arc::as_ptr(&built_skills),
        Arc::as_ptr(&original_skills)
    ));
    assert!(addr_eq(
        Arc::as_ptr(&hooks.sensitive_routing().expect("the built routing object")),
        Arc::as_ptr(&original_routing)
    ));
    harness
        .logging
        .install_builtin_hooks(hooks)
        .expect("the install succeeds");
    let installed_skills = harness
        .logging
        .skills_hook()
        .expect("the installed skills hook");
    assert!(addr_eq(
        Arc::as_ptr(&installed_skills),
        Arc::as_ptr(&original_skills)
    ));
    let installed_routing = harness
        .logging
        .sensitive_routing()
        .expect("the installed routing object");
    assert!(addr_eq(
        Arc::as_ptr(&installed_routing),
        Arc::as_ptr(&original_routing)
    ));
}

#[test]
fn builtin_register_builtin_loggers_without_install_registers_nothing() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let mut registry = CallbackRegistry::new(100_usize);
    harness.logging.register_builtin_loggers(&mut registry);
    assert!(registry.list_identities(CallbackList::Callbacks).is_empty());
    assert!(registry.loggers(CallbackPhase::Success).is_empty());
}

#[test]
fn builtin_register_builtin_loggers_orders_loggers_once() {
    let harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let hooks = builtin_hooks(builtin_inputs());
    harness
        .logging
        .install_builtin_hooks(hooks)
        .expect("the install succeeds");
    let mut registry = CallbackRegistry::new(100_usize);
    harness.logging.register_builtin_loggers(&mut registry);
    harness.logging.register_builtin_loggers(&mut registry);
    let identities = registry.list_identities(CallbackList::Callbacks);
    let classes: Vec<&str> = identities
        .iter()
        .map(|identity| identity.class_name.as_str())
        .collect();
    assert_eq!(classes, vec![BUDGET_CLASS, PROMPT_CACHE_CLASS]);
    assert!(
        identities
            .iter()
            .all(|identity| identity.attributes.is_empty())
    );
    let loggers = registry.loggers(CallbackPhase::Success);
    let names: Vec<&str> = loggers
        .iter()
        .map(|logger| logger.callback_name())
        .collect();
    assert_eq!(names, vec![BUDGET_CLASS, PROMPT_CACHE_CLASS]);
}

#[test]
fn builtin_entries_share_their_built_objects() {
    let inputs = builtin_inputs();
    let original_budget = Arc::clone(&inputs.session_hooks.session_budget);
    let original_routing = Arc::clone(&inputs.session_hooks.sensitive_routing);
    let original_skills = Arc::clone(&inputs.skills_hook);
    let hooks = builtin_hooks(inputs);
    let budget_hook = entry_callback(&hooks, "max_budget_per_session_limiter");
    let routing_hook = entry_callback(&hooks, "sensitive_data_routing");
    let skills_callback = entry_callback(&hooks, "litellm_skills");
    assert!(addr_eq(
        Arc::as_ptr(&budget_hook),
        Arc::as_ptr(&original_budget)
    ));
    assert!(addr_eq(
        Arc::as_ptr(&routing_hook),
        Arc::as_ptr(&original_routing)
    ));
    assert!(addr_eq(
        Arc::as_ptr(&skills_callback),
        Arc::as_ptr(&original_skills)
    ));
}

#[test]
fn builtin_callbacks_and_getters_share_the_built_objects() {
    let harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let inputs = builtin_inputs();
    let original_routing = Arc::clone(&inputs.session_hooks.sensitive_routing);
    let original_skills = Arc::clone(&inputs.skills_hook);
    let hooks = builtin_hooks(inputs);
    harness
        .logging
        .install_builtin_hooks(hooks)
        .expect("the install succeeds");
    startup::init_callbacks(&harness.logging, Vec::new()).expect("the callbacks register");
    let mapped_routing = callbacks::get_proxy_hook(&harness.logging, "sensitive_data_routing")
        .expect("the routing callback");
    let mapped_skills =
        callbacks::get_proxy_hook(&harness.logging, "litellm_skills").expect("the skills callback");
    assert!(addr_eq(
        Arc::as_ptr(&mapped_routing),
        Arc::as_ptr(&original_routing)
    ));
    assert!(addr_eq(
        Arc::as_ptr(&mapped_skills),
        Arc::as_ptr(&original_skills)
    ));
    let installed_skills = harness
        .logging
        .skills_hook()
        .expect("the installed skills hook");
    assert!(addr_eq(
        Arc::as_ptr(&installed_skills),
        Arc::as_ptr(&original_skills)
    ));
    assert!(addr_eq(
        Arc::as_ptr(
            &harness
                .logging
                .sensitive_routing()
                .expect("the installed routing object")
        ),
        Arc::as_ptr(&original_routing)
    ));
}

#[test]
fn builtin_loggers_share_the_budget_and_prompt_cache_objects() {
    let harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let inputs = builtin_inputs();
    let original_budget = Arc::clone(&inputs.session_hooks.session_budget);
    let hooks = builtin_hooks(inputs);
    let prompt_hook = entry_callback(&hooks, "prompt_cache_prediction");
    harness
        .logging
        .install_builtin_hooks(hooks)
        .expect("the install succeeds");
    startup::init_callbacks(&harness.logging, Vec::new()).expect("the callbacks register");
    let mapped_budget =
        callbacks::get_proxy_hook(&harness.logging, "max_budget_per_session_limiter")
            .expect("the budget callback");
    let mapped_prompt = callbacks::get_proxy_hook(&harness.logging, "prompt_cache_prediction")
        .expect("the prompt cache callback");
    let mut registry = CallbackRegistry::new(100_usize);
    harness.logging.register_builtin_loggers(&mut registry);
    let loggers = registry.loggers(CallbackPhase::Success);
    assert!(addr_eq(
        Arc::as_ptr(&loggers[0]),
        Arc::as_ptr(&original_budget)
    ));
    assert!(addr_eq(
        Arc::as_ptr(&loggers[0]),
        Arc::as_ptr(&mapped_budget)
    ));
    assert!(addr_eq(
        Arc::as_ptr(&loggers[1]),
        Arc::as_ptr(&mapped_prompt)
    ));
    assert!(addr_eq(Arc::as_ptr(&loggers[1]), Arc::as_ptr(&prompt_hook)));
}
