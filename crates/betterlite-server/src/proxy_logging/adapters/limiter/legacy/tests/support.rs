use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_auth::auth_limit_inputs::account::account_limits;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::normalize::Normalizer;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::exporter_options::redaction::ResponseStamp;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::fields::payload::records::ErrorInformation;
use betterlite_logging::logging_failure::events::FailureDelivery;
use betterlite_logging::logging_failure::request_redaction::RequestRedaction;
use betterlite_logging::logging_failure::{FailurePayloadInput, FailurePayloadSource};
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_logging::payload::builder::{PayloadBuilder, PayloadBuilderConfig};
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources};
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::clock::LegacyClock;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::{
    LegacyCacheValue, MinuteCounter,
};
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::verbose::VerboseConsole;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::super::handler::{
    RATE_LIMIT_REJECTION_MESSAGE, REJECTION_HEADER, REJECTION_HEADER_VALUE,
};
use super::super::{
    CLASS_NAME, LegacyLimiter, LegacyLimiterInputs, legacy_limiter, legacy_limiter_with_ports,
};
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::walk::ports::{AlertHooks, PreCallMode, PreCallRequest};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::adapters::BuiltinProxyHook;
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::error::proxy_error;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::startup::PROXY_HOOKS;
use crate::proxy_router::handle::RouterHandle;
use crate::request_error_span::exception_facts;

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
      default_api_key_rpm_limit: 5
      default_api_key_tpm_limit: 100
";

pub(super) struct LegacyFixture {
    pub(super) tasks: Arc<TaskTracker>,
    pub(super) limiter: LegacyLimiter,
    pub(super) console: Arc<RecordingVerboseConsole>,
}

pub(super) struct FixedLegacyClock {
    pub(super) now: DateTime<FixedOffset>,
}

impl LegacyClock for FixedLegacyClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.now
    }
}

pub(super) struct RecordingVerboseConsole {
    pub(super) lines: Mutex<Vec<String>>,
}

impl RecordingVerboseConsole {
    pub(super) fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl VerboseConsole for RecordingVerboseConsole {
    fn print_line(&self, statement: &str) -> bool {
        self.lines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(statement.to_owned());
        true
    }
}

pub(super) fn fixture_moment() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2026-01-02T03:04:05.5+00:00").expect("the fixed moment parses")
}

pub(super) fn fixed_clock() -> Arc<dyn LegacyClock> {
    Arc::new(FixedLegacyClock {
        now: fixture_moment(),
    })
}

pub(super) fn recording_console() -> Arc<RecordingVerboseConsole> {
    Arc::new(RecordingVerboseConsole {
        lines: Mutex::new(Vec::new()),
    })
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

fn fixture_with_ports(
    handle: Arc<RouterHandle>,
    set_verbose: bool,
    clock: Arc<dyn LegacyClock>,
    console: Arc<RecordingVerboseConsole>,
) -> LegacyFixture {
    let cache = memory_cache();
    let tasks = Arc::new(TaskTracker::new());
    let verbose_port = Arc::clone(&console);
    let limiter = legacy_limiter_with_ports(
        LegacyLimiterInputs {
            usage_cache: cache,
            router: handle,
            tasks: Arc::clone(&tasks),
            set_verbose,
        },
        clock,
        verbose_port,
    );
    LegacyFixture {
        tasks,
        limiter,
        console,
    }
}

pub(super) fn fixture_with(handle: Arc<RouterHandle>) -> LegacyFixture {
    fixture_with_ports(handle, false, fixed_clock(), recording_console())
}

pub(super) fn fixture_with_set_verbose(set_verbose: bool) -> LegacyFixture {
    fixture_with_ports(
        Arc::new(RouterHandle::new(None)),
        set_verbose,
        fixed_clock(),
        recording_console(),
    )
}

pub(super) fn system_fixture(set_verbose: bool) -> LegacyFixture {
    let cache = memory_cache();
    let tasks = Arc::new(TaskTracker::new());
    let limiter = legacy_limiter(LegacyLimiterInputs {
        usage_cache: cache,
        router: Arc::new(RouterHandle::new(None)),
        tasks: Arc::clone(&tasks),
        set_verbose,
    });
    LegacyFixture {
        tasks,
        limiter,
        console: recording_console(),
    }
}

pub(super) fn fixture() -> LegacyFixture {
    fixture_with(Arc::new(RouterHandle::new(None)))
}

pub(super) async fn flush_tasks(tasks: &TaskTracker) {
    tasks.close();
    tasks.wait().await;
    tasks.reopen();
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

pub(super) fn payload_for_call(call_id: &str, error: Option<&str>) -> StandardLoggingPayload {
    let mut parsed = payload(None, error);
    parsed.litellm_call_id = Some(call_id.to_owned());
    parsed
}

pub(super) fn error_information(message: Option<&str>) -> ErrorInformation {
    ErrorInformation {
        error_code: None,
        error_class: None,
        llm_provider: None,
        traceback: None,
        error_message: message.map(|text| Some(text.to_owned())),
        error_provider_request_id: None,
        error_rate_limit_category: None,
        error_rate_limit_type: None,
        error_budget_entity_type: None,
        error_budget_entity_id: None,
        normalized_error: None,
        error_budget_limit: None,
        error_budget_spend: None,
    }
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

pub(super) const fn minute_counter(requests: i64, tokens: i64, rpm: i64) -> MinuteCounter {
    MinuteCounter {
        current_requests: requests,
        current_tpm: tokens,
        current_rpm: rpm,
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

pub(super) fn assert_rate_limit_rejection(error: ProxyHookError) {
    let exception = exception(error);
    assert_eq!(exception.code, "429");
    assert_eq!(exception.error_type, "rate_limit_error");
    assert_eq!(exception.param, None);
    assert_eq!(exception.openai_code.as_deref(), Some("429"));
    assert!(exception.provider_specific_fields.is_empty());
    assert_eq!(exception.message, RATE_LIMIT_REJECTION_MESSAGE);
    assert_eq!(
        exception.message,
        "too many concurrent requests are in flight; retry when an active request finishes"
    );
    assert_ne!(
        exception.message,
        CommonProxyErrors::MaxParallelRequestLimitReached.as_str()
    );
    assert!(!exception.message.contains("LiteLLM"));
    assert!(exception.headers.contains_key("retry-after"));
    assert_eq!(
        exception.headers.get(REJECTION_HEADER).map(String::as_str),
        Some(REJECTION_HEADER_VALUE)
    );
    assert_eq!(
        exception
            .headers
            .get("x-betterlite-legacy-limiter-rejected")
            .map(String::as_str),
        Some("1")
    );
}

pub(super) fn failure_metadata_for(data: &JsonMap, hash: &str) -> IndexMap<String, Json> {
    let mut metadata = match data.get("metadata") {
        Some(JsonValue::Object(fields)) => {
            serde_json::from_value::<IndexMap<String, Json>>(JsonValue::Object(fields.clone()))
                .unwrap_or_default()
        }
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::String(_)
            | JsonValue::Array(_),
        )
        | None => IndexMap::new(),
    };
    let _previous = metadata.insert(String::from("user_api_key"), Json::Text(hash.to_owned()));
    metadata
}

pub(super) async fn log_failure(
    fixture: &LegacyFixture,
    payload: StandardLoggingPayload,
    metadata: IndexMap<String, Json>,
) {
    fixture
        .limiter
        .failure
        .async_log_failure_event(event(payload, metadata))
        .await
        .expect("the failure logs");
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

pub(super) fn install_default_router(handle: &RouterHandle) -> bool {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MODEL_CONFIG)
    .expect("the router config loads");
    handle
        .install_from_config(&config, false)
        .expect("the router builds")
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

struct NoPipelines;

#[async_trait]
impl PreCallPipelines for NoPipelines {
    async fn execute(&self, _call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }
}

struct NoUnified;

#[async_trait]
impl UnifiedHooks for NoUnified {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
    }
}

struct NoBalancer;

impl GuardrailBalancer for NoBalancer {
    fn should_use_load_balancing(&self, _guardrail_name: &str) -> bool {
        false
    }

    fn available_guardrail(
        &self,
        guardrail_name: &str,
    ) -> Result<Arc<dyn ProxyCallback>, BalanceError> {
        Err(BalanceError::NoCallback {
            guardrail_name: String::from(guardrail_name),
        })
    }
}

struct NoBases;

impl GuardrailBases for NoBases {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

struct NoSink;

impl GuardrailSpanSink for NoSink {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

struct NoClock;

impl InvocationClock for NoClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

struct NoAlerts;

impl AlertHooks for NoAlerts {
    fn start_hanging_request_check(&self, _data: Option<JsonMap>) {}
}

fn guardrail_pre_call() -> Arc<PreCallHook> {
    let unified: Arc<dyn UnifiedHooks> = Arc::new(NoUnified);
    let balancer: Arc<dyn GuardrailBalancer> = Arc::new(NoBalancer);
    let bases: Arc<dyn GuardrailBases> = Arc::new(NoBases);
    let sink: Arc<dyn GuardrailSpanSink + Send + Sync> = Arc::new(NoSink);
    let clock: Arc<dyn InvocationClock> = Arc::new(NoClock);
    let execution = Arc::new(HookExecution {
        unified,
        balancer,
        bases,
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink,
        clock,
    });
    let pipelines: Arc<dyn PreCallPipelines> = Arc::new(NoPipelines);
    let alerts: Arc<dyn AlertHooks> = Arc::new(NoAlerts);
    let cache: Arc<CallbackCache> = Arc::new(CallbackCache::default());
    Arc::new(PreCallHook::new(pipelines, execution, alerts, None, cache))
}

pub(super) async fn run_pre_call(
    limiter: &LegacyLimiter,
    caller_auth: &UserAPIKeyAuth,
    data: &JsonMap,
) -> Result<JsonMap, ProxyHookError> {
    let pre_call = guardrail_pre_call();
    let callbacks = slice::from_ref(&limiter.proxy_hook);
    let returned = pre_call
        .run(
            Some(caller_auth),
            Some(data.clone()),
            callbacks,
            PreCallRequest {
                call_type: CallType::Acompletion,
                mode: PreCallMode::Full,
                endpoint_type: EndpointType::Generic,
                logging: None,
            },
        )
        .await?;
    Ok(returned.expect("the pre-call returns the request data"))
}

pub(super) struct FailureOptions<'a> {
    pub(super) call_id: &'a str,
    pub(super) excluded_fields: &'a [String],
    pub(super) redaction: RequestRedaction,
}

pub(super) const fn delivery_options<'a>(
    call_id: &'a str,
    excluded_fields: &'a [String],
) -> FailureOptions<'a> {
    FailureOptions {
        call_id,
        excluded_fields,
        redaction: RequestRedaction::LoggerDecides,
    }
}

fn proxy_exception_ref(error: &ProxyHookError) -> &ProxyException {
    let ProxyHookError::Proxy(inner) = error else {
        panic!("expected a proxy exception, got {error:?}");
    };
    inner.as_ref()
}

fn failure_state(redactor: &Redactor, call_id: &str) -> LoggingState {
    let moment = fixture_moment();
    let init = LoggingInit {
        model: String::from("gpt-test"),
        call_type: String::from("acompletion"),
        start_time: moment,
        litellm_call_id: call_id.to_owned(),
        function_id: String::from("function-id"),
        messages: None,
        stream: Some(false),
        litellm_trace_id: Some(String::from("trace-id")),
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
        redactor,
        || String::from("trace-id"),
        || Duration::ZERO,
    )
    .expect("the logging state builds")
}

fn failure_payload(error: &ProxyHookError, call_id: &str) -> StandardLoggingPayload {
    let exception = exception_facts(CLASS_NAME, proxy_exception_ref(error));
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the fixture redactor compiles");
    let state = failure_state(&redactor, call_id);
    let builder = PayloadBuilder::new(PayloadBuilderConfig {
        sources: Arc::new(PayloadSources::default()),
        settings: PayloadSettings::default(),
        redactor: Arc::new(redactor),
        normalizer: Arc::new(Normalizer::new().expect("the normalizer compiles")),
        truncator: Base64Truncator::new(0).expect("the truncator builds"),
        privacy: Settings::default(),
    });
    let moment = fixture_moment();
    let error_str = exception.message.clone().unwrap_or_default();
    FailurePayloadSource::build(
        &builder,
        FailurePayloadInput {
            state: &state,
            exception: &exception,
            start_time: moment,
            end_time: moment,
            error_str: &error_str,
        },
    )
    .expect("the failure payload builds")
}

fn delivered_event(
    fixture: &LegacyFixture,
    payload: &Arc<StandardLoggingPayload>,
    metadata: IndexMap<String, Json>,
    options: FailureOptions<'_>,
) -> Arc<LoggerEvent> {
    let delivery = FailureDelivery {
        payload,
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        excluded_fields: options.excluded_fields,
        stamp: ResponseStamp {
            id: String::from("legacy-limiter-redaction"),
            created: 0,
        },
        request_redaction: options.redaction,
    };
    let event = delivery
        .event_for(fixture.limiter.failure.as_ref())
        .expect("the failure event builds");
    Arc::new(event)
}

pub(super) fn failure_event(
    fixture: &LegacyFixture,
    error: &ProxyHookError,
    metadata: IndexMap<String, Json>,
    options: FailureOptions<'_>,
) -> Arc<LoggerEvent> {
    let payload = Arc::new(failure_payload(error, options.call_id));
    delivered_event(fixture, &payload, metadata, options)
}

pub(super) async fn deliver_failure(
    fixture: &LegacyFixture,
    error: &ProxyHookError,
    metadata: IndexMap<String, Json>,
    options: FailureOptions<'_>,
) -> Arc<LoggerEvent> {
    let event = failure_event(fixture, error, metadata, options);
    fixture
        .limiter
        .failure
        .async_log_failure_event(Arc::clone(&event))
        .await
        .expect("the failure logs");
    event
}

pub(super) async fn deliver_event(fixture: &LegacyFixture, event: Arc<LoggerEvent>) {
    fixture
        .limiter
        .failure
        .async_log_failure_event(event)
        .await
        .expect("the failure logs");
}

pub(super) fn upstream_error(message: &str) -> ProxyHookError {
    proxy_error(500, String::from(message), BTreeMap::new())
}

pub(super) fn upstream_error_with_headers(headers: &[(&str, &str)]) -> ProxyHookError {
    let map = headers
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<String, String>>();
    proxy_error(500, String::from("upstream failed"), map)
}
