#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::mem::take;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::error_body_call_id;
use betterlite_config::sections::logging_privacy;
use betterlite_config::sections::passthrough_request_policies::Settings as RequestSettings;
use betterlite_config::types::ProxyTrust;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_logging::passthrough_stream_lifecycle::cost_injection::StreamCostInjection;
use betterlite_logging::passthrough_stream_lifecycle::failure::{
    StreamFailure, StreamFailureDispatch,
};
use betterlite_logging::passthrough_stream_lifecycle::lifecycle::StreamLifecycle;
use betterlite_logging::passthrough_stream_lifecycle::partial_usage::AnthropicPartialUsage;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue, StreamRoute, StreamWork,
};
use betterlite_logging::passthrough_stream_logging::build::StreamLoggingInput;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState,
};
use betterlite_logging::passthrough_stream_logging::router::{
    AnthropicFrameProbe, StreamLoggingRouter,
};
use betterlite_logging::passthrough_stream_logging::tinyfish::{
    TinyfishCollectedChunks, TinyfishStreamBilling,
};
use betterlite_logging::passthrough_stream_logging::types::{
    CollectedChunksCall, CollectedChunksHandler, EndpointType as StreamEndpointType, HandlerError,
    HandlerOutcome, ProviderChunkHandlers,
};
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::{Admission, Rejection};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset, Utc};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use tokio_util::task::TaskTracker;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::super::super::request_prep::errors::{HookError, LoggingFailure, PassThroughError};
use super::super::super::request_prep::logging::{
    LoggingObjectFactory, LoggingObjectSpec, PassThroughLoggingObject,
};
use super::super::super::request_prep::prepare::{
    PassThroughClientPool, PassThroughDeps, RequestPrep,
};
use super::super::super::request_prep::send::UpstreamSender;
use super::super::super::request_prep::types::{
    FailureCause, FailureContext, IncomingBody, IncomingRequest, PassThroughArgs, PreCallInput,
    ProxyHooks, ResponseView,
};
use super::super::errors::HandlerFailure;
use super::super::ports::{CustomHeaders, SseByteStream, SseKeepalive};
use super::super::{HandlerDeps, HandlerSettings, PassThroughHandler, ReplyBody};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pass_through_logging::success_completion::test_support::{
    FakeNormalizer, NormalizeRecord, RecordedDispatch, quiet_completion,
};

pub(super) const HOOK_MESSAGE: &str = "the hook failed";

pub(super) fn handler_failure(context: FailureContext, cause: FailureCause) -> HandlerFailure {
    HandlerFailure {
        cause: Box::new(cause),
        context: Box::new(context),
        guardrail_data: None,
        traceback: String::new(),
        custom_llm_provider: None,
    }
}

pub(super) fn args(target: &str) -> PassThroughArgs {
    PassThroughArgs {
        target: target.to_owned(),
        custom_headers: HeaderMap::new(),
        custom_body: None,
        forward_headers: None,
        merge_query_params: None,
        query_params: None,
        default_query_params: None,
        stream: None,
        cost_per_request: None,
        custom_llm_provider: None,
        guardrails_config: None,
        timeout: None,
    }
}

pub(super) fn request(body: &str) -> IncomingRequest {
    IncomingRequest {
        method: Method::POST,
        headers: HeaderMap::new(),
        query_params: IndexMap::new(),
        body: IncomingBody {
            bytes: Bytes::copy_from_slice(body.as_bytes()),
            form: None,
        },
        signed_raw_body: None,
    }
}

pub(super) fn json(source: &str) -> Json {
    serde_json::from_str(source).expect("valid JSON")
}

pub(super) fn object_json(map: &JsonMap) -> Json {
    let value = serde_json::to_value(map).expect("a serializable object");
    serde_json::from_value(value).expect("a JSON decision value")
}

pub(super) fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a valid name"),
            HeaderValue::from_str(value).expect("a valid value"),
        );
    }
    map
}

pub(super) fn auth() -> UserAPIKeyAuth {
    auth_from(r#"{"api_key":"sk-test","user_id":"user-1"}"#)
}

pub(super) fn auth_from(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).expect("valid auth");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("constructible auth")
}

pub(super) fn settings() -> HandlerSettings {
    HandlerSettings::default()
}

pub(super) fn settings_with_ping(seconds: f64) -> HandlerSettings {
    HandlerSettings {
        keepalive: assistant_keepalive::Settings {
            sse_keepalive_ping_interval_seconds: Some(assistant_keepalive::PingSetting::Seconds(
                seconds,
            )),
        },
        error_body_call_id: error_body_call_id::Settings::default(),
        logging_privacy: logging_privacy::Settings::default(),
    }
}

pub(super) fn settings_with_error_call_id() -> HandlerSettings {
    HandlerSettings {
        keepalive: assistant_keepalive::Settings::default(),
        error_body_call_id: error_body_call_id::Settings {
            include_call_id_in_error_body: true,
        },
        logging_privacy: logging_privacy::Settings::default(),
    }
}

pub(super) fn endpoint(base: &str, path: &str) -> String {
    format!("{base}{path}")
}

pub(super) fn custom_map(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for (name, value) in pairs {
        map.insert((*name).to_owned(), (*value).to_owned());
    }
    map
}

pub(super) const fn is_stream(body: &ReplyBody) -> bool {
    matches!(body, ReplyBody::Stream(_))
}

pub(super) const fn is_bytes(body: &ReplyBody) -> bool {
    matches!(body, ReplyBody::Bytes(_))
}

pub(super) fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("a client")
}

fn hook_error(cause: ProxyHookError) -> PassThroughError {
    PassThroughError::Hook {
        source: HookError { cause },
    }
}

#[derive(Clone)]
pub(super) struct HeadersCall {
    pub(super) data: JsonMap,
    pub(super) status: u16,
    pub(super) request_headers: HeaderMap,
}

#[derive(Clone)]
pub(super) struct SuccessCall {
    pub(super) data: JsonMap,
    pub(super) response: Json,
}

#[derive(Clone)]
pub(super) struct FailureCall {
    pub(super) cause: FailureCause,
    pub(super) request_data: JsonMap,
    pub(super) traceback: Option<String>,
}

#[derive(Default)]
pub(super) struct RecordingHooks {
    header_calls: Mutex<Vec<HeadersCall>>,
    success_calls: Mutex<Vec<SuccessCall>>,
    failures: Mutex<Vec<FailureCall>>,
    header_reply: Mutex<Option<IndexMap<String, String>>>,
    success_reply: Mutex<Option<Result<Json, ProxyHookError>>>,
    pre_call_error: Mutex<Option<ProxyHookError>>,
    header_error: Mutex<Option<ProxyHookError>>,
    failure_error: Mutex<Option<ProxyHookError>>,
}

impl RecordingHooks {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(super) fn set_header_reply(&self, headers: IndexMap<String, String>) {
        *self
            .header_reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(headers);
    }

    pub(super) fn set_success_reply(&self, reply: Json) {
        *self
            .success_reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Ok(reply));
    }

    pub(super) fn fail_success_hook(&self) {
        self.fail_success_hook_with(ProxyHookError::Other(HOOK_MESSAGE.to_owned()));
    }

    pub(super) fn fail_success_hook_with(&self, cause: ProxyHookError) {
        *self
            .success_reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Err(cause));
    }

    pub(super) fn fail_pre_call(&self, cause: ProxyHookError) {
        *self
            .pre_call_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(cause);
    }

    pub(super) fn fail_header_hook(&self) {
        *self
            .header_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Some(ProxyHookError::Other(HOOK_MESSAGE.to_owned()));
    }

    pub(super) fn fail_failure_hook(&self) {
        *self
            .failure_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            Some(ProxyHookError::Other(HOOK_MESSAGE.to_owned()));
    }

    pub(super) fn header_calls(&self) -> Vec<HeadersCall> {
        self.header_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn success_calls(&self) -> Vec<SuccessCall> {
        self.success_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn failures(&self) -> Vec<FailureCall> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn record<T>(
    slot: &Mutex<Vec<T>>,
    error: &Mutex<Option<ProxyHookError>>,
    entry: T,
) -> Result<(), PassThroughError> {
    slot.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(entry);
    let failure = error.lock().unwrap_or_else(PoisonError::into_inner).clone();
    match failure {
        Some(cause) => Err(hook_error(cause)),
        None => Ok(()),
    }
}

impl ProxyHooks for RecordingHooks {
    fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<JsonMap, PassThroughError> {
        let failure = self
            .pre_call_error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(cause) = failure {
            return Err(hook_error(cause));
        }
        Ok(input.body.clone())
    }

    fn post_call_headers_hook(
        &self,
        data: &JsonMap,
        _auth: &UserAPIKeyAuth,
        response: &ResponseView,
        request_headers: &HeaderMap,
    ) -> Result<Option<IndexMap<String, String>>, PassThroughError> {
        let entry = HeadersCall {
            data: data.clone(),
            status: response.status,
            request_headers: request_headers.clone(),
        };
        record(&self.header_calls, &self.header_error, entry)?;
        Ok(self
            .header_reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    fn post_call_success_hook(
        &self,
        data: JsonMap,
        _auth: &UserAPIKeyAuth,
        response: Json,
    ) -> Result<Json, PassThroughError> {
        self.success_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(SuccessCall {
                data,
                response: response.clone(),
            });
        let reply = self
            .success_reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        match reply {
            Some(Ok(replacement)) => Ok(replacement),
            Some(Err(cause)) => Err(hook_error(cause)),
            None => Ok(response),
        }
    }

    fn post_call_failure_hook(
        &self,
        _auth: &UserAPIKeyAuth,
        original_exception: &FailureCause,
        request_data: JsonMap,
        traceback: Option<String>,
    ) -> Result<(), PassThroughError> {
        let entry = FailureCall {
            cause: original_exception.clone(),
            request_data,
            traceback,
        };
        record(&self.failures, &self.failure_error, entry)
    }
}

pub(super) struct RecordingCustomHeaders {
    calls: Mutex<Vec<(String, Option<String>)>>,
    headers: Mutex<IndexMap<String, String>>,
}

impl RecordingCustomHeaders {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            headers: Mutex::new(IndexMap::new()),
        })
    }

    pub(super) fn set_headers(&self, headers: IndexMap<String, String>) {
        *self.headers.lock().unwrap_or_else(PoisonError::into_inner) = headers;
    }

    pub(super) fn calls(&self) -> Vec<(String, Option<String>)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl CustomHeaders for RecordingCustomHeaders {
    fn custom_headers(
        &self,
        _auth: &UserAPIKeyAuth,
        call_id: &str,
        api_base: Option<&str>,
    ) -> IndexMap<String, String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((call_id.to_owned(), api_base.map(str::to_owned)));
        self.headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(super) struct RecordingKeepalive {
    calls: Mutex<Vec<(Option<f64>, HeaderMap)>>,
}

impl RecordingKeepalive {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn calls(&self) -> Vec<(Option<f64>, HeaderMap)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SseKeepalive for RecordingKeepalive {
    fn wrap(
        &self,
        stream: SseByteStream,
        ping_interval_seconds: Option<f64>,
        upstream_headers: &HeaderMap,
    ) -> SseByteStream {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((ping_interval_seconds, upstream_headers.clone()));
        stream
    }
}

pub(super) struct RecordingPool {
    failure: Mutex<bool>,
}

impl RecordingPool {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            failure: Mutex::new(false),
        })
    }
}

impl PassThroughClientPool for RecordingPool {
    fn client(&self, _timeout: Duration) -> Result<ProxiedClient, PoolError> {
        if *self.failure.lock().unwrap_or_else(PoisonError::into_inner) {
            return Err(PoolError::Closed);
        }
        Ok(client())
    }
}

pub(super) struct RecordingFactory {
    objects: Mutex<Vec<Arc<PassThroughLoggingObject>>>,
    empty_slot: Mutex<bool>,
    dispatch: Arc<RecordedDispatch>,
}

impl RecordingFactory {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            objects: Mutex::new(Vec::new()),
            empty_slot: Mutex::new(false),
            dispatch: RecordedDispatch::new(),
        })
    }

    pub(super) fn empty_slot(&self) {
        *self
            .empty_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
    }

    pub(super) fn logging(&self) -> Arc<PassThroughLoggingObject> {
        let objects = self.objects.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(objects.last().expect("a prepared logging object"))
    }

    pub(super) fn dispatch(&self) -> Arc<RecordedDispatch> {
        Arc::clone(&self.dispatch)
    }
}

impl LoggingObjectFactory for RecordingFactory {
    fn create(
        &self,
        spec: &LoggingObjectSpec<'_>,
    ) -> Result<Arc<PassThroughLoggingObject>, PassThroughError> {
        let logging = stream_logging_object(spec, Arc::clone(&self.dispatch))?;
        if *self
            .empty_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            logging
                .slot
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
        }
        let object = Arc::new(PassThroughLoggingObject {
            object: Arc::new(logging),
            passthrough_guardrails_config: Mutex::new(None),
        });
        self.objects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&object));
        Ok(object)
    }
}

fn logging_init(spec: &LoggingObjectSpec<'_>) -> LoggingInit {
    LoggingInit {
        model: spec.model.to_owned(),
        call_type: spec.call_type.to_owned(),
        start_time: spec.start_time,
        litellm_call_id: spec.call_id.to_owned(),
        function_id: spec.function_id.to_owned(),
        messages: None,
        stream: Some(spec.stream),
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

fn stream_logging_object(
    spec: &LoggingObjectSpec<'_>,
    dispatch: Arc<RecordedDispatch>,
) -> Result<StreamLoggingObject, PassThroughError> {
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(16).map_err(|source| PassThroughError::Logging {
        source: LoggingFailure::Redactor { source },
    })?;
    let logging = LoggingState::new(
        logging_init(spec),
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .map_err(|source| PassThroughError::Logging {
        source: LoggingFailure::State { source },
    })?;
    Ok(StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        })),
        dispatch,
    })
}

#[derive(Default)]
pub(super) struct RecordingRoute {
    calls: Mutex<Vec<RecordedRoute>>,
}

#[derive(Clone)]
pub(super) struct RecordedRoute {
    pub(super) url_route: String,
    pub(super) request_body: Option<Json>,
    pub(super) endpoint_type: StreamEndpointType,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) end_time: DateTime<FixedOffset>,
    pub(super) raw_bytes: Vec<Vec<u8>>,
}

impl RecordingRoute {
    pub(super) fn calls(&self) -> Vec<RecordedRoute> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl StreamRoute for RecordingRoute {
    fn route(self: Arc<Self>, input: StreamLoggingInput) -> StreamWork {
        Box::pin(async move {
            let recorded = RecordedRoute {
                url_route: input.url_route,
                request_body: input.request_body,
                endpoint_type: input.endpoint_type,
                start_time: input.start_time,
                end_time: input.end_time,
                raw_bytes: input.raw_bytes,
            };
            self.calls
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(recorded);
        })
    }
}

#[derive(Default)]
pub(super) struct RecordingQueue {
    jobs: Mutex<Vec<StreamLoggingJob>>,
    rejecting: Mutex<bool>,
}

impl RecordingQueue {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(super) fn reject(&self) {
        *self
            .rejecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
    }

    pub(super) fn len(&self) -> usize {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub(super) fn kinds(&self) -> Vec<StreamJobKind> {
        let jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.iter().map(|job| job.kind).collect()
    }

    pub(super) async fn run_all(&self) -> usize {
        let jobs: Vec<StreamLoggingJob> =
            take(&mut *self.jobs.lock().unwrap_or_else(PoisonError::into_inner));
        let count = jobs.len();
        for job in jobs {
            job.work.await;
        }
        count
    }
}

impl StreamLoggingQueue for RecordingQueue {
    fn submit(&self, job: StreamLoggingJob) -> Admission {
        if *self
            .rejecting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
        {
            return Admission::Rejected(Rejection::QueueFull);
        }
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(job);
        Admission::Accepted
    }
}

#[derive(Default)]
pub(super) struct RecordingBinder {
    calls: Mutex<usize>,
}

impl RecordingBinder {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(super) fn calls(&self) -> usize {
        *self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ReservationBinder for RecordingBinder {
    fn bind(&self, _litellm_params: &mut IndexMap<String, Json>) {
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        *calls = calls.saturating_add(1);
    }
}

pub(super) struct FixedClock;

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        Utc::now().fixed_offset()
    }
}

pub(super) struct NoopChunks;

impl CollectedChunksHandler for NoopChunks {
    fn handle(&self, _call: &CollectedChunksCall<'_>) -> Result<HandlerOutcome, HandlerError> {
        Ok(HandlerOutcome::default())
    }
}

pub(super) struct NoopProbe;

impl AnthropicFrameProbe for NoopProbe {
    fn is_message_stop(&self, _frames: &[u8]) -> bool {
        false
    }

    fn is_provider_error(&self, _frames: &[u8]) -> bool {
        false
    }
}

pub(super) struct NoopTinyfish;

#[async_trait]
impl TinyfishStreamBilling for NoopTinyfish {
    fn sse_poller_spawned(&self, _logging_obj: &StreamLoggingObject) -> bool {
        false
    }

    fn run_id_from_sse_frames(&self, _frames: &[u8]) -> Option<String> {
        None
    }

    fn start_sse_run_billing(
        &self,
        _run_id: &str,
        _logging_obj: &StreamLoggingObject,
        _start_time: DateTime<FixedOffset>,
    ) {
    }

    async fn handle_logging_tinyfish_collected_chunks(
        &self,
        _call: &TinyfishCollectedChunks<'_>,
    ) -> Result<HandlerOutcome, HandlerError> {
        Ok(HandlerOutcome::default())
    }
}

pub(super) struct NoopInjection;

impl StreamCostInjection for NoopInjection {
    fn inject(
        &self,
        frames: &[u8],
        _model_name: &str,
        _logging_obj: &StreamLoggingObject,
    ) -> Vec<u8> {
        frames.to_vec()
    }
}

pub(super) struct NoopAnthropic;

impl AnthropicPartialUsage for NoopAnthropic {
    fn record_partial_usage(
        &self,
        _logging_obj: &StreamLoggingObject,
        _request_body: &Json,
        _all_chunks: &[Vec<u8>],
    ) {
    }
}

pub(super) struct NoopFailureDispatch;

impl StreamFailureDispatch for NoopFailureDispatch {
    fn dispatch_failure(
        &self,
        _logging_obj: Arc<StreamLoggingObject>,
        _failure: &StreamFailure,
    ) -> StreamWork {
        Box::pin(async {})
    }
}

pub(super) fn lifecycle(
    queue: Arc<RecordingQueue>,
    binder: Arc<RecordingBinder>,
    route: Arc<RecordingRoute>,
) -> Arc<StreamLifecycle> {
    let chunks: Arc<dyn CollectedChunksHandler> = Arc::new(NoopChunks);
    let providers = Arc::new(ProviderChunkHandlers {
        anthropic: Arc::clone(&chunks),
        vertex: Arc::clone(&chunks),
        gemini: Arc::clone(&chunks),
        openai: chunks,
    });
    Arc::new(StreamLifecycle {
        tasks: TaskTracker::new(),
        router: Arc::new(StreamLoggingRouter {
            providers,
            frames: Arc::new(NoopProbe),
            tinyfish: Arc::new(NoopTinyfish),
        }),
        passthrough: Arc::new(PassThroughEndpointLogging {
            injected_log_dispatch: None,
        }),
        route,
        cost_injection: Arc::new(NoopInjection),
        anthropic_partial_usage: Arc::new(NoopAnthropic),
        failure_dispatch: Arc::new(NoopFailureDispatch),
        queue,
        binder,
        deferred: None,
        clock: Arc::new(FixedClock),
        cost_injection_enabled: false,
    })
}

pub(super) struct Harness {
    pub(super) hooks: Arc<RecordingHooks>,
    pub(super) custom: Arc<RecordingCustomHeaders>,
    pub(super) keepalive: Arc<RecordingKeepalive>,
    pub(super) pool: Arc<RecordingPool>,
    pub(super) factory: Arc<RecordingFactory>,
    pub(super) queue: Arc<RecordingQueue>,
    pub(super) binder: Arc<RecordingBinder>,
    pub(super) route: Arc<RecordingRoute>,
    pub(super) dispatch: Arc<RecordedDispatch>,
    normalizer: Arc<FakeNormalizer>,
}

impl Harness {
    pub(super) fn new() -> Self {
        let factory = RecordingFactory::new();
        let dispatch = factory.dispatch();
        Self {
            hooks: RecordingHooks::new(),
            custom: RecordingCustomHeaders::new(),
            keepalive: RecordingKeepalive::new(),
            pool: RecordingPool::new(),
            factory,
            queue: RecordingQueue::new(),
            binder: RecordingBinder::new(),
            route: Arc::new(RecordingRoute::default()),
            dispatch,
            normalizer: FakeNormalizer::returning(None, PassThroughLoggingKwargs::default()),
        }
    }

    pub(super) fn handler(&self, settings: HandlerSettings) -> PassThroughHandler {
        let completion = quiet_completion(Arc::clone(&self.normalizer)).0;
        let deps = HandlerDeps {
            prep: RequestPrep::new(PassThroughDeps {
                hooks: Arc::<RecordingHooks>::clone(&self.hooks),
                client_pool: Arc::<RecordingPool>::clone(&self.pool),
                config: RequestSettings::default(),
                logs: Arc::<RecordingFactory>::clone(&self.factory),
            }),
            sender: UpstreamSender { client: client() },
            hooks: Arc::<RecordingHooks>::clone(&self.hooks),
            headers: Arc::<RecordingCustomHeaders>::clone(&self.custom),
            keepalive: Arc::<RecordingKeepalive>::clone(&self.keepalive),
            completion: Arc::new(completion),
            worker: Arc::<RecordingQueue>::clone(&self.queue),
            binder: Arc::<RecordingBinder>::clone(&self.binder),
            streaming: lifecycle(
                Arc::clone(&self.queue),
                Arc::clone(&self.binder),
                Arc::clone(&self.route),
            ),
            settings,
        };
        PassThroughHandler { deps }
    }

    pub(super) fn logging(&self) -> Arc<PassThroughLoggingObject> {
        self.factory.logging()
    }

    pub(super) fn records(&self) -> Vec<NormalizeRecord> {
        self.normalizer.records()
    }

    pub(super) fn dispatch_count(&self) -> usize {
        self.dispatch.records().len()
    }

    pub(super) fn call_id(&self) -> String {
        self.logging()
            .object
            .read(&mut |state| state.litellm_call_id.clone())
            .expect("a prepared call id")
    }

    pub(super) fn details(&self) -> IndexMap<String, Json> {
        self.logging()
            .object
            .read(&mut |state| state.model_call_details.clone())
            .expect("a logging state")
    }

    pub(super) fn stream_flag(&self) -> Option<bool> {
        self.logging()
            .object
            .read(&mut |state| state.stream)
            .flatten()
    }
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        str::from_utf8(&bytes)
            .expect("the captured log lines are UTF-8")
            .to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// the handler's log lines, captured on the calling thread at the given level
pub(super) fn capture_logs(level: tracing::Level) -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(level)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
