use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::{
    LegacyCacheValue, MinuteCounter,
};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use indexmap::IndexMap;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::super::{LegacyLimiter, LegacyLimiterInputs, legacy_limiter};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, HookOverrides, ProxyCallback};
use crate::proxy_logging::adapters::BuiltinProxyHook;
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::startup::PROXY_HOOKS;
use crate::proxy_router::handle::RouterHandle;
use crate::proxy_router::router::ProxyRouter;

const PAYLOAD: &str = r#"{
    "id": "payload", "trace_id": "trace-1", "session_id": "session-1", "litellm_call_id": null,
    "call_type": "acompletion", "stream": false, "response_cost": 2.5, "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "custom_llm_provider": "openai", "total_tokens": 0, "prompt_tokens": 0,
    "completion_tokens": 0, "startTime": 1767313445, "endTime": 1767313446,
    "completionStartTime": 0, "response_time": 0, "model_map_information": {},
    "model": "gpt-test", "api_base": "https://api.example",
    "metadata": {"user_api_key_hash": "key-1"}, "saved_cache_cost": 0, "request_tags": [],
    "model_parameters": {}, "hidden_params": {}
}"#;

const MODEL_CONFIG: &str = "
model_list:
  - model_name: gpt-test
    litellm_params:
      model: openai/gpt-4o-mini
";

pub(super) struct LegacyFixture {
    pub(super) tasks: Arc<TaskTracker>,
    pub(super) limiter: LegacyLimiter,
}

pub(super) fn memory_cache() -> Arc<DualCache<LocalMemoryOps>> {
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 0.0_f64);
    let memory = Arc::new(LocalMemoryOps::new(1024_i64, clock).expect("the memory cache builds"));
    Arc::new(DualCache::new(
        memory,
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    ))
}

pub(super) fn fixture_with(handle: Arc<RouterHandle>) -> LegacyFixture {
    let cache = memory_cache();
    let tasks = Arc::new(TaskTracker::new());
    let limiter = legacy_limiter(LegacyLimiterInputs {
        usage_cache: cache,
        router: handle,
        tasks: Arc::clone(&tasks),
    });
    LegacyFixture { tasks, limiter }
}

pub(super) fn fixture() -> LegacyFixture {
    fixture_with(Arc::new(RouterHandle::new(None)))
}

pub(super) async fn flush_tasks(tasks: &TaskTracker) {
    let _closed = tasks.close();
    tasks.wait().await;
    let _reopened = tasks.reopen();
}

pub(super) fn auth(wire: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(wire).expect("the auth fixture parses");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the auth fixture builds")
}

pub(super) fn hashed_key(auth: &UserAPIKeyAuth) -> String {
    account_limits(auth)
        .hashed_api_key
        .expect("the fixture carries an api key")
        .to_owned()
}

pub(super) fn request(wire: &str) -> JsonMap {
    serde_json::from_str(wire).expect("the request fixture parses")
}

pub(super) fn response(wire: &str) -> JsonValue {
    serde_json::from_str(wire).expect("the response fixture parses")
}

pub(super) fn decision(wire: &str) -> Json {
    serde_json::from_str(wire).expect("the decision fixture parses")
}

pub(super) fn entries(pairs: &[(&str, Json)]) -> IndexMap<String, Json> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

pub(super) fn details(wire: &str) -> IndexMap<String, Json> {
    serde_json::from_str(wire).expect("the call details fixture parses")
}

pub(super) fn payload(end_user: Option<&str>, error: Option<&str>) -> StandardLoggingPayload {
    let mut parsed: StandardLoggingPayload =
        serde_json::from_str(PAYLOAD).expect("the logging payload parses");
    parsed.end_user = end_user.map(str::to_owned);
    parsed.error_str = error.map(str::to_owned);
    parsed
}

pub(super) fn event(
    payload: StandardLoggingPayload,
    metadata: IndexMap<String, Json>,
) -> Arc<LoggerEvent> {
    let dynamic: StandardCallbackDynamicParams = Json::Object(IndexMap::new());
    Arc::new(LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(dynamic),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        guardrail_snapshot: None,
    })
}

pub(super) fn success_call(
    call_details: IndexMap<String, Json>,
    response: Json,
) -> Arc<SuccessCall> {
    Arc::new(SuccessCall {
        call_details,
        response,
        message_logging_redacted: false,
    })
}

pub(super) fn key_for(limiter: &LegacyLimiter, hash: &str) -> String {
    format!(
        "{hash}::{}::request_count",
        limiter.handler.admission.handler.precise_minute()
    )
}

pub(super) const fn minute_counter(
    current_requests: i64,
    current_tpm: i64,
    current_rpm: i64,
) -> MinuteCounter {
    MinuteCounter {
        current_requests,
        current_tpm,
        current_rpm,
    }
}

pub(super) async fn read_counter(limiter: &LegacyLimiter, key: &str) -> Option<MinuteCounter> {
    match read_entry(limiter, key).await {
        Some(LegacyCacheValue::Counter(counter)) => Some(counter),
        Some(LegacyCacheValue::Count(_)) | None => None,
    }
}

pub(super) async fn read_entry(limiter: &LegacyLimiter, key: &str) -> Option<LegacyCacheValue> {
    limiter
        .handler
        .counters
        .get(key, None, true)
        .await
        .expect("the cache reads")
}

pub(super) async fn requests_for(limiter: &LegacyLimiter, key: &str) -> i64 {
    read_counter(limiter, key)
        .await
        .expect("the counter exists")
        .current_requests
}

async fn expect_entity_counters(limiter: &LegacyLimiter, minute: &str) {
    let expected = minute_counter(0, 14, 1);
    for entity in ["user-1", "team-1", "end-1"] {
        let key = format!("{entity}::{minute}::request_count");
        assert_eq!(read_counter(limiter, &key).await, Some(expected));
    }
}

pub(super) async fn expect_success_counters(limiter: &LegacyLimiter, hash: &str, minute: &str) {
    expect_entity_counters(limiter, minute).await;
    let key = format!("{hash}::{minute}::request_count");
    assert_eq!(
        read_counter(limiter, &key).await,
        Some(minute_counter(0, 7, 1))
    );
    let model_key = format!("{hash}::gpt-test::{minute}::request_count");
    assert_eq!(
        read_counter(limiter, &model_key).await,
        Some(minute_counter(0, 7, 0))
    );
}

pub(super) fn exception(error: ProxyHookError) -> ProxyException {
    let ProxyHookError::Proxy(inner) = error else {
        panic!("expected a proxy exception, got {error:?}");
    };
    *inner
}

pub(super) async fn admit(
    limiter: &LegacyLimiter,
    auth: &UserAPIKeyAuth,
    data: &mut JsonMap,
) -> Result<(), ProxyHookError> {
    let _returned = limiter
        .proxy_hook
        .pre_call(auth, data, CallType::Acompletion)
        .await?;
    Ok(())
}

fn header_value<'value>(response: &'value JsonValue, name: &str) -> Option<&'value JsonValue> {
    let JsonValue::Object(fields) = response else {
        return None;
    };
    let Some(JsonValue::Object(hidden)) = fields.get("_hidden_params") else {
        return None;
    };
    let Some(JsonValue::Object(headers)) = hidden.get("additional_headers") else {
        return None;
    };
    headers.get(name)
}

pub(super) fn assert_header(response: &JsonValue, name: &str, expected: &JsonValue) {
    assert_eq!(header_value(response, name), Some(expected));
}

pub(super) fn count(value: i64) -> JsonValue {
    JsonValue::from(value)
}

pub(super) fn text(value: &str) -> JsonValue {
    JsonValue::from(value)
}

pub(super) fn router_with_default_limits() -> ProxyRouter {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MODEL_CONFIG)
    .expect("the router config loads");
    let mut parts = RouterParts::from_config(&config, false);
    let entry = parts.entries.first_mut().expect("one deployment");
    let _rpm = entry.litellm_params.insert(
        String::from("default_api_key_rpm_limit"),
        Json::Number(Number::from(5_i64)),
    );
    let _tpm = entry.litellm_params.insert(
        String::from("default_api_key_tpm_limit"),
        Json::Number(Number::from(100_i64)),
    );
    ProxyRouter::build(parts).expect("the router builds")
}

pub(super) fn v3_set() -> LimiterHookSet<RateLimitPreCallHook> {
    let fake = fake_limiter();
    let factory = V3LimiterCallbacks {
        batch_store: fake.batch_store,
        window_size: 60,
    };
    LimiterHookSet::assemble(&factory, fake.hook, Arc::new(RequestStashes::default()))
}

struct NamedCallback {
    name: String,
}

#[async_trait]
impl ProxyCallback for NamedCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &str {
        &self.name
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
}

pub(super) fn stub_builtins() -> BTreeMap<String, BuiltinProxyHook> {
    PROXY_HOOKS
        .iter()
        .map(|(name, _requires_database)| {
            let label = *name;
            let hook: BuiltinProxyHook = Arc::new(
                move |_cache: &Arc<DualCache<LocalMemoryOps>>| -> Arc<dyn ProxyCallback> {
                    Arc::new(NamedCallback {
                        name: String::from(label),
                    })
                },
            );
            (String::from(*name), hook)
        })
        .collect()
}
