#![cfg(test)]

use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use rstest::rstest;
use url::Url;

use super::super::observer::PromptCacheObserver;
use super::super::{
    CacheObservation, ObservationCache, ObservationParser, ObservedCache, ObservedPrefix,
    WireRequest,
};
use super::PromptCacheLogger;
use crate::callback_logger::CallbackLogger as CallbackLoggerTrait;
use crate::callback_logger::error::LoggerError;
use crate::callback_logger::event::{LoggerEvent, SuccessCall, UpstreamExchange, UpstreamRequest};
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use crate::logging_state::types::{CallbackPolicy, DynamicCallbacks, RequestLoggingFlags};
use crate::logging_state::{LoggingInit, LoggingState};
use crate::logging_success::delivery::upstream_exchange;
use crate::logging_success::dispatch::dispatch_success_handlers;
use crate::logging_success::handler::SuccessHandler;
use crate::logging_success::owned::OwnedSuccessHandler;
use crate::logging_success::ports::{StandardPayloadBuilder, StreamAssembler, SuccessClock};
use crate::logging_success::types::{SuccessMode, SuccessRequest, SuccessResult};
use crate::registry::CallbackRegistry;
use crate::registry::Registration;
use crate::registry::identity::CallbackIdentity;
use crate::registry::phases::CallbackList;
use crate::registry::sink::CallbackSink;

const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const SCOPE: &str = "scope-a";
const NATIVE_URL: &str = "https://api.anthropic.com/v1/messages";
const API_KEY: &str = "sk-ant-api03-key";
const NOW: f64 = 2_000.0;
const STARTED: i64 = 1_000;
const RETENTION_SECONDS: f64 = 86_400.0;
const BODY: &str = r#"{"model":"claude-3-5-sonnet","messages":[{"role":"user","content":[{"type":"text","text":"a","cache_control":{"type":"ephemeral"}}]}]}"#;
const RESPONSE: &str = r#"{"model":"claude-3-5-sonnet","usage":{"prompt_tokens":1000,"prompt_tokens_details":{"cached_tokens":0,"cache_creation_tokens":100,"cache_creation_token_details":{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":0}}},"choices":[{"finish_reason":"stop"}]}"#;
const PAYLOAD: &str = r#"{"id":"chatcmpl-1","trace_id":"trace-1","session_id":"session-1","call_type":"anthropic_messages","custom_llm_provider":"anthropic","stream":false,"response_cost":0.5,"status":"success","status_fields":{"llm_api_status":"success","guardrail_status":"not_run"},"total_tokens":1010,"prompt_tokens":1000,"completion_tokens":10,"startTime":1704067200.0,"endTime":1704067201.5,"completionStartTime":1704067200.5,"response_time":1.0,"model_map_information":{},"model":"claude-3-5-sonnet","model_id":"deployment-1","api_base":"https://api.anthropic.com","metadata":{"user_api_key_hash":"caller-1"},"saved_cache_cost":0.0,"request_tags":[],"model_parameters":{},"hidden_params":{}}"#;

fn payload() -> StandardLoggingPayload {
    serde_json::from_str(PAYLOAD).unwrap()
}

fn payload_replacing(from: &str, to: &str) -> StandardLoggingPayload {
    serde_json::from_str(&PAYLOAD.replace(from, to)).unwrap()
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn starts_at(second: i64) -> DateTime<FixedOffset> {
    DateTime::from_timestamp(second, 0).unwrap().fixed_offset()
}

fn evidence() -> ObservedCache {
    ObservedCache {
        prefix: ObservedPrefix {
            fingerprint: FINGERPRINT.to_owned(),
            fingerprints: vec![FINGERPRINT.to_owned()],
        },
        ttl_seconds: 300,
        scope: SCOPE.to_owned(),
        cached_tokens: 100,
        cache_creation_tokens: 100,
    }
}

struct Write {
    key: String,
    value: Json,
    ttl: f64,
    local_only: bool,
}

struct FakeCache {
    entries: Mutex<IndexMap<String, Json>>,
    writes: Mutex<Vec<Write>>,
    redis: bool,
}

impl FakeCache {
    fn new(redis: bool) -> Self {
        Self {
            entries: Mutex::new(IndexMap::new()),
            writes: Mutex::new(Vec::new()),
            redis,
        }
    }

    fn write_count(&self) -> usize {
        self.writes.lock().unwrap().len()
    }
}

#[async_trait]
impl ObservationCache for FakeCache {
    async fn get(&self, key: &str) -> Option<Json> {
        self.entries.lock().unwrap().get(key).cloned()
    }

    async fn set(&self, key: &str, value: &Json, ttl_seconds: f64, local_only: bool) {
        self.writes.lock().unwrap().push(Write {
            key: key.to_owned(),
            value: value.clone(),
            ttl: ttl_seconds,
            local_only,
        });
        if !local_only {
            self.entries
                .lock()
                .unwrap()
                .insert(key.to_owned(), value.clone());
        }
    }

    fn has_redis(&self) -> bool {
        self.redis
    }
}

struct Seen {
    url: Url,
    headers: HeaderMap,
    body: Vec<u8>,
    response: Json,
    caller: String,
    deployment: String,
}

struct FakeParser {
    observed: Option<ObservedCache>,
    seen: Mutex<Vec<Seen>>,
}

impl FakeParser {
    fn new(observed: Option<ObservedCache>) -> Arc<Self> {
        Arc::new(Self {
            observed,
            seen: Mutex::new(Vec::new()),
        })
    }

    fn seen_count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }
}

impl ObservationParser for FakeParser {
    fn parse(
        &self,
        wire: &WireRequest<'_>,
        response: &Json,
        caller_key_hash: &str,
        deployment_id: &str,
    ) -> Option<ObservedCache> {
        self.seen.lock().unwrap().push(Seen {
            url: wire.url.clone(),
            headers: wire.headers.clone(),
            body: wire.body.to_vec(),
            response: response.clone(),
            caller: caller_key_hash.to_owned(),
            deployment: deployment_id.to_owned(),
        });
        self.observed.clone()
    }
}

fn logger_over(fake: &Arc<FakeCache>, parser: &Arc<FakeParser>, now: f64) -> PromptCacheLogger {
    let cache: Arc<FakeCache> = Arc::clone(fake);
    let cache_port: Arc<dyn ObservationCache> = cache;
    let parser_port: Arc<dyn ObservationParser> = Arc::<FakeParser>::clone(parser);
    PromptCacheLogger {
        observer: Arc::new(PromptCacheObserver {
            cache: cache_port,
            parser: parser_port,
            clock: Arc::new(move || now),
        }),
    }
}

fn anthropic_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static("api.anthropic.com"));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert("x-api-key", HeaderValue::from_static(API_KEY));
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    headers
}

fn upstream(status_code: u16) -> Arc<UpstreamExchange> {
    Arc::new(UpstreamExchange {
        request: UpstreamRequest {
            url: Url::parse(NATIVE_URL).unwrap(),
            headers: anthropic_headers(),
            body: BODY.as_bytes().to_vec(),
        },
        status_code,
    })
}

fn started_details() -> IndexMap<String, Json> {
    let mut details = IndexMap::new();
    let _previous = details.insert(
        "first_api_call_start_time".to_owned(),
        Json::Text(starts_at(STARTED).to_rfc3339()),
    );
    details
}

fn success_call(
    details: IndexMap<String, Json>,
    upstream: Option<Arc<UpstreamExchange>>,
) -> Arc<SuccessCall> {
    Arc::new(SuccessCall {
        call_details: details,
        response: json(RESPONSE),
        message_logging_redacted: false,
        upstream,
    })
}

fn logger_event(stream: bool) -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(payload()),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream,
        guardrail_snapshot: None,
    })
}

fn entry_key() -> String {
    format!("prompt-cache-observation:{SCOPE}:{FINGERPRINT}")
}

fn decode(value: &Json) -> CacheObservation {
    let Json::Text(text) = value else {
        panic!("the observer stores the serialized observation");
    };
    serde_json::from_str(text).unwrap()
}

async fn assert_rejected(details: IndexMap<String, Json>, stream: bool) {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let call = success_call(details, Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(stream), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 0);
    assert_eq!(parser.seen_count(), 0);
}

#[test]
fn prompt_cache_logger_is_named_and_reads_call_details() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(None);
    let logger = logger_over(&cache, &parser, NOW);
    assert_eq!(logger.callback_name(), "PromptCacheObserver");
    assert!(logger.reads_call_details());
}

#[tokio::test]
async fn prompt_cache_logger_success_call_stores_observation() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let mut details = started_details();
    let _previous_hit = details.insert("cache_hit".to_owned(), Json::Bool(false));
    let _previous_complete = details.insert(
        "prompt_cache_response_complete".to_owned(),
        Json::Bool(false),
    );
    let call = success_call(details, Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    let writes = cache.writes.lock().unwrap();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].key, entry_key());
    assert_eq!(writes[0].ttl.to_bits(), RETENTION_SECONDS.to_bits());
    assert!(!writes[0].local_only);
    let stored = decode(&writes[0].value);
    drop(writes);
    assert_eq!(stored.fingerprint, FINGERPRINT);
    assert_eq!(stored.cached_tokens, 100);
    assert_eq!(stored.observed_at.to_bits(), NOW.to_bits());
    assert_eq!(stored.expires_at.to_bits(), 1_300.0_f64.to_bits());
    let seen = parser.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].url, Url::parse(NATIVE_URL).unwrap());
    assert_eq!(seen[0].headers, anthropic_headers());
    assert_eq!(seen[0].body.as_slice(), BODY.as_bytes());
    assert_eq!(seen[0].response, json(RESPONSE));
    assert_eq!(seen[0].caller, "caller-1");
    assert_eq!(seen[0].deployment, "deployment-1");
}

#[tokio::test]
async fn prompt_cache_logger_without_exchange_stores_nothing() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let call = success_call(started_details(), None);
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 0);
    assert_eq!(parser.seen_count(), 0);
}

#[tokio::test]
async fn prompt_cache_logger_cache_hit_stores_nothing() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let mut details = started_details();
    let _previous = details.insert("cache_hit".to_owned(), Json::Bool(true));
    let call = success_call(details, Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 0);
    assert_eq!(parser.seen_count(), 0);
}

#[tokio::test]
async fn prompt_cache_logger_non_200_status_stores_nothing() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let call = success_call(started_details(), Some(upstream(429)));
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 0);
    assert_eq!(parser.seen_count(), 0);
}

#[tokio::test]
async fn prompt_cache_logger_incomplete_stream_stores_nothing() {
    let mut details = started_details();
    let _previous = details.insert(
        "prompt_cache_response_complete".to_owned(),
        Json::Bool(false),
    );
    assert_rejected(details, true).await;
}

#[tokio::test]
async fn prompt_cache_logger_complete_stream_stores_observation() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let mut details = started_details();
    let _previous = details.insert(
        "prompt_cache_response_complete".to_owned(),
        Json::Bool(true),
    );
    let call = success_call(details, Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(true), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 1);
    assert_eq!(parser.seen_count(), 1);
}

#[tokio::test]
async fn prompt_cache_logger_defaults_absent_completion_fields() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let call = success_call(started_details(), Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 1);
}

#[tokio::test]
async fn prompt_cache_logger_rejects_stream_with_absent_completion_field() {
    assert_rejected(started_details(), true).await;
}

#[tokio::test]
async fn prompt_cache_logger_defaults_null_completion_fields() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let mut details = started_details();
    let _previous_hit = details.insert("cache_hit".to_owned(), Json::Null);
    let _previous_complete =
        details.insert("prompt_cache_response_complete".to_owned(), Json::Null);
    let call = success_call(details, Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 1);
}

#[tokio::test]
async fn prompt_cache_logger_rejects_stream_with_null_completion_field() {
    let mut details = started_details();
    let _previous = details.insert("prompt_cache_response_complete".to_owned(), Json::Null);
    assert_rejected(details, true).await;
}

#[tokio::test]
async fn prompt_cache_logger_future_start_stores_nothing() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let mut details = IndexMap::new();
    let _previous = details.insert(
        "first_api_call_start_time".to_owned(),
        Json::Text(starts_at(3_000).to_rfc3339()),
    );
    let call = success_call(details, Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 0);
    assert_eq!(parser.seen_count(), 1);
}

#[tokio::test]
async fn prompt_cache_logger_rejects_missing_start_time() {
    assert_rejected(IndexMap::new(), false).await;
}

#[tokio::test]
async fn prompt_cache_logger_rejects_null_start_time() {
    let mut details = IndexMap::new();
    let _previous = details.insert("first_api_call_start_time".to_owned(), Json::Null);
    assert_rejected(details, false).await;
}

#[tokio::test]
async fn prompt_cache_logger_rejects_non_string_start_time() {
    let mut details = IndexMap::new();
    let _previous = details.insert("first_api_call_start_time".to_owned(), json("12"));
    assert_rejected(details, false).await;
}

#[tokio::test]
async fn prompt_cache_logger_rejects_malformed_start_time() {
    let mut details = started_details();
    let _previous = details.insert(
        "first_api_call_start_time".to_owned(),
        Json::Text("yesterday".to_owned()),
    );
    assert_rejected(details, false).await;
}

#[rstest]
#[case::number("1")]
#[case::text(r#""yes""#)]
#[case::list("[]")]
#[case::object("{}")]
#[tokio::test]
async fn prompt_cache_logger_rejects_wrong_cache_hit_type(#[case] raw: &str) {
    let mut details = started_details();
    let _previous = details.insert("cache_hit".to_owned(), json(raw));
    assert_rejected(details, false).await;
}

#[rstest]
#[case::number("1")]
#[case::text(r#""yes""#)]
#[case::list("[]")]
#[case::object("{}")]
#[tokio::test]
async fn prompt_cache_logger_rejects_wrong_completion_type(#[case] raw: &str) {
    let mut details = started_details();
    let _previous = details.insert("prompt_cache_response_complete".to_owned(), json(raw));
    assert_rejected(details, false).await;
}

#[tokio::test]
async fn prompt_cache_logger_foreign_payload_stores_nothing() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(Some(evidence()));
    let logger = logger_over(&cache, &parser, NOW);
    let foreign_payload = payload_replacing(
        r#""call_type":"anthropic_messages""#,
        r#""call_type":"completion""#,
    );
    let event = Arc::new(LoggerEvent {
        payload: Arc::new(foreign_payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    });
    let call = success_call(started_details(), Some(upstream(200)));
    logger.async_log_success_call(event, call).await.unwrap();
    assert_eq!(cache.write_count(), 0);
    assert_eq!(parser.seen_count(), 0);
}

#[tokio::test]
async fn prompt_cache_logger_unparsable_exchange_stores_nothing() {
    let cache = Arc::new(FakeCache::new(false));
    let parser = FakeParser::new(None);
    let logger = logger_over(&cache, &parser, NOW);
    let call = success_call(started_details(), Some(upstream(200)));
    logger
        .async_log_success_call(logger_event(false), call)
        .await
        .unwrap();
    assert_eq!(cache.write_count(), 0);
    assert_eq!(parser.seen_count(), 1);
}

#[test]
fn prompt_cache_logger_upstream_exchange_requires_request_and_response() {
    let request = UpstreamRequest {
        url: Url::parse(NATIVE_URL).unwrap(),
        headers: anthropic_headers(),
        body: BODY.as_bytes().to_vec(),
    };
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    let exchange = upstream_exchange(Some(&request), Some(&response)).expect("the paired exchange");
    assert_eq!(exchange.status_code, 200);
    assert_eq!(exchange.request.url, request.url);
    assert_eq!(exchange.request.headers, request.headers);
    assert_eq!(exchange.request.body, request.body);
    assert!(upstream_exchange(Some(&request), None).is_none());
    assert!(upstream_exchange(None, Some(&response)).is_none());
    assert!(upstream_exchange(None, None).is_none());
}

#[derive(Default)]
struct RecordedExchanges(Mutex<Vec<Option<Arc<UpstreamExchange>>>>);

struct ExchangeLogger {
    calls: Arc<RecordedExchanges>,
}

#[async_trait]
impl CallbackLoggerTrait for ExchangeLogger {
    fn callback_name(&self) -> &'static str {
        "exchange-test"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        _event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        self.calls.0.lock().unwrap().push(call.upstream.clone());
        Ok(())
    }
}

struct NoPayload;

impl StandardPayloadBuilder for NoPayload {
    fn build(
        &self,
        _state: &LoggingState,
        _response: &Json,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        None
    }
}

struct NoStreamAssembly;

impl StreamAssembler for NoStreamAssembly {
    fn assemble(
        &self,
        _state: &LoggingState,
        _result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        None
    }
}

struct TestClock;

impl SuccessClock for TestClock {
    fn now(&self) -> DateTime<FixedOffset> {
        starts_at(STARTED + 2)
    }
}

fn dispatch_state() -> LoggingState {
    let init = LoggingInit {
        model: "claude-3-5-sonnet".to_owned(),
        call_type: "anthropic_messages".to_owned(),
        start_time: starts_at(STARTED),
        litellm_call_id: "call-1".to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(false),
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
        &Redactor::new(16).unwrap(),
        || "trace-generated".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

#[rstest]
#[case::paired(true, true, true)]
#[case::request_only(true, false, false)]
#[case::response_only(false, true, false)]
#[tokio::test]
async fn prompt_cache_success_delivery_carries_only_paired_exchange(
    #[case] has_request: bool,
    #[case] has_response: bool,
    #[case] expects_exchange: bool,
) {
    let calls = Arc::new(RecordedExchanges::default());
    let logger = Arc::new(ExchangeLogger {
        calls: Arc::clone(&calls),
    });
    let mut registry = CallbackRegistry::new(1);
    let registration = registry.register(
        CallbackIdentity {
            class_name: logger.callback_name().to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(logger),
        CallbackList::Success,
    );
    assert_eq!(registration, Registration::Registered);
    let handler = OwnedSuccessHandler {
        registry: Arc::new(RwLock::new(registry)),
        payload_builder: Arc::new(NoPayload),
        stream_assembler: Arc::new(NoStreamAssembly),
        clock: Arc::new(TestClock),
        excluded_fields: Vec::new(),
        known_callback: Arc::new(|_name: &str| false),
        privacy: Arc::new(Settings::default()),
        cost: None,
    };
    let mut state = dispatch_state();
    let request = upstream(200).request.clone();
    if has_request {
        state.upstream_request = Some(request.clone());
    }
    if has_response {
        state.httpx_response = Some(UpstreamResponse {
            status: 201,
            headers: HeaderMap::new(),
            body: b"response-body".to_vec(),
        });
    }
    let event_request = SuccessRequest {
        result: SuccessResult::Chat(json(r#"{"id":"response-1"}"#)),
        start_time: Some(starts_at(STARTED)),
        end_time: Some(starts_at(STARTED + 2)),
        cache_hit: Some(false),
        prefer_async_handlers: true,
        standard_logging_object: Some(payload()),
        guardrail_snapshot: None,
    };
    let mut correlation = CorrelationContext::default();
    dispatch_success_handlers(
        &SuccessHandler::from(&handler),
        &mut state,
        &mut correlation,
        &event_request,
    )
    .await;
    let recorded = calls.0.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].is_some(), expects_exchange);
    if expects_exchange {
        let exchange = recorded[0].as_ref().expect("the request and response pair");
        assert_eq!(exchange.request.url, request.url);
        assert_eq!(exchange.request.headers, request.headers);
        assert_eq!(exchange.request.body, request.body);
        assert_eq!(exchange.status_code, 201);
    }
}
