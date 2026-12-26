#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::routing::any;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::passthrough_request_policies::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::request_form::values::{FormPart, FormParts, PartValue};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::query_merge::{QueryParameters, QueryValue};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use url::Url;

use super::super::errors::{LoggingFailure, PassThroughError, PrepareFailure};
use super::super::logging::{LoggingObjectFactory, LoggingObjectSpec, PassThroughLoggingObject};
use super::super::prepare::{PassThroughClientPool, PassThroughDeps, RequestPrep};
use super::super::types::{
    FailureCause, IncomingBody, IncomingRequest, PassThroughArgs, PreCallInput, PreparedRequest,
    ProxyHooks, ResponseView,
};
use crate::config_overlay_port::runtime_overrides::url_policy::LiveProviderHosts;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_passthrough::passthrough::callbacks::TeamCallbackWiring;

pub(super) const HOOK_MESSAGE: &str = "boom";
pub(super) const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0c9902b7-01";

pub(super) fn args() -> PassThroughArgs {
    PassThroughArgs {
        target: "https://api.anthropic.com/v1/messages".to_owned(),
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

pub(super) fn json_map(source: &str) -> JsonMap {
    serde_json::from_str(source).unwrap()
}

pub(super) fn json(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

pub(super) fn pairs(source: &str) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for pair in source.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap();
        map.insert(name.to_owned(), value.to_owned());
    }
    map
}

pub(super) fn requested(source: &str) -> QueryParameters {
    pairs(source)
        .into_iter()
        .map(|(name, value)| (name, QueryValue::Single(value)))
        .collect()
}

pub(super) fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(header_name(name), HeaderValue::from_str(value).unwrap());
    }
    map
}

pub(super) fn push_header(headers: &mut HeaderMap, name: &str, value: &str) {
    headers.append(header_name(name), HeaderValue::from_str(value).unwrap());
}

fn header_name(name: &str) -> HeaderName {
    HeaderName::from_bytes(name.as_bytes()).unwrap()
}

pub(super) fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(header_name(name))
        .map(|value| value.to_str().unwrap().to_owned())
}

pub(super) fn form(items: &[(&str, &str)]) -> FormParts {
    FormParts {
        items: items
            .iter()
            .map(|(name, value)| FormPart {
                name: (*name).to_owned(),
                value: PartValue::Text((*value).to_owned()),
            })
            .collect(),
    }
}

pub(super) fn auth() -> UserAPIKeyAuth {
    auth_from(r#"{"api_key":"sk-test","user_id":"user-1"}"#)
}

pub(super) fn auth_from(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn auth_with_guardrails(name: &str) -> UserAPIKeyAuth {
    let source = format!(
        r#"{{"api_key":"sk-test","user_id":"user-1","metadata":{{"guardrails":["{name}"]}}}}"#
    );
    auth_from(&source)
}

pub(super) fn auth_with_callbacks() -> UserAPIKeyAuth {
    auth_from(
        r#"{"api_key":"sk-test","user_id":"user-1","metadata":{"logging":[{"callback_name":"langfuse","callback_vars":{"langfuse_host":"https://key"}}]}}"#,
    )
}

pub(super) fn auth_with_parent_span() -> UserAPIKeyAuth {
    let source =
        format!(r#"{{"api_key":"sk-test","user_id":"user-1","parent_otel_span":"{TRACEPARENT}"}}"#);
    auth_from(&source)
}

#[derive(Clone, Debug)]
pub(super) struct RecordedSpec {
    pub(super) model: String,
    pub(super) message: String,
    pub(super) stream: bool,
    pub(super) call_type: &'static str,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) call_id: String,
    pub(super) function_id: String,
    pub(super) team_callbacks: TeamCallbackWiring,
}

#[derive(Clone)]
pub(super) struct HookView {
    pub(super) body: JsonMap,
    pub(super) call_type: &'static str,
    pub(super) endpoint_type: EndpointType,
    pub(super) user_id: Option<String>,
    pub(super) logging_model: Option<String>,
    pub(super) guardrails_config: Option<Json>,
}

pub(super) struct RecordingHooks {
    events: Arc<Mutex<Vec<String>>>,
    view: Mutex<Option<HookView>>,
    replacement: Mutex<Option<JsonMap>>,
    failure: Mutex<bool>,
    response_headers: Mutex<Option<IndexMap<String, String>>>,
    calls: Mutex<Vec<String>>,
}

impl RecordingHooks {
    pub(super) fn new(events: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            events,
            view: Mutex::new(None),
            replacement: Mutex::new(None),
            failure: Mutex::new(false),
            response_headers: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn set_replacement(&self, body: JsonMap) {
        *self.replacement.lock().unwrap() = Some(body);
    }

    pub(super) fn fail_pre_call(&self) {
        *self.failure.lock().unwrap() = true;
    }

    pub(super) fn set_response_headers(&self, headers: IndexMap<String, String>) {
        *self.response_headers.lock().unwrap() = Some(headers);
    }

    fn view(&self) -> Option<HookView> {
        self.view.lock().unwrap().clone()
    }

    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn note(&self, call: &str) {
        self.calls.lock().unwrap().push(call.to_owned());
    }
}

impl ProxyHooks for RecordingHooks {
    fn pre_call_hook(&self, input: PreCallInput<'_>) -> Result<JsonMap, PassThroughError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("hook".to_owned());
        let user_id = user_id_from_auth(input.auth)?;
        let logging_model = input
            .logging_obj
            .object
            .read(&mut |state| state.model.clone());
        let guardrails_config = input
            .logging_obj
            .passthrough_guardrails_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        *self.view.lock().unwrap_or_else(PoisonError::into_inner) = Some(HookView {
            body: input.body.clone(),
            call_type: input.call_type,
            endpoint_type: input.endpoint_type,
            user_id,
            logging_model,
            guardrails_config,
        });
        if *self.failure.lock().unwrap_or_else(PoisonError::into_inner) {
            return Err(PassThroughError::HookRaised {
                source: ProxyHookError::Other(HOOK_MESSAGE.to_owned()),
            });
        }
        let replacement = self
            .replacement
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        replacement.map_or_else(|| Ok(input.body.clone()), Ok)
    }

    fn post_call_headers_hook(
        &self,
        _data: &JsonMap,
        _auth: &UserAPIKeyAuth,
        _response: &ResponseView,
        _request_headers: &HeaderMap,
    ) -> Result<Option<IndexMap<String, String>>, PassThroughError> {
        self.note("headers");
        let headers = self
            .response_headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(headers)
    }

    fn post_call_success_hook(
        &self,
        _data: JsonMap,
        _auth: &UserAPIKeyAuth,
        response: Json,
    ) -> Result<Json, PassThroughError> {
        self.note("success");
        Ok(response)
    }

    fn post_call_failure_hook(
        &self,
        _auth: &UserAPIKeyAuth,
        _original_exception: &FailureCause,
        _request_data: JsonMap,
        _traceback: Option<String>,
    ) -> Result<(), PassThroughError> {
        self.note("failure");
        Ok(())
    }
}

fn user_id_from_auth(auth: &UserAPIKeyAuth) -> Result<Option<String>, PassThroughError> {
    let encoded = serde_json::to_value(auth).map_err(|source| PassThroughError::Logging {
        source: LoggingFailure::Encode { source },
    })?;
    Ok(encoded
        .get("user_id")
        .and_then(|value| value.as_str())
        .map(str::to_owned))
}

pub(super) struct RecordingFactory {
    events: Arc<Mutex<Vec<String>>>,
    specs: Mutex<Vec<RecordedSpec>>,
    failure: Mutex<bool>,
}

impl RecordingFactory {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            events,
            specs: Mutex::new(Vec::new()),
            failure: Mutex::new(false),
        }
    }

    pub(super) fn fail(&self) {
        *self.failure.lock().unwrap() = true;
    }

    fn specs(&self) -> Vec<RecordedSpec> {
        self.specs.lock().unwrap().clone()
    }
}

impl LoggingObjectFactory for RecordingFactory {
    fn create(
        &self,
        spec: &LoggingObjectSpec<'_>,
    ) -> Result<Arc<PassThroughLoggingObject>, PassThroughError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("logging".to_owned());
        if *self.failure.lock().unwrap_or_else(PoisonError::into_inner) {
            return Err(PassThroughError::Logging {
                source: LoggingFailure::State {
                    source: LoggingStateError::FieldType { field: "test" },
                },
            });
        }
        self.specs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedSpec {
                model: spec.model.to_owned(),
                message: spec.message.to_owned(),
                stream: spec.stream,
                call_type: spec.call_type,
                start_time: spec.start_time,
                call_id: spec.call_id.to_owned(),
                function_id: spec.function_id.to_owned(),
                team_callbacks: spec.team_callbacks.clone(),
            });
        Ok(Arc::new(PassThroughLoggingObject {
            object: Arc::new(stream_logging_object(spec)),
            passthrough_guardrails_config: Mutex::new(None),
        }))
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

fn stream_logging_object(spec: &LoggingObjectSpec<'_>) -> StreamLoggingObject {
    let init = logging_init(spec);
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    let redactor = Redactor::new(16).unwrap();
    let logging = LoggingState::new(
        init,
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .unwrap();
    StreamLoggingObject {
        slot: Mutex::new(Some(StreamLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        })),
        dispatch: Arc::new(NoopDispatch),
    }
}

struct NoopDispatch;

#[async_trait]
impl StreamSuccessDispatch for NoopDispatch {
    async fn dispatch_success(&self, _call: StreamSuccessCall<'_>) {}
}

pub(super) struct RecordingPool {
    events: Arc<Mutex<Vec<String>>>,
    timeouts: Mutex<Vec<Duration>>,
    failure: Mutex<bool>,
}

impl RecordingPool {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            events,
            timeouts: Mutex::new(Vec::new()),
            failure: Mutex::new(false),
        }
    }

    pub(super) fn fail(&self) {
        *self.failure.lock().unwrap() = true;
    }

    pub(super) fn timeouts(&self) -> Vec<Duration> {
        self.timeouts.lock().unwrap().clone()
    }
}

impl PassThroughClientPool for RecordingPool {
    fn client(&self, timeout: Duration) -> Result<ProxiedClient, PoolError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("pool".to_owned());
        self.timeouts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(timeout);
        if *self.failure.lock().unwrap_or_else(PoisonError::into_inner) {
            return Err(PoolError::Closed);
        }
        Ok(client())
    }
}

pub(super) struct Harness {
    events: Arc<Mutex<Vec<String>>>,
    pub(super) hooks: Arc<RecordingHooks>,
    pub(super) factory: Arc<RecordingFactory>,
    pub(super) pool: Arc<RecordingPool>,
    redactor: Arc<Redactor>,
}

impl Harness {
    pub(super) fn new() -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let hooks = Arc::new(RecordingHooks::new(Arc::clone(&events)));
        let factory = Arc::new(RecordingFactory::new(Arc::clone(&events)));
        let pool = Arc::new(RecordingPool::new(Arc::clone(&events)));
        Self {
            events,
            hooks,
            factory,
            pool,
            redactor: Arc::new(Redactor::new(16).unwrap()),
        }
    }

    pub(super) fn prepare(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
    ) -> Result<PreparedRequest, PrepareFailure> {
        self.prepare_auth(args, req, &auth())
    }

    pub(super) fn prepare_auth(
        &self,
        args: &PassThroughArgs,
        req: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PreparedRequest, PrepareFailure> {
        let hooks = Arc::clone(&self.hooks);
        let client_pool = Arc::clone(&self.pool);
        let logs = Arc::clone(&self.factory);
        RequestPrep::new(PassThroughDeps {
            hooks,
            client_pool,
            config: Settings::default(),
            logs,
            redactor: Arc::clone(&self.redactor),
            destinations: LiveProviderHosts::default(),
        })
        .prepare(args, req, auth)
    }

    pub(super) fn ok(&self, args: &PassThroughArgs, req: &IncomingRequest) -> PreparedRequest {
        self.prepare(args, req).unwrap()
    }

    pub(super) fn failure(&self, args: &PassThroughArgs, req: &IncomingRequest) -> PrepareFailure {
        match self.prepare(args, req) {
            Ok(_) => panic!("prepare should have failed"),
            Err(failure) => failure,
        }
    }

    pub(super) fn spec(&self) -> RecordedSpec {
        let mut specs = self.factory.specs();
        assert_eq!(specs.len(), 1, "one logging object per prepare");
        specs.remove(0)
    }

    pub(super) fn view(&self) -> HookView {
        self.hooks.view().expect("the pre-call hook ran")
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.events.lock().unwrap().clone()
    }
}

#[derive(Clone)]
pub(super) struct StateView {
    pub(super) model: String,
    pub(super) user: Option<String>,
    pub(super) stream: Option<bool>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) litellm_params: IndexMap<String, Json>,
}

pub(super) fn state(logging: &PassThroughLoggingObject) -> StateView {
    logging
        .object
        .read(&mut |state| StateView {
            model: state.model.clone(),
            user: state.user.clone(),
            stream: state.stream,
            custom_llm_provider: state.custom_llm_provider.clone(),
            litellm_params: state.litellm_params.clone(),
        })
        .expect("the logging state is present")
}

pub(super) fn details(logging: &PassThroughLoggingObject) -> IndexMap<String, Json> {
    logging
        .object
        .read(&mut |state| state.model_call_details.clone())
        .expect("the logging state is present")
}

pub(super) fn guardrails_config(logging: &PassThroughLoggingObject) -> Option<Json> {
    logging
        .passthrough_guardrails_config
        .lock()
        .unwrap()
        .clone()
}

#[derive(Clone, Debug)]
pub(super) struct Captured {
    pub(super) method: Method,
    pub(super) uri: String,
    pub(super) headers: HeaderMap,
    pub(super) body: Vec<u8>,
}

#[derive(Clone)]
pub(super) struct Seen(Arc<Mutex<Vec<Captured>>>);

async fn capture(State(seen): State<Seen>, request: Request) -> StatusCode {
    let method = request.method().clone();
    let uri = request.uri().to_string();
    let headers = request.headers().clone();
    let body = to_bytes(request.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    seen.0.lock().unwrap().push(Captured {
        method,
        uri,
        headers,
        body,
    });
    StatusCode::OK
}

async fn teapot() -> (StatusCode, HeaderMap) {
    let mut headers = HeaderMap::new();
    headers.insert(
        header_name("x-upstream"),
        HeaderValue::from_static("teapot"),
    );
    (StatusCode::IM_A_TEAPOT, headers)
}

pub(super) async fn upstream() -> (Url, Seen, JoinSet<()>) {
    let seen = Seen(Arc::new(Mutex::new(Vec::new())));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let application = Router::new()
        .route("/capture", any(capture))
        .route("/teapot", any(teapot))
        .with_state(seen.clone());
    let mut server = JoinSet::new();
    server.spawn(async move { axum::serve(listener, application).await.unwrap() });
    (
        Url::parse(&format!("http://{address}/capture")).unwrap(),
        seen,
        server,
    )
}

pub(super) fn captured(seen: &Seen) -> Vec<Captured> {
    seen.0.lock().unwrap().clone()
}

pub(super) fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}
