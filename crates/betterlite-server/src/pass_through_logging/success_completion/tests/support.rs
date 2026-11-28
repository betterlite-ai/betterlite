use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::ports::StandardPayloadBuilder;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_logging::passthrough_logging_state::response::{
    PassThroughResponse, UpstreamBodyText,
};
use betterlite_logging::passthrough_logging_state::usage::PassThroughCallState;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use indexmap::IndexMap;
use url::Url;

use crate::pass_through_logging::provider_dispatch::dispatcher::NormalizedPassthroughPayload;
use crate::pass_through_logging::provider_dispatch::error::ProviderLogError;
use crate::pass_through_logging::provider_dispatch::input::{
    PassThroughResponseBody, ProviderLogInput,
};
use crate::pass_through_logging::success_completion::completion::{
    PassThroughSuccessCompletion, PassthroughNormalizer,
};
use crate::pass_through_logging::success_completion::early_exit::{
    AssemblyAiCall, AssemblyAiRelayLogging, EarlyExitHandlers, TinyfishRunBilling,
    TinyfishRunStart, TranscribeJobScheduler, TranscribeScheduleCall,
};
use crate::pass_through_logging::success_completion::exchange::{ExchangeBody, UpstreamExchange};
use crate::pass_through_logging::success_completion::input::CompletionInput;
use crate::pass_through_logging::success_completion::state::{
    PAYLOAD_KEY, PassThroughRequestState,
};
use crate::passthrough::PassthroughLogPayload;

const LOGGING_INIT: &str = r#"{"model":"fixture-model","call_type":"pass_through_endpoint","start_time":"2024-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"function-1","stream":false}"#;

pub(crate) fn completion(
    normalizer: Arc<dyn PassthroughNormalizer>,
    tinyfish: Arc<dyn TinyfishRunBilling>,
    assemblyai: Arc<dyn AssemblyAiRelayLogging>,
    transcribe: Arc<dyn TranscribeJobScheduler>,
) -> PassThroughSuccessCompletion {
    PassThroughSuccessCompletion::new(
        Arc::new(PassThroughEndpointLogging {
            injected_log_dispatch: None,
        }),
        normalizer,
        EarlyExitHandlers {
            tinyfish,
            assemblyai,
            transcribe,
        },
    )
}

pub(crate) fn quiet_completion(
    normalizer: Arc<dyn PassthroughNormalizer>,
) -> (
    PassThroughSuccessCompletion,
    Arc<FakeTinyfish>,
    Arc<FakeAssemblyAi>,
    Arc<FakeTranscribe>,
) {
    let tinyfish = FakeTinyfish::new(true, true);
    let assemblyai = FakeAssemblyAi::new(true);
    let transcribe = FakeTranscribe::new();
    let built = completion(
        normalizer,
        Arc::clone(&tinyfish),
        Arc::clone(&assemblyai),
        Arc::clone(&transcribe),
    );
    (built, tinyfish, assemblyai, transcribe)
}

pub(crate) fn logging_state() -> LoggingState {
    let init: LoggingInit = serde_json::from_str(LOGGING_INIT).expect("a valid logging init");
    let redactor = Redactor::new(16).expect("a valid redactor");
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("a valid logging state")
}

pub(crate) fn stream_logging_object(
    dispatch: Arc<dyn StreamSuccessDispatch>,
) -> StreamLoggingObject {
    StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging: logging_state(),
            correlation: CorrelationContext::default(),
        })),
        dispatch,
    }
}

pub(crate) fn timestamp(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).expect("a valid timestamp")
}

pub(crate) fn start_time() -> DateTime<FixedOffset> {
    timestamp("2024-01-01T00:00:00+00:00")
}

pub(crate) fn end_time() -> DateTime<FixedOffset> {
    timestamp("2024-01-01T00:00:01+00:00")
}

#[derive(Clone)]
pub(crate) struct DispatchRecord {
    pub(crate) result: SuccessResult,
    pub(crate) start_time: DateTime<FixedOffset>,
    pub(crate) end_time: DateTime<FixedOffset>,
    pub(crate) cache_hit: bool,
    pub(crate) kwargs: PassThroughLoggingKwargs,
}

pub(crate) struct RecordedDispatch {
    calls: Mutex<Vec<DispatchRecord>>,
}

impl RecordedDispatch {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn records(&self) -> Vec<DispatchRecord> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl StreamSuccessDispatch for RecordedDispatch {
    async fn dispatch_success(&self, call: StreamSuccessCall<'_>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(DispatchRecord {
                result: call.result,
                start_time: call.start_time,
                end_time: call.end_time,
                cache_hit: call.cache_hit,
                kwargs: call.kwargs.clone(),
            });
    }
}

pub(crate) struct NormalizeRecord {
    pub(crate) status_code: u16,
    pub(crate) response_headers: HeaderMap,
    pub(crate) body: UpstreamBodyText,
    pub(crate) request_method: String,
    pub(crate) request_url: Url,
    pub(crate) request_headers: HeaderMap,
    pub(crate) call_log_marker: Option<Json>,
    pub(crate) payload_on_logging_obj: bool,
    pub(crate) response_body: Option<PassThroughResponseBody>,
    pub(crate) request_body: JsonMap,
    pub(crate) url_route: String,
    pub(crate) result: String,
    pub(crate) start_time: DateTime<FixedOffset>,
    pub(crate) end_time: DateTime<FixedOffset>,
    pub(crate) cache_hit: bool,
    pub(crate) custom_llm_provider: Option<String>,
    pub(crate) kwargs: PassThroughLoggingKwargs,
}

pub(crate) struct FakeNormalizer {
    outcome: Mutex<Option<Result<NormalizedPassthroughPayload, ProviderLogError>>>,
    inputs: Mutex<Vec<NormalizeRecord>>,
}

impl FakeNormalizer {
    pub(crate) fn returning(
        response: Option<PassThroughResponse>,
        kwargs: PassThroughLoggingKwargs,
    ) -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(Some(Ok(NormalizedPassthroughPayload {
                // ast-grep-ignore: no-long-names - LiteLLM's return_dict key
                standard_logging_response_object: response,
                kwargs,
            }))),
            inputs: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn failing(error: ProviderLogError) -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(Some(Err(error))),
            inputs: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn records(&self) -> Vec<NormalizeRecord> {
        self.inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

#[async_trait]
impl PassthroughNormalizer for FakeNormalizer {
    async fn normalize(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<NormalizedPassthroughPayload, ProviderLogError> {
        self.inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record_normalize(&input));
        let outcome = self
            .outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match outcome {
            Some(result) => result,
            None => Err(ProviderLogError::NotBuilt { branch: "fixture" }),
        }
    }
}

fn record_normalize(input: &ProviderLogInput<'_>) -> NormalizeRecord {
    NormalizeRecord {
        status_code: input.response.status_code.as_u16(),
        response_headers: input.response.response_headers.clone(),
        body: input.response.body.clone(),
        request_method: input.request_method.to_owned(),
        request_url: input.request_url.clone(),
        request_headers: input.request_headers.clone(),
        call_log_marker: input.call_log.model_call_details.get("marker").cloned(),
        payload_on_logging_obj: input
            .logging_obj
            .read(&mut |state| state.model_call_details.contains_key(PAYLOAD_KEY))
            .unwrap_or(false),
        response_body: input.response_body.clone(),
        request_body: input.request_body.clone(),
        url_route: input.url_route.to_owned(),
        result: input.result.to_owned(),
        start_time: input.start_time,
        end_time: input.end_time,
        cache_hit: input.cache_hit,
        custom_llm_provider: input.custom_llm_provider.map(str::to_owned),
        kwargs: input.kwargs.clone(),
    }
}

#[derive(Clone)]
pub(crate) struct TinyfishRecord {
    pub(crate) response_body: Option<Json>,
    pub(crate) logging_obj: Arc<StreamLoggingObject>,
    pub(crate) result: String,
    pub(crate) start_time: DateTime<FixedOffset>,
    pub(crate) cache_hit: bool,
    pub(crate) kwargs: PassThroughLoggingKwargs,
}

pub(crate) struct FakeTinyfish {
    should_log: bool,
    async_route: bool,
    calls: Mutex<Vec<TinyfishRecord>>,
}

impl FakeTinyfish {
    pub(crate) fn new(should_log: bool, async_route: bool) -> Arc<Self> {
        Arc::new(Self {
            should_log,
            async_route,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn records(&self) -> Vec<TinyfishRecord> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl TinyfishRunBilling for FakeTinyfish {
    fn should_log_request(&self, _method: &Method, _url_route: &str) -> bool {
        self.should_log
    }

    fn is_run_async_route(&self, _url_route: &str) -> bool {
        self.async_route
    }

    fn start_async_run_billing(&self, call: TinyfishRunStart<'_>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(TinyfishRecord {
                response_body: call.response_body.cloned(),
                logging_obj: call.logging_obj,
                result: call.result.to_owned(),
                start_time: call.start_time,
                cache_hit: call.cache_hit,
                kwargs: call.kwargs.clone(),
            });
    }
}

#[derive(Clone)]
pub(crate) struct AssemblyAiRecord {
    pub(crate) request_method: String,
    pub(crate) response_body: Json,
    pub(crate) url_route: String,
    pub(crate) result: String,
    pub(crate) start_time: DateTime<FixedOffset>,
    pub(crate) end_time: DateTime<FixedOffset>,
    pub(crate) cache_hit: bool,
    pub(crate) kwargs: PassThroughLoggingKwargs,
}

pub(crate) struct FakeAssemblyAi {
    should_log: bool,
    calls: Mutex<Vec<AssemblyAiRecord>>,
}

impl FakeAssemblyAi {
    pub(crate) fn new(should_log: bool) -> Arc<Self> {
        Arc::new(Self {
            should_log,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn records(&self) -> Vec<AssemblyAiRecord> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl AssemblyAiRelayLogging for FakeAssemblyAi {
    fn should_log_request(&self, _method: &Method) -> bool {
        self.should_log
    }

    fn log(&self, call: AssemblyAiCall<'_>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(AssemblyAiRecord {
                request_method: call.exchange.request_method.as_str().to_owned(),
                response_body: call.response_body,
                url_route: call.url_route.to_owned(),
                result: call.result.to_owned(),
                start_time: call.start_time,
                end_time: call.end_time,
                cache_hit: call.cache_hit,
                kwargs: call.kwargs.clone(),
            });
    }
}

pub(crate) struct TranscribeRecord {
    pub(crate) request_method: String,
    pub(crate) request_headers: HeaderMap,
    pub(crate) response_body: Option<JsonMap>,
    pub(crate) logging_obj: Arc<StreamLoggingObject>,
    pub(crate) url_route: String,
    pub(crate) result: String,
    pub(crate) start_time: DateTime<FixedOffset>,
    pub(crate) end_time: DateTime<FixedOffset>,
    pub(crate) cache_hit: bool,
    pub(crate) request_body: JsonMap,
    pub(crate) log: Arc<dyn StreamSuccessDispatch>,
    pub(crate) kwargs: PassThroughLoggingKwargs,
    pub(crate) payload: Json,
}

#[derive(Default)]
pub(crate) struct FakeTranscribe {
    calls: Mutex<Vec<TranscribeRecord>>,
}

impl FakeTranscribe {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn records(&self) -> Vec<TranscribeRecord> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

impl TranscribeJobScheduler for FakeTranscribe {
    fn schedule(&self, call: TranscribeScheduleCall<'_>) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(TranscribeRecord {
                request_method: call.exchange.request_method.as_str().to_owned(),
                request_headers: call.exchange.request_headers.clone(),
                response_body: call.response_body.cloned(),
                logging_obj: call.logging_obj,
                url_route: call.url_route.to_owned(),
                result: call.result.to_owned(),
                start_time: call.start_time,
                end_time: call.end_time,
                cache_hit: call.cache_hit,
                request_body: call.request_body.clone(),
                log: call.log,
                kwargs: call.kwargs.clone(),
                payload: call.payload.to_json(),
            });
    }
}

pub(crate) fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a valid header name"),
            HeaderValue::from_str(value).expect("a valid header value"),
        );
    }
    map
}

pub(crate) fn exchange(
    method: &str,
    url: &str,
    body: ExchangeBody,
    request_headers: HeaderMap,
    response_headers: HeaderMap,
) -> UpstreamExchange {
    UpstreamExchange {
        status_code: 200,
        response_headers,
        request_method: Method::from_bytes(method.as_bytes()).expect("a valid method"),
        request_url: Url::parse(url).expect("a valid url"),
        request_headers,
        body,
    }
}

pub(crate) fn payload() -> PassthroughLogPayload {
    PassthroughLogPayload {
        url: "https://api.example.test/v1/widgets".to_owned(),
        request_method: Some("POST".to_owned()),
        request_body: None,
        response_body: None,
        cost_per_request: None,
    }
}

pub(crate) fn kwargs_of(entries: &[(&str, Json)]) -> PassThroughLoggingKwargs {
    let mut map = IndexMap::new();
    for (key, value) in entries {
        map.insert((*key).to_owned(), value.clone());
    }
    PassThroughLoggingKwargs { entries: map }
}

pub(crate) fn json_of(source: &str) -> Json {
    serde_json::from_str(source).expect("valid JSON")
}

pub(crate) struct Fixture {
    pub(crate) logging_obj: Arc<StreamLoggingObject>,
    pub(crate) call_log: LoggingState,
    pub(crate) upstream: UpstreamExchange,
    pub(crate) response_body: Option<PassThroughResponseBody>,
    pub(crate) url_route: String,
    pub(crate) result: String,
    pub(crate) start_time: DateTime<FixedOffset>,
    pub(crate) end_time: DateTime<FixedOffset>,
    pub(crate) cache_hit: bool,
    pub(crate) request_body: JsonMap,
    pub(crate) custom_llm_provider: Option<String>,
    pub(crate) state: PassThroughRequestState,
    pub(crate) kwargs: PassThroughLoggingKwargs,
}

impl Fixture {
    pub(crate) fn new(dispatch: Arc<dyn StreamSuccessDispatch>, url_route: &str) -> Self {
        Self {
            logging_obj: Arc::new(stream_logging_object(dispatch)),
            call_log: logging_state(),
            upstream: exchange(
                "POST",
                url_route,
                ExchangeBody::Bytes(bytes::Bytes::from_static(b"{}")),
                HeaderMap::new(),
                HeaderMap::new(),
            ),
            response_body: None,
            url_route: url_route.to_owned(),
            result: String::new(),
            start_time: start_time(),
            end_time: end_time(),
            cache_hit: false,
            request_body: JsonMap::new(),
            custom_llm_provider: None,
            state: PassThroughRequestState {
                call: PassThroughCallState::default(),
                payload: payload(),
            },
            kwargs: PassThroughLoggingKwargs::default(),
        }
    }

    pub(crate) fn input(&mut self) -> CompletionInput<'_> {
        CompletionInput {
            logging_obj: Arc::clone(&self.logging_obj),
            call_log: &mut self.call_log,
            upstream: &self.upstream,
            response_body: self.response_body.clone(),
            url_route: &self.url_route,
            result: &self.result,
            start_time: self.start_time,
            end_time: self.end_time,
            cache_hit: self.cache_hit,
            request_body: self.request_body.clone(),
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            state: &mut self.state,
            kwargs: self.kwargs.clone(),
        }
    }

    pub(crate) fn details(&self, key: &str) -> Option<Json> {
        details_of(&self.logging_obj, key)
    }
}

pub(crate) fn details_of(logging_obj: &StreamLoggingObject, key: &str) -> Option<Json> {
    logging_obj.read(&mut |state| state.model_call_details.get(key).cloned())?
}

// A payload builder that never produces a standard payload; the adapters only pass it on.
pub(crate) struct NoopPayloadBuilder;

impl StandardPayloadBuilder for NoopPayloadBuilder {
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
