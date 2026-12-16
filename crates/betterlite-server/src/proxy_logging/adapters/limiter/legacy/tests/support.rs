use std::collections::BTreeMap;
use std::slice;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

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
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::exporter_options::redaction::ResponseStamp;
use betterlite_logging::fields::payload::StandardLoggingPayload;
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
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::clock::LegacyClock;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::{
    LegacyCacheValue, MinuteCounter,
};
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::verbose::VerboseConsole;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset, TimeDelta};
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;

use super::super::admissions::ADMISSION_METADATA_KEY;
use super::super::handler::RATE_LIMIT_REJECTION_MESSAGE;
use super::super::{
    CLASS_NAME, LegacyLimiter, LegacyLimiterInputs, legacy_limiter, legacy_limiter_with_ports,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pre_call_hook::walk::ports::{PreCallMode, PreCallRequest};
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::error::proxy_error;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::support_guardrails::guardrail_pre_call;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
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

pub(super) struct ManualLegacyClock {
    now: Mutex<DateTime<FixedOffset>>,
}

impl ManualLegacyClock {
    pub(super) fn new(now: DateTime<FixedOffset>) -> Self {
        Self {
            now: Mutex::new(now),
        }
    }

    pub(super) fn set(&self, now: DateTime<FixedOffset>) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) = now;
    }

    pub(super) fn advance(&self, seconds: i64) {
        let current = self.now();
        let next = current
            .checked_add_signed(TimeDelta::seconds(seconds))
            .expect("the manual clock does not overflow");
        self.set(next);
    }
}

impl LegacyClock for ManualLegacyClock {
    fn now(&self) -> DateTime<FixedOffset> {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner)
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

pub(super) fn fixture_with_clock(clock: Arc<dyn LegacyClock>) -> LegacyFixture {
    fixture_with_ports(
        Arc::new(RouterHandle::new(None)),
        false,
        clock,
        recording_console(),
    )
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
    parsed.id = call_id.to_owned();
    parsed.litellm_call_id = Some(call_id.to_owned());
    parsed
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
    assert!(
        !exception
            .headers
            .contains_key("x-betterlite-legacy-limiter-rejected")
    );
    assert!(
        !exception
            .headers
            .contains_key("x-betterlite-legacy-limiter-rejection-token")
    );
}

pub(super) fn failure_metadata_only(data: &JsonMap) -> IndexMap<String, Json> {
    match data.get("metadata") {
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
    }
}

pub(super) fn failure_metadata_for(data: &JsonMap, hash: &str) -> IndexMap<String, Json> {
    let mut metadata = failure_metadata_only(data);
    let _previous = metadata.insert(String::from("user_api_key"), Json::Text(hash.to_owned()));
    metadata
}

pub(super) fn admission_token(data: &JsonMap) -> Option<String> {
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        return None;
    };
    let Some(JsonValue::Object(carrier)) = metadata.get(ADMISSION_METADATA_KEY) else {
        return None;
    };
    match carrier.get("token") {
        Some(JsonValue::String(token)) => Some(token.clone()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

pub(super) fn set_admission_token(data: &mut JsonMap, token: &str) {
    let Some(JsonValue::Object(metadata)) = data.get_mut("metadata") else {
        panic!("the request carries metadata");
    };
    let mut carrier = JsonMap::new();
    let _carrier_entry = carrier.insert(String::from("token"), JsonValue::String(token.to_owned()));
    let _metadata_entry = metadata.insert(
        ADMISSION_METADATA_KEY.to_owned(),
        JsonValue::Object(carrier),
    );
}

pub(super) async fn admit(
    data: &mut JsonMap,
    auth: &UserAPIKeyAuth,
    limiter: &LegacyLimiter,
) -> Result<(), ProxyHookError> {
    limiter
        .proxy_hook
        .pre_call(auth, data, CallType::Acompletion)
        .await
        .map(|_returned| ())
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

pub(super) struct FailureOptions<'delivery> {
    pub(super) call_id: &'delivery str,
    pub(super) excluded_fields: &'delivery [String],
    pub(super) redaction: RequestRedaction,
}

pub(super) const fn delivery_options<'delivery>(
    call_id: &'delivery str,
    excluded_fields: &'delivery [String],
) -> FailureOptions<'delivery> {
    FailureOptions {
        call_id,
        excluded_fields,
        redaction: RequestRedaction::LoggerDecides,
    }
}

pub(super) const fn plain_delivery() -> FailureOptions<'static> {
    delivery_options("", &[])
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

pub(super) fn failure_payload(error: &ProxyHookError, call_id: &str) -> StandardLoggingPayload {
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
    let error_str = exception.message.as_deref().unwrap_or_default();
    FailurePayloadSource::build(
        &builder,
        FailurePayloadInput {
            state: &state,
            exception: &exception,
            start_time: moment,
            end_time: moment,
            error_str,
        },
    )
    .expect("the failure payload builds")
}

pub(super) fn delivered_event(
    payload: StandardLoggingPayload,
    metadata: IndexMap<String, Json>,
    options: &FailureOptions<'_>,
    fixture: &LegacyFixture,
) -> LoggerEvent {
    FailureDelivery {
        payload: &Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        excluded_fields: options.excluded_fields,
        stamp: ResponseStamp {
            id: String::from("legacy-limiter-redaction"),
            created: 0,
        },
        request_redaction: options.redaction,
    }
    .event_for(fixture.limiter.failure.as_ref())
    .expect("the failure event builds")
}

pub(super) async fn deliver_failure(
    fixture: &LegacyFixture,
    error: &ProxyHookError,
    metadata: IndexMap<String, Json>,
    options: &FailureOptions<'_>,
) -> Arc<LoggerEvent> {
    let event = Arc::new(delivered_event(
        failure_payload(error, options.call_id),
        metadata,
        options,
        fixture,
    ));
    deliver_event(fixture, Arc::clone(&event)).await;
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
