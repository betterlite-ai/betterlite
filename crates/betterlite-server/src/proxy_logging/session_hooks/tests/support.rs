use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::{ConfigLoader, EnvironmentLookup};
use betterlite_config::sections::sensitive_data_routing::Settings as SensitiveRoutingSettings;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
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
use rust_decimal::Decimal;

use super::super::budget_cache::spend_from_cached_value;
use super::super::{SessionHookInputs, SessionHooks, session_hooks};
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::tests::router_from_config;

pub(super) const BUDGET_AGENT: &str = r#"{"agent_id":"agent-1","agent_name":"alpha","agent_card_params":{"model":"gpt-4o"},"litellm_params":{"max_budget_per_session":1.0}}"#;
pub(super) const HALF_BUDGET_AGENT: &str = r#"{"agent_id":"agent-half","agent_name":"half","agent_card_params":{},"litellm_params":{"max_budget_per_session":0.75}}"#;
pub(super) const FREE_AGENT: &str =
    r#"{"agent_id":"agent-free","agent_name":"free","agent_card_params":{}}"#;
pub(super) const NULL_BUDGET_AGENT: &str = r#"{"agent_id":"agent-null","agent_name":"null-budget","agent_card_params":{},"litellm_params":{"max_budget_per_session":null}}"#;
pub(super) const INVALID_BUDGET_AGENT: &str = r#"{"agent_id":"agent-invalid","agent_name":"invalid","agent_card_params":{},"litellm_params":{"max_budget_per_session":"soon"}}"#;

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
router_settings:
  model_group_alias:
    "chat-alias": "chat"
"#;

pub(super) fn memory_usage() -> Arc<DualCache<LocalMemoryOps>> {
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

pub(super) fn environment(pairs: &[(&str, &str)]) -> Arc<dyn EnvironmentLookup> {
    let mut values = BTreeMap::new();
    for &(name, value) in pairs {
        let _previous = values.insert(name.to_owned(), value.to_owned());
    }
    Arc::new(values)
}

pub(super) fn registry(records: &[&str]) -> Arc<AgentRegistry> {
    let registry = AgentRegistry::default();
    for record in records {
        let agent: AgentResponse = serde_json::from_str(record).expect("the agent record");
        registry.register_agent(agent);
    }
    Arc::new(registry)
}

pub(super) fn hooks_for(
    cache: &Arc<DualCache<LocalMemoryOps>>,
    agents: &Arc<AgentRegistry>,
    environment: Arc<dyn EnvironmentLookup>,
    sensitive_data_routing: SensitiveRoutingSettings,
) -> SessionHooks {
    session_hooks(SessionHookInputs {
        usage_cache: Arc::clone(cache),
        router: Arc::new(RouterHandle::default()),
        agents: Arc::clone(agents),
        environment,
        sensitive_data_routing,
    })
}

pub(super) fn router_handle() -> Arc<RouterHandle> {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config: Config = ConfigLoader { lookup }
        .load(ROUTER_CONFIG)
        .expect("the router config loads");
    let handle = RouterHandle::default();
    assert!(handle.install(router_from_config(&config, false)));
    Arc::new(handle)
}

pub(super) fn json(text: &str) -> Json {
    serde_json::from_str(text).expect("the fixture JSON parses")
}

pub(super) fn auth_fields(pairs: &[(&str, &str)]) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    for &(name, value) in pairs {
        let _previous = fields.insert(name.to_owned(), JsonData::String(value.to_owned()));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key auth")
}

pub(super) fn key_auth(api_key: &str) -> UserAPIKeyAuth {
    auth_fields(&[("api_key", api_key)])
}

pub(super) fn session_agent(agent_id: &str) -> UserAPIKeyAuth {
    auth_fields(&[("agent_id", agent_id)])
}

pub(super) fn request(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the request data")
}

pub(super) fn session_request(session_id: &str) -> JsonMap {
    request(&format!(
        r#"{{"model":"gpt-4o","metadata":{{"session_id":"{session_id}"}}}}"#
    ))
}

pub(super) fn logger_event(response_cost: &str) -> Arc<LoggerEvent> {
    let text = format!(
        r#"{{"id": "payload", "trace_id": "trace", "session_id": "session", "call_type": "completion",
        "response_cost": {response_cost}, "status": "success",
        "status_fields": {{"llm_api_status": "success", "guardrail_status": "not_run"}},
        "total_tokens": 0, "prompt_tokens": 0, "completion_tokens": 0,
        "startTime": 0, "endTime": 0, "completionStartTime": 0, "response_time": 0,
        "model_map_information": {{}}, "model": "gpt-4o", "api_base": "",
        "metadata": {{"user_api_key_hash": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        "user_api_key_team_id": "t1", "user_api_key_user_id": "u1", "user_api_key_end_user_id": "eu1"}},
        "saved_cache_cost": 0, "request_tags": [], "model_parameters": {{}}, "hidden_params": {{}}}}"#
    );
    let payload: StandardLoggingPayload = serde_json::from_str(&text).expect("the logging payload");
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    })
}

pub(super) fn success_call_with(litellm_params: &str) -> Arc<SuccessCall> {
    let params: Json = serde_json::from_str(litellm_params).expect("the litellm params");
    let mut call_details = IndexMap::new();
    let _previous = call_details.insert("litellm_params".to_owned(), params);
    Arc::new(SuccessCall {
        call_details,
        response: Json::Object(IndexMap::new()),
        message_logging_redacted: false,
        upstream: None,
    })
}

pub(super) fn success_call_without_params() -> Arc<SuccessCall> {
    Arc::new(SuccessCall {
        call_details: IndexMap::new(),
        response: Json::Object(IndexMap::new()),
        message_logging_redacted: false,
        upstream: None,
    })
}

pub(super) async fn redis_with(
    fixture: &RedisFixture,
    gate: Arc<dyn BreakerGate>,
) -> Arc<RedisCache> {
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
        gate,
    };
    let cache = connect(options, &BTreeMap::new())
        .await
        .expect("a connected cache");
    Arc::new(cache)
}

pub(super) async fn redis_cache(fixture: &RedisFixture) -> Arc<RedisCache> {
    redis_with(fixture, Arc::new(OpenGate)).await
}

pub(super) async fn raw_set(fixture: &RedisFixture, key: &str, value: &str) {
    let mut connection = Client::open(fixture.as_ref())
        .expect("the redis url")
        .get_multiplexed_async_connection()
        .await
        .expect("the raw connection");
    cmd("SET")
        .arg(key)
        .arg(value)
        .query_async::<()>(&mut connection)
        .await
        .expect("the raw set");
}

pub(super) async fn redis_spend(redis: &RedisCache, key: &str) -> Option<Decimal> {
    let value = redis.async_get_cache(key).await.expect("the redis read")?;
    match spend_from_cached_value(value)? {
        CachedSpend::Number(amount) => Some(amount),
        CachedSpend::Text(text) => amount_from_text(text.trim()),
        CachedSpend::Unreadable => None,
    }
}

struct NoHooks;

impl ServiceHooks for NoHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

pub(super) struct OpenGate;

impl BreakerGate for OpenGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

pub(super) struct ClosedGate;

impl BreakerGate for ClosedGate {
    fn enter(&self, name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Err(BreakerOpen { name })
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

pub(super) struct TtlClosedGate;

impl BreakerGate for TtlClosedGate {
    fn enter(&self, name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        if name == "async_get_ttl" {
            return Err(BreakerOpen { name });
        }
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}
