#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_anthropic::cache_plan::parse_prompt;
use betterlite_anthropic::cache_prediction_targets::scope::cache_scope;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, Ttl};
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_logging::cache_observer::{CacheObservation, ObservationCache as _};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::event::{
    LoggerEvent, SuccessCall, UpstreamExchange, UpstreamRequest,
};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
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
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use rstest::rstest;
use url::Url;

use crate::pass_through_lifecycle::handler::logging::call_log_snapshot;

use super::{PromptCacheHook, UsageObservationCache, prompt_cache_hook};
use crate::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback, RequestHooks,
    StreamingHooks,
};

const API_KEY: &str = "sk-ant-api03-key";
const NATIVE_URL: &str = "https://api.anthropic.com/v1/messages";
const BODY: &str = r#"{"model":"claude-3-5-sonnet","messages":[{"role":"user","content":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}]}]}"#;
const RESPONSE: &str = r#"{"model":"claude-3-5-sonnet","usage":{"prompt_tokens":1000,"prompt_tokens_details":{"cached_tokens":0,"cache_creation_tokens":100,"cache_creation_token_details":{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":0}}},"choices":[{"finish_reason":"stop"}]}"#;
const PAYLOAD: &str = r#"{"id":"chatcmpl-1","trace_id":"trace-1","session_id":"session-1","call_type":"anthropic_messages","custom_llm_provider":"anthropic","stream":false,"response_cost":0.5,"status":"success","status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},"total_tokens":1010,"prompt_tokens":1000,"completion_tokens":10,"startTime":1704067200.0,"endTime":1704067201.5,"completionStartTime":1704067200.5,"response_time":1.0,"model_map_information":{},"model":"claude-3-5-sonnet","model_id":"deployment-1","api_base":"https://api.anthropic.com","metadata":{"user_api_key_hash":"caller-1"},"saved_cache_cost":0.0,"request_tags":[],"model_parameters":{},"hidden_params":{}}"#;
const STARTED: &str = "2020-01-01T00:00:00+00:00";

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

fn auth() -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    let _previous = fields.insert(
        "api_key".to_owned(),
        JsonData::String("sk-ant-test".to_owned()),
    );
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key auth")
}

fn anthropic_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("api.anthropic.com"));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert("x-api-key", HeaderValue::from_static(API_KEY));
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    headers
}

fn response() -> Json {
    serde_json::from_str(RESPONSE).expect("the cache-creation response")
}

fn payload() -> StandardLoggingPayload {
    serde_json::from_str(PAYLOAD).expect("the logging payload")
}

fn logger_event() -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(payload()),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    })
}

fn anthropic_exchange() -> Arc<UpstreamExchange> {
    Arc::new(UpstreamExchange {
        request: UpstreamRequest {
            url: Url::parse(NATIVE_URL).expect("the native url"),
            headers: anthropic_headers(),
            body: BODY.as_bytes().to_vec(),
        },
        status_code: 200,
    })
}

fn success_call(upstream: Option<Arc<UpstreamExchange>>) -> Arc<SuccessCall> {
    let mut details = IndexMap::new();
    let _previous = details.insert(
        "first_api_call_start_time".to_owned(),
        Json::Text(STARTED.to_owned()),
    );
    Arc::new(SuccessCall {
        call_details: details,
        response: response(),
        message_logging_redacted: false,
        upstream,
    })
}

fn observation_key() -> String {
    let prefix = parse_prompt(BODY).expect("the prompt prefix");
    let scope = cache_scope("caller-1", "deployment-1", API_KEY, "claude-3-5-sonnet");
    format!("prompt-cache-observation:{scope}:{}", prefix.fingerprint)
}

#[test]
fn prompt_cache_observation_cache_reports_no_redis_without_attachment() {
    let port = UsageObservationCache {
        cache: memory_usage(),
    };
    assert!(!port.has_redis());
}

#[tokio::test]
async fn prompt_cache_observation_cache_local_only_writes_memory_and_reads_back() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let usage = memory_usage();
    usage.attach_redis_cache(Some(Arc::clone(&redis)), None);
    let port = UsageObservationCache {
        cache: Arc::clone(&usage),
    };
    let key = "prompt-cache-observation:scope:local";
    let value = Json::Text(r#"{"fingerprint":"local"}"#.to_owned());
    port.set(key, &value, 60.0_f64, true).await;
    assert!(port.has_redis());
    let read_back: Json = serde_json::from_str(r#"{"fingerprint":"local"}"#).expect("the object");
    assert_eq!(port.get(key).await, Some(read_back));
    assert!(
        redis
            .async_get_cache(key)
            .await
            .expect("the redis read")
            .is_none()
    );
    assert_eq!(
        usage.async_get_ttl(key).await.expect("the memory ttl"),
        Some(Ttl::Expiry(60.0_f64))
    );
}

#[tokio::test]
async fn prompt_cache_observation_cache_shared_write_reaches_redis() {
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    let usage = memory_usage();
    usage.attach_redis_cache(Some(Arc::clone(&redis)), None);
    let port = UsageObservationCache { cache: usage };
    let key = "prompt-cache-observation:scope:shared";
    let value = Json::Text(r#"{"fingerprint":"shared"}"#.to_owned());
    port.set(key, &value, 60.0_f64, false).await;
    assert!(port.has_redis());
    assert!(
        redis
            .async_get_cache(key)
            .await
            .expect("the redis read")
            .is_some()
    );
    let reader = memory_usage();
    reader.attach_redis_cache(Some(redis), None);
    let redis_reader = UsageObservationCache { cache: reader };
    assert_eq!(redis_reader.get(key).await, Some(value));
}

#[tokio::test]
async fn prompt_cache_hook_proxy_callback_leaves_request_data_unchanged() {
    let hook = prompt_cache_hook(memory_usage());
    let auth = auth();
    let mut data: JsonMap = serde_json::from_str(
        r#"{"model":"claude-3-5-sonnet","max_tokens":128,"messages":[{"role":"user","content":"hello"}]}"#,
    )
    .expect("the request data");
    let before = data.clone();
    let outcome = hook
        .pre_call(
            &auth,
            &mut data,
            HookCallType::Known(CallType::AnthropicMessages),
        )
        .await
        .expect("the inert pre-call");
    assert_eq!(outcome, PreCallReturn::Unchanged);
    assert_eq!(data, before);
}

#[tokio::test]
async fn prompt_cache_hook_answers_proxy_callback_and_logger_on_one_object() {
    let hook: Arc<PromptCacheHook> = Arc::new(prompt_cache_hook(memory_usage()));
    let proxy: Arc<dyn ProxyCallback> = Arc::<PromptCacheHook>::clone(&hook);
    let logger: Arc<dyn CallbackLogger> = Arc::<PromptCacheHook>::clone(&hook);
    assert_eq!(Arc::strong_count(&hook), 3);
    assert_eq!(proxy.class_name(), "PromptCacheObserver");
    assert_eq!(logger.callback_name(), "PromptCacheObserver");
    assert!(logger.reads_call_details());
    assert_eq!(
        proxy.overrides(),
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: false,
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
    );
    assert!(!proxy.is_base_logger());
    assert!(!proxy.enforces_request_content());
    assert!(!proxy.use_native_lifecycle_hooks());
    assert!(proxy.guardrail().is_none());
}

#[tokio::test]
async fn prompt_cache_hook_logger_stores_observation_in_usage_cache() {
    let usage = memory_usage();
    let hook: Arc<PromptCacheHook> = Arc::new(prompt_cache_hook(Arc::clone(&usage)));
    let logger: Arc<dyn CallbackLogger> = hook;
    logger
        .async_log_success_call(logger_event(), success_call(Some(anthropic_exchange())))
        .await
        .expect("the logged success");
    let key = observation_key();
    let stored = usage
        .async_get_cache(&key, true)
        .await
        .expect("the stored observation");
    let text = serde_json::to_string(&stored).expect("the stored observation serializes");
    let observation: CacheObservation =
        serde_json::from_str(&text).expect("the stored observation parses");
    assert_eq!(
        observation.fingerprint,
        parse_prompt(BODY).expect("the prompt prefix").fingerprint
    );
    assert_eq!(observation.cached_tokens, 100);
    assert_eq!(
        observation.expires_at.to_bits(),
        1_577_837_100.0_f64.to_bits()
    );
    assert!(observation.observed_at > 1_577_836_800.0_f64);
}

#[tokio::test]
async fn prompt_cache_hook_logger_without_exchange_stores_nothing() {
    let usage = memory_usage();
    let hook: Arc<PromptCacheHook> = Arc::new(prompt_cache_hook(Arc::clone(&usage)));
    let logger: Arc<dyn CallbackLogger> = hook;
    logger
        .async_log_success_call(logger_event(), success_call(None))
        .await
        .expect("the logged success");
    let key = observation_key();
    assert!(usage.async_get_cache(&key, true).await.is_none());
}

struct NoStreamDispatch;

#[async_trait]
impl StreamSuccessDispatch for NoStreamDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
}

fn snapshot_logging_state() -> LoggingState {
    let init = LoggingInit {
        model: "model".to_owned(),
        call_type: "pass_through_endpoint".to_owned(),
        start_time: chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00")
            .expect("the start time"),
        litellm_call_id: "call-1".to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(true),
        litellm_trace_id: Some("trace-1".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(16).expect("the redactor"),
        || "trace-generated".to_owned(),
        || Duration::ZERO,
    )
    .expect("the logging state")
}

#[rstest]
#[case::present(true)]
#[case::absent(false)]
#[test]
fn prompt_cache_snapshot_keeps_optional_upstream_request(#[case] include_request: bool) {
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    let request = UpstreamRequest {
        url: Url::parse(NATIVE_URL).expect("the native URL"),
        headers,
        body: b"upstream-body".to_vec(),
    };
    let mut state = snapshot_logging_state();
    if include_request {
        state.upstream_request = Some(request.clone());
    }
    state.httpx_response = Some(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: Vec::new(),
    });
    let object = StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging: state,
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(NoStreamDispatch),
    };
    let snapshot = call_log_snapshot(&object).expect("the logging snapshot");
    assert_eq!(snapshot.upstream_request.is_some(), include_request);
    if include_request {
        let copied = snapshot
            .upstream_request
            .as_ref()
            .expect("the upstream request");
        assert_eq!(copied.url, request.url);
        assert_eq!(copied.headers, request.headers);
        assert_eq!(copied.body, request.body);
    }
}
