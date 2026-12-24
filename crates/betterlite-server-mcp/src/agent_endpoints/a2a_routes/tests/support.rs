use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::provider::a2a::LiteLLMSendMessageResponse;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, AppAuth, HopAuth,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{
    JsonStream, StreamOpen, UpstreamAgentStream,
};
use betterlite_redact::secret::Redactor;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use betterlite_server_management::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use betterlite_server_management::shared_stream::generator::SharedStreamGenerator;
use betterlite_server_management::shared_stream::passthrough::PassThroughHooks;
use futures_util::StreamExt as _;
use futures_util::stream::iter;
use tower::ServiceExt as _;

use crate::agent_endpoints::a2a_routes::ports::{
    AgentFinder, AgentGate, AgentSend, FailureHook, PortFailure, SendRequest, SuccessHook,
};
use crate::agent_endpoints::a2a_routes::{A2aRouteState, A2aServices, routes};

pub(super) const AGENT_ID: &str = "agent-1";
pub(super) const PROXY_URL: &str = "https://proxy.example/a2a/agent-1";
pub(super) const INVOKE: &str = "/a2a/agent-1";
pub(super) const CARD: &str = "/a2a/agent-1/.well-known/agent-card.json";
pub(super) const CARD_JSON: &str = r#"{"name":"helper","url":"http://agent.test/a2a"}"#;
pub(super) const MESSAGE: &str =
    r#"{"message":{"messageId":"m-1","role":"user","parts":[{"kind":"text","text":"hi"}]}}"#;
pub(super) const PROVIDER_ONLY: &str = r#","litellm_params":{"custom_llm_provider":"langflow"}"#;
pub(super) const ANSWER: &str = r#"{"jsonrpc":"2.0","id":"req-1","result":{"kind":"message","messageId":"m-2","role":"agent","parts":[{"kind":"text","text":"hello"}]}}"#;
const KEY_FIELDS: &str = r#"{"api_key":"hashed-key-1","user_id":"user-1","team_id":"team-1"}"#;
const LOGGING_INIT: &str = r#"{"model":"a2a_agent/helper","call_type":"asend_message","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#;

// json! builds objects through serde_json::Map, a type the lint table bans
pub(super) fn json(text: &str) -> AgentJson {
    serde_json::from_str(text).unwrap()
}

pub(super) fn agent(card: &str, extra: &str) -> AgentResponse {
    serde_json::from_str(&format!(
        r#"{{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{card}{extra}}}"#
    ))
    .unwrap()
}

pub(super) fn rpc(method: &str, params: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":"req-1","method":"{method}","params":{params}}}"#)
}

pub(super) fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

// What the fakes saw, in call order
#[derive(Default)]
pub(super) struct Seen {
    pub(super) pre_calls: Vec<PreCalled>,
    pub(super) sends: Vec<Sent>,
    pub(super) successes: Vec<AgentJson>,
    pub(super) success_data: Vec<JsonMap>,
    pub(super) failures: Vec<String>,
    pub(super) enqueued: usize,
    pub(super) opened: Vec<AgentJson>,
}

pub(super) struct PreCalled {
    pub(super) data: JsonMap,
    pub(super) route: &'static str,
    pub(super) invoked_agent: Option<String>,
}

pub(super) struct Sent {
    pub(super) request_id: AgentJson,
    pub(super) model: String,
    pub(super) api_base: Option<String>,
    pub(super) litellm_params: AgentParams,
    pub(super) metadata: AgentJson,
    pub(super) headers: Option<HeaderPairs>,
    pub(super) deferred: bool,
}

#[derive(Clone, Copy)]
pub(super) enum SendReply {
    Answer,
    BadRequest,
    Failed,
}

pub(super) struct Harness {
    pub(super) seen: Arc<Mutex<Seen>>,
    pub(super) agent: Option<AgentResponse>,
    pub(super) allowed: bool,
    pub(super) pre_call_failure: Option<PreCallFailure>,
    pub(super) reply: SendReply,
    pub(super) events: Vec<AgentJson>,
}

impl Harness {
    pub(super) fn new(agent: Option<AgentResponse>) -> Self {
        Self {
            seen: Arc::default(),
            agent,
            allowed: true,
            pre_call_failure: None,
            reply: SendReply::Answer,
            events: Vec::new(),
        }
    }

    pub(super) fn with_agent() -> Self {
        Self::new(Some(agent(CARD_JSON, "")))
    }

    pub(super) fn seen(&self) -> MutexGuard<'_, Seen> {
        lock(&self.seen)
    }

    pub(super) async fn answer(&self, request: Request<Body>) -> (StatusCode, AgentJson) {
        let (status, text) = self.text(request).await;
        (status, serde_json::from_str(&text).unwrap())
    }

    pub(super) async fn text(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = routes(self.state()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn state(&self) -> A2aRouteState<Services> {
        let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
        A2aRouteState {
            agents: Arc::new(FakeAgents(self.agent.clone())),
            access: Arc::new(FakeGate(self.allowed)),
            pre_call: Arc::new(FakePreCall {
                seen: Arc::clone(&self.seen),
                failure: self.pre_call_failure.clone(),
            }),
            send: Arc::new(FakeSend {
                seen: Arc::clone(&self.seen),
                reply: self.reply,
            }),
            client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
            upstream: FakeUpstream {
                seen: Arc::clone(&self.seen),
                events: self.events.clone(),
            },
            app_auth: NoBackendAuth,
            hop_auth: NoBackendAuth,
            custom_urls: CustomUrls {
                proxy_base_url: Some("https://proxy.example".to_owned()),
            },
            success: Arc::new(Recorder(Arc::clone(&self.seen))),
            failure: Arc::new(Recorder(Arc::clone(&self.seen))),
            generator: Arc::new(SharedStreamGenerator::standalone(None)),
            push_urls: UrlValidator::new(SystemResolver, &[], &Verification::Enabled),
            version: "1.0.0".to_owned(),
            keepalive_seconds: None,
        }
    }
}

pub(super) fn request(
    method: Method,
    path: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::from(body.to_owned())).unwrap();
    request
        .extensions_mut()
        .insert(caller_through_key_stage(KEY_FIELDS));
    request
}

pub(super) fn post(body: &str, headers: &[(&str, &str)]) -> Request<Body> {
    request(Method::POST, INVOKE, body, headers)
}

pub(super) fn logging_state() -> LoggingState {
    let redactor = Redactor::new(16).unwrap();
    let init: LoggingInit = serde_json::from_str(LOGGING_INIT).unwrap();
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &redactor,
        || "generated".to_owned(),
        Duration::default,
    )
    .unwrap()
}

pub(super) struct Services;

impl A2aServices for Services {
    type Upstream = FakeUpstream;
    type App = NoBackendAuth;
    type Hop = NoBackendAuth;
    type Hooks = PassThroughHooks;
}

struct FakeAgents(Option<AgentResponse>);

#[async_trait]
impl AgentFinder for FakeAgents {
    async fn agent(&self, agent_id: &str) -> Option<AgentResponse> {
        self.0.clone().filter(|agent| agent.agent_id == agent_id)
    }
}

struct FakeGate(bool);

#[async_trait]
impl AgentGate for FakeGate {
    async fn is_allowed(
        &self,
        _agent_id: &str,
        _key: &UserAPIKeyAuth,
    ) -> Result<bool, AgentAccessError> {
        Ok(self.0)
    }
}

struct FakePreCall {
    seen: Arc<Mutex<Seen>>,
    failure: Option<PreCallFailure>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        lock(&self.seen).pre_calls.push(PreCalled {
            data: input.data.clone(),
            route: <&'static str>::from(input.route_type),
            invoked_agent: input
                .key
                .request_quota_view()
                .invoked_agent_id
                .map(str::to_owned),
        });
        if let Some(failure) = self.failure.clone() {
            return Err(PreCallError {
                failure,
                data: input.data,
            });
        }
        Ok(PreCallOutput {
            data: input.data,
            logging: logging_state(),
        })
    }
}

struct FakeSend {
    seen: Arc<Mutex<Seen>>,
    reply: SendReply,
}

#[async_trait]
impl AgentSend for FakeSend {
    async fn send(
        &self,
        request: SendRequest,
        logging: &mut LoggingState,
    ) -> Result<LiteLLMSendMessageResponse, PortFailure> {
        lock(&self.seen).sends.push(Sent {
            request_id: request.request_id,
            model: request.model,
            api_base: request.api_base,
            litellm_params: request.litellm_params,
            metadata: request.metadata,
            headers: request.agent_extra_headers,
            deferred: logging.deferred.defer_async_logging,
        });
        match self.reply {
            SendReply::Answer => Ok(serde_json::from_str(ANSWER).unwrap()),
            SendReply::BadRequest => Err(PortFailure::BadRequest {
                message: "bad message".to_owned(),
            }),
            SendReply::Failed => Err(PortFailure::Failed {
                message: "agent down".to_owned(),
            }),
        }
    }

    fn enqueue_deferred(&self, _logging: &mut LoggingState) {
        let mut seen = lock(&self.seen);
        seen.enqueued = seen.enqueued.saturating_add(1);
    }
}

struct Recorder(Arc<Mutex<Seen>>);

#[async_trait]
impl SuccessHook for Recorder {
    async fn post_call_success(
        &self,
        _key: &UserAPIKeyAuth,
        data: &mut JsonMap,
        response: AgentJson,
    ) -> Result<AgentJson, PortFailure> {
        let mut seen = lock(&self.0);
        seen.successes.push(response.clone());
        seen.success_data.push(data.clone());
        Ok(response)
    }
}

#[async_trait]
impl FailureHook for Recorder {
    async fn post_call_failure(
        &self,
        _key: &UserAPIKeyAuth,
        _request_data: &mut JsonMap,
        error: &(dyn Error + Send + Sync),
    ) {
        lock(&self.0).failures.push(error.to_string());
    }
}

pub(super) struct FakeUpstream {
    seen: Arc<Mutex<Seen>>,
    events: Vec<AgentJson>,
}

impl UpstreamAgentStream for FakeUpstream {
    fn stream(&self, open: StreamOpen) -> JsonStream {
        lock(&self.seen).opened.push(open.request_id);
        iter(self.events.clone().into_iter().map(Ok)).boxed()
    }
}

pub(super) struct NoBackendAuth;

impl AppAuth for NoBackendAuth {
    type Failure = Infallible;

    fn resolve(
        &self,
        _litellm_params: &AgentParams,
    ) -> impl Future<Output = Result<Option<HeaderPairs>, Infallible>> + Send {
        ready(Ok(None))
    }
}

impl HopAuth for NoBackendAuth {
    type Failure = Infallible;

    fn resolve(
        &self,
        _litellm_params: &AgentParams,
        _custom_llm_provider: Option<&str>,
    ) -> impl Future<Output = Result<Option<HeaderPairs>, Infallible>> + Send {
        ready(Ok(None))
    }
}
