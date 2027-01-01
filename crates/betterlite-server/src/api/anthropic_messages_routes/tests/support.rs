use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header, request::Parts,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::mock_testing_params::Settings as MockTestingParams;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::DateTime;
use futures_util::StreamExt as _;
use futures_util::stream;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;
use tokio::sync::{Notify, OnceCell};
use tokio::time::sleep;
use tower::ServiceExt as _;

use super::success_log::Recorder;
use crate::api::anthropic_messages_routes::errors::diagnostics::MessagesDiagnostics;
use crate::api::anthropic_messages_routes::handler;
use crate::api::anthropic_messages_routes::hooks::{
    DuringCall, FailedCall, FailureException, HookError, MessagesHooks, SuccessfulCall,
};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::state::{
    MessagesRouteParts, MessagesRouteServices, MessagesSettings, MessagesStreams,
};
use crate::app::agents::services::AgentServices;
use crate::app::inference::router_routing::user_config::user_config_router;
use crate::app::inference::success_logging::SuccessExit;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::keepalive_interval::DeploymentLookup;
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::{CallFailure, Context, MessagesCallError, MessagesCallParts};
use crate::pre_call::failure::PreCallError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::routes::tests::executor_and_shared;
use crate::shared_stream::call::{SharedCall, SharedSource, StreamAbort};
use crate::shared_stream::generator::SharedStreamGenerator;
use crate::shared_stream::passthrough::PassThroughHooks as StreamPassThroughHooks;
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::{ItemStream, StreamFailure};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use betterlite_core::stream_log_assembly::LoggedStreamAssembler;
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_vertex::gemini_response::logging::transform;

pub(crate) const CALL_ID: &str = "call_fixed";
pub(crate) const ROUTE_TYPE: &str = "anthropic_messages";
pub(crate) const MASTER_KEY: &str = "sk-route-test";

const AUTH_CONFIG: &str =
    "general_settings:\n  master_key: sk-route-test\n  enable_claude_code_gateway: true\n";

pub(crate) type Events = Arc<Mutex<Vec<String>>>;

pub(crate) fn new_events() -> Events {
    Arc::new(Mutex::new(Vec::new()))
}

pub(crate) fn record(events: &Events, line: String) {
    events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(line);
}

pub(crate) fn recorded(events: &Events) -> Vec<String> {
    events
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

pub(crate) fn config(yaml: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
}

pub(crate) fn auth_config() -> Config {
    config(AUTH_CONFIG)
}

pub(crate) fn settings_from(loaded: &Config, events: &Events) -> MessagesSettings {
    MessagesSettings::from_config(
        loaded,
        Arc::new(TestDiagnostics {
            events: Arc::clone(events),
        }),
    )
}

pub(crate) fn settings(events: &Events) -> MessagesSettings {
    settings_from(&auth_config(), events)
}

pub(crate) fn add_header(request: &mut Request<Body>, name: HeaderName, value: HeaderValue) {
    request.headers_mut().insert(name, value);
}

pub(crate) struct TestDiagnostics {
    pub(crate) events: Events,
}

impl MessagesDiagnostics for TestDiagnostics {
    fn log_exception(&self, call_id: Option<&str>, message: &str, disconnected: bool) {
        record(
            &self.events,
            format!("log:{disconnected}:{call_id:?}:{message}"),
        );
    }

    fn close_error_span(&self, status: u16, _facts: &ExceptionFacts) {
        record(&self.events, format!("close:{status}"));
    }
}

pub(crate) fn messages_body(stream: Option<bool>) -> JsonMap {
    let mut message = JsonMap::new();
    message.insert("role".to_owned(), JsonValue::String("user".to_owned()));
    message.insert("content".to_owned(), JsonValue::String("hello".to_owned()));
    let mut body = JsonMap::new();
    body.insert(
        "model".to_owned(),
        JsonValue::String("messages-test".to_owned()),
    );
    body.insert("max_tokens".to_owned(), JsonValue::from(16_i64));
    body.insert(
        "messages".to_owned(),
        JsonValue::Array(vec![JsonValue::Object(message)]),
    );
    if let Some(flag) = stream {
        body.insert("stream".to_owned(), JsonValue::Bool(flag));
    }
    body
}

pub(crate) fn message_body(model: &str) -> JsonMap {
    let mut usage = JsonMap::new();
    usage.insert("input_tokens".to_owned(), JsonValue::from(1_i64));
    usage.insert("output_tokens".to_owned(), JsonValue::from(1_i64));
    usage.insert("total_tokens".to_owned(), JsonValue::from(2_i64));
    let mut nested_usage = JsonMap::new();
    nested_usage.insert("total_tokens".to_owned(), JsonValue::from(9_i64));
    let mut metadata = JsonMap::new();
    metadata.insert("usage".to_owned(), JsonValue::Object(nested_usage));
    let mut text = JsonMap::new();
    text.insert("type".to_owned(), JsonValue::String("text".to_owned()));
    text.insert("text".to_owned(), JsonValue::String("hi".to_owned()));
    let mut body = JsonMap::new();
    body.insert("id".to_owned(), JsonValue::String("msg_1".to_owned()));
    body.insert("type".to_owned(), JsonValue::String("message".to_owned()));
    body.insert("role".to_owned(), JsonValue::String("assistant".to_owned()));
    body.insert("model".to_owned(), JsonValue::String(model.to_owned()));
    body.insert(
        "content".to_owned(),
        JsonValue::Array(vec![JsonValue::Object(text)]),
    );
    body.insert(
        "stop_reason".to_owned(),
        JsonValue::String("end_turn".to_owned()),
    );
    body.insert("usage".to_owned(), JsonValue::Object(usage));
    body.insert("metadata".to_owned(), JsonValue::Object(metadata));
    body
}

pub(crate) fn hidden() -> JsonMap {
    let mut hidden = JsonMap::new();
    hidden.insert("response_cost".to_owned(), JsonValue::from(0.5_f64));
    hidden.insert(
        "model_id".to_owned(),
        JsonValue::String("model_hidden".to_owned()),
    );
    hidden
}

#[derive(Clone)]
pub(crate) enum DispatchReply {
    Message {
        body: JsonMap,
        hidden: JsonMap,
    },
    Stream {
        items: Vec<StreamItem>,
        hidden: JsonMap,
    },
    Delayed {
        item: StreamItem,
        delay: Duration,
        hidden: JsonMap,
    },
    Context {
        status: u16,
        message: &'static str,
    },
    Ordinary {
        status: Option<u16>,
        message: &'static str,
        timeout: Option<f64>,
    },
}

pub(crate) struct FakeDispatch {
    reply: DispatchReply,
    events: Events,
    calls: Mutex<Vec<JsonMap>>,
    // the litellm_call_id of the state each call was handed, None for a call that got no state
    states: Mutex<Vec<Option<String>>>,
}

impl FakeDispatch {
    pub(crate) fn calls(&self) -> Vec<JsonMap> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn states(&self) -> Vec<Option<String>> {
        self.states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn stream_source(chunks: Vec<StreamItem>) -> SharedSource {
    let items: ItemStream = stream::iter(chunks)
        .map(Ok::<StreamItem, StreamFailure>)
        .boxed();
    SharedSource {
        items,
        snapshot: None,
        buffered: None,
    }
}

fn delayed_source(item: StreamItem, delay: Duration) -> SharedSource {
    let items: ItemStream = stream::once(async move {
        sleep(delay).await;
        Ok::<StreamItem, StreamFailure>(item)
    })
    .boxed();
    SharedSource {
        items,
        snapshot: None,
        buffered: None,
    }
}

#[async_trait]
impl MessagesDispatch for FakeDispatch {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        record(&self.events, "dispatch".to_owned());
        let state = logging.map(|shared| {
            let held = shared.lock().unwrap_or_else(PoisonError::into_inner);
            held.litellm_call_id.clone()
        });
        self.states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(state);
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data);
        self.reply.outcome()
    }
}

impl DispatchReply {
    fn outcome(&self) -> Result<MessagesOutcome, MessagesCallError> {
        match self {
            Self::Message { body, hidden } => Ok(MessagesOutcome::Message {
                body: body.clone(),
                hidden: hidden.clone(),
            }),
            Self::Stream { items, hidden } => Ok(MessagesOutcome::Stream {
                source: stream_source(items.clone()),
                hidden: hidden.clone(),
            }),
            Self::Delayed {
                item,
                delay,
                hidden,
            } => Ok(MessagesOutcome::Stream {
                source: delayed_source(item.clone(), *delay),
                hidden: hidden.clone(),
            }),
            Self::Context { status, message } => Err(MessagesCallError::Context(Context {
                status: *status,
                message: (*message).to_owned(),
            })),
            Self::Ordinary {
                status,
                message,
                timeout,
            } => Err(MessagesCallError::Call(Box::new(CallFailure {
                status: *status,
                message: (*message).to_owned(),
                error_type: None,
                param: None,
                headers: BTreeMap::new(),
                timeout: *timeout,
                cooldown: None,
                provider_headers: None,
            }))),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RecordedPreCall {
    pub(crate) data: JsonMap,
    pub(crate) route_type: RouteType,
    pub(crate) version: Option<String>,
    pub(crate) model: Option<String>,
}

pub(crate) struct FakePreCall {
    events: Events,
    calls: Mutex<Vec<RecordedPreCall>>,
}

impl FakePreCall {
    fn passing(events: Events) -> Arc<Self> {
        Arc::new(Self {
            events,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn calls(&self) -> Vec<RecordedPreCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn logging_init() -> LoggingInit {
    let start_time =
        DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").expect("a valid timestamp");
    LoggingInit {
        model: "fixture-model".to_owned(),
        call_type: "anthropic_messages".to_owned(),
        start_time,
        litellm_call_id: CALL_ID.to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(false),
        litellm_trace_id: Some("trace-1".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: serde_json::from_str(
            r#"{"litellm_metadata":{"user_api_key_hash":"caller-1","model_info":{"id":"deployment-1"}}}"#,
        ).unwrap(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

pub(crate) fn logging_state() -> LoggingState {
    let redactor = Redactor::new(16).expect("a valid redactor");
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        logging_init(),
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("a valid logging state")
}

#[async_trait]
impl PreCall<MessagesKey> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, MessagesKey>,
    ) -> Result<PreCallOutput, PreCallError> {
        record(&self.events, "pre_call".to_owned());
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedPreCall {
                data: input.data.clone(),
                route_type: input.route_type,
                version: input.version.map(str::to_owned),
                model: input.model.map(str::to_owned),
            });
        let mut data = input.data;
        data.insert(
            "litellm_call_id".to_owned(),
            JsonValue::String(CALL_ID.to_owned()),
        );
        Ok(PreCallOutput {
            data,
            logging: logging_state(),
        })
    }
}

// The routing port with every switch a test needs; the unlisted-model branches stay at their defaults
pub(crate) struct FakeRouting {
    pub(crate) recognized: bool,
}

impl DeploymentLookup for FakeRouting {
    fn deployments_for(&self, _model: &str) -> Vec<JsonValue> {
        Vec::new()
    }
}

#[async_trait]
impl MessagesRouting for FakeRouting {
    fn all_blocked(&self, _model: &str, _team_id: Option<&str>) -> bool {
        false
    }

    fn map_team_model(&self, _model: Option<&str>, _team_id: &str) -> Option<String> {
        None
    }

    fn is_recognized_model(&self, _model: &str) -> bool {
        self.recognized
    }

    fn model_names_has(&self, _model: &str) -> bool {
        false
    }

    fn team_public_model_names_has(&self, _model: &str) -> bool {
        false
    }

    fn pass_through_all_models(&self) -> bool {
        false
    }

    fn has_default_or_pattern(&self) -> bool {
        false
    }

    fn is_deployment_name(&self, _model: &str) -> bool {
        false
    }

    async fn route_call(
        &self,
        _data: JsonMap,
        _specific_deployment: bool,
        _logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        Err(MessagesCallError::MissingModel)
    }

    async fn a2a_agent(
        &self,
        _data: JsonMap,
    ) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        None
    }
}

#[derive(Clone, Default)]
pub(crate) enum DuringReply {
    #[default]
    Ok,
    Delayed(Duration),
    Blocked(Box<ModifyResponseFailure>),
    Http {
        status: u16,
        detail: JsonValue,
    },
    Other(String),
}

fn exception_name(exception: &FailureException<'_>) -> &'static str {
    match exception {
        FailureException::ModifyResponse(_) => "modify",
        FailureException::Proxy(_) => "proxy",
        FailureException::Http { .. } => "http",
        FailureException::Stream { .. } => "stream",
        FailureException::Other { .. } => "other",
    }
}

pub(crate) struct FakeHooks {
    during: DuringReply,
    pub(crate) events: Events,
    pub(crate) reject_success: AtomicBool,
    pub(crate) override_body: Mutex<Option<JsonMap>>,
    pub(crate) response_headers: Mutex<Option<HeaderMap>>,
    pub(crate) wait_for_headers: OnceCell<Arc<Notify>>,
    pub(crate) failures: Mutex<Vec<JsonMap>>,
    // the litellm_call_id of the state each failure hook got, None for one that got no state
    pub(crate) failure_states: Mutex<Vec<Option<String>>>,
    pub(crate) headers_body: Mutex<Option<bool>>,
}

impl FakeHooks {
    pub(crate) fn passthrough(events: Events) -> Arc<Self> {
        Self::new(events, DuringReply::Ok)
    }

    pub(crate) fn new(events: Events, during: DuringReply) -> Arc<Self> {
        Arc::new(Self {
            during,
            events,
            reject_success: AtomicBool::new(false),
            override_body: Mutex::new(None),
            response_headers: Mutex::new(None),
            wait_for_headers: OnceCell::new(),
            failures: Mutex::new(Vec::new()),
            failure_states: Mutex::new(Vec::new()),
            headers_body: Mutex::new(None),
        })
    }

    pub(crate) fn failures(&self) -> Vec<JsonMap> {
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn failure_states(&self) -> Vec<Option<String>> {
        self.failure_states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn headers_body(&self) -> Option<bool> {
        *self
            .headers_body
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl MessagesHooks for FakeHooks {
    async fn during_call_hook(&self, _call: DuringCall<'_>) -> Result<(), HookError> {
        record(&self.events, "during".to_owned());
        match &self.during {
            DuringReply::Ok => Ok(()),
            DuringReply::Delayed(delay) => {
                sleep(*delay).await;
                record(&self.events, "during:done".to_owned());
                Ok(())
            }
            DuringReply::Blocked(failure) => Err(HookError::ModifyResponse(failure.clone())),
            DuringReply::Http { status, detail } => Err(HookError::Http {
                status: *status,
                detail: detail.clone(),
            }),
            DuringReply::Other(message) => Err(HookError::Other {
                message: message.clone(),
            }),
        }
    }

    fn update_request_status(&self, _call_id: &str, status: &str) {
        record(&self.events, format!("status:{status}"));
    }

    async fn post_call_success_hook(&self, call: SuccessfulCall<'_>) -> Result<JsonMap, HookError> {
        if self.reject_success.load(Ordering::Relaxed) {
            return Err(HookError::Http {
                status: 403,
                detail: JsonValue::String("refused by the hook".to_owned()),
            });
        }
        let replacement = self
            .override_body
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let body = match replacement {
            Some(body) => body,
            None => call.body,
        };
        record(&self.events, "success".to_owned());
        Ok(body)
    }

    async fn post_call_response_headers_hook(
        &self,
        _key: &MessagesKey,
        _data: &JsonMap,
        body: Option<&JsonMap>,
        _request_headers: &HeaderMap,
    ) -> Result<Option<HeaderMap>, HookError> {
        record(&self.events, format!("headers:{}", body.is_some()));
        if let Some(ready) = self.wait_for_headers.get() {
            ready.notified().await;
        }
        *self
            .headers_body
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(body.is_some());
        let headers = self
            .response_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(headers)
    }

    async fn post_call_failure_hook(&self, call: FailedCall<'_>) -> Result<(), HookError> {
        record(
            &self.events,
            format!("failure:{}", exception_name(&call.exception)),
        );
        self.failures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call.data.clone());
        let state = call.logging.map(|shared| {
            let held = shared.lock().unwrap_or_else(PoisonError::into_inner);
            held.litellm_call_id.clone()
        });
        self.failure_states
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(state);
        Ok(())
    }
}

pub(crate) struct Harness {
    pub(crate) server: Arc<ServerState>,
    pub(crate) recorder: Arc<Recorder>,
    pub(crate) services: Arc<MessagesRouteServices>,
    pub(crate) dispatch: Arc<FakeDispatch>,
    pub(crate) pre_call: Arc<FakePreCall>,
    pub(crate) hooks: Arc<FakeHooks>,
    pub(crate) events: Events,
}

// the route's tests serve their streams on the standalone generator, which runs no proxy hooks
#[async_trait]
impl MessagesStreams for SharedStreamGenerator<UserAPIKeyAuth, StreamPassThroughHooks> {
    async fn serve(
        &self,
        call: SharedCall<UserAPIKeyAuth>,
        client_model: Option<&str>,
    ) -> BoxStream<'static, Result<Emitted, StreamAbort>> {
        self.messages_stream(call, client_model)
    }
}

fn recording_server() -> (Arc<ServerState>, Arc<Recorder>) {
    let loaded = auth_config();
    let (executor, mut shared) = executor_and_shared(&loaded, BTreeMap::new(), None);
    shared.stream_assembler = Arc::new(LoggedStreamAssembler {
        chat: ChatStreamAssembler,
        gemini: transform,
    });
    let server = Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let recorder = Arc::new(Recorder::default());
    record_successes(&server, &recorder);
    (server, recorder)
}

pub(crate) fn harness_with(
    reply: DispatchReply,
    hooks: Arc<FakeHooks>,
    route_settings: MessagesSettings,
    routing: Option<Arc<dyn MessagesRouting>>,
    user_model: Option<String>,
) -> Harness {
    let events = Arc::clone(&hooks.events);
    let pre_call = FakePreCall::passing(Arc::clone(&events));
    let dispatch = Arc::new(FakeDispatch {
        reply,
        events: Arc::clone(&events),
        calls: Mutex::new(Vec::new()),
        states: Mutex::new(Vec::new()),
    });
    let pre_call_port = Arc::clone(&pre_call);
    let hooks_port = Arc::clone(&hooks);
    let (server, recorder) = recording_server();
    let calls = MessagesCallParts {
        dispatch: Arc::<FakeDispatch>::clone(&dispatch),
        routing,
        read_through: None,
        mock: MockTestingParams::default(),
        user_model,
        user_config: user_config_router(&server, None),
    };
    let parts = MessagesRouteParts {
        server: Arc::clone(&server),
        agents: Arc::new(AgentServices::new(&server.config, &server.shared)),
        success: SuccessExit::for_server(&server).unwrap(),
        pre_call: pre_call_port,
        streams: Arc::new(SharedStreamGenerator::<
            UserAPIKeyAuth,
            StreamPassThroughHooks,
        >::standalone(None)),
        calls,
        router_slot: None,
        hooks: hooks_port,
    };
    Harness {
        server,
        recorder,
        services: Arc::new(MessagesRouteServices::new(parts, route_settings)),
        dispatch,
        pre_call,
        hooks,
        events,
    }
}

pub(crate) fn harness(reply: DispatchReply) -> Harness {
    let events = new_events();
    let hooks = FakeHooks::passthrough(Arc::clone(&events));
    harness_with(
        reply,
        hooks,
        settings(&events),
        None,
        Some("messages-test".to_owned()),
    )
}

impl Harness {
    pub(crate) fn router(&self) -> Router {
        handler::router(Arc::clone(&self.services))
    }
}

pub(crate) fn request(
    method: Method,
    uri: &str,
    body: Option<&JsonMap>,
    with_key: bool,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header("anthropic-version", "2023-06-01");
    if with_key {
        builder = builder
            .header("x-api-key", MASTER_KEY)
            .extension(master_caller());
    }
    let encoded = body.map_or_else(Body::empty, |value| {
        Body::from(JsonValue::Object(value.clone()).to_string())
    });
    builder.body(encoded).unwrap()
}

pub(crate) struct Answer {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

impl Answer {
    pub(crate) fn json(&self) -> JsonValue {
        serde_json::from_slice(&self.body).unwrap_or(JsonValue::Null)
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
    }
}

pub(crate) async fn send(router: &Router, request: Request<Body>) -> Answer {
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answer {
        status,
        headers,
        body: body.to_vec(),
    }
}

pub(crate) fn key() -> MessagesKey {
    MessagesKey::new(&default_management_auth(None).unwrap()).unwrap()
}

pub(crate) fn parts(headers: &[(&str, &str)]) -> Parts {
    let mut builder = Request::builder().uri("/v1/messages");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    builder.body(Body::empty()).unwrap().into_parts().0
}

pub(crate) fn data_with_call_id() -> JsonMap {
    let mut data = messages_body(None);
    data.insert(
        "litellm_call_id".to_owned(),
        JsonValue::String(CALL_ID.to_owned()),
    );
    data
}
