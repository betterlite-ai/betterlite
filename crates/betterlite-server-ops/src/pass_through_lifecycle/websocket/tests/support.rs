#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::pending;
use std::mem::take;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::realtime_contracts::close::CloseFrame;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::UpstreamBodyText;
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue,
};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamLoggingState, StreamSuccessCall, StreamSuccessDispatch,
};
use betterlite_logging::reservation_binding::ReservationBinder;
use betterlite_logging::worker::{Admission, Rejection};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use chrono::{DateTime, FixedOffset};
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use serde::Serialize;
use url::Url;

use super::super::{
    ClientFrame, ClientSocket, ConnectError, SocketError, UpstreamConnector, UpstreamEvent,
    UpstreamSocket, WebSocketArgs, WebSocketDeps, WebSocketRelay, WebSocketRelayError,
};
use crate::config_overlay_port::runtime_overrides::url_policy::LiveProviderHosts;
use crate::pass_through_lifecycle::request_prep::errors::{
    HookError, LoggingFailure, PassThroughError,
};
use crate::pass_through_lifecycle::request_prep::logging::{
    LoggingObjectFactory, LoggingObjectSpec, PassThroughLoggingObject,
};
use crate::pass_through_lifecycle::request_prep::types::{
    FailureCause, PreCallInput, ProxyHooks, ResponseView,
};
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::dispatcher::NormalizedPassthroughPayload;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::error::ProviderLogError;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::input::{
    PassThroughResponseBody, ProviderLogInput,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::completion::{
    PassThroughSuccessCompletion, PassthroughNormalizer,
};
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PAYLOAD_KEY;
use betterlite_server_passthrough::pass_through_logging::success_completion::testing::{
    self, SilentEarlyExits,
};
use betterlite_server_passthrough::passthrough::callbacks::TeamCallbackWiring;
use betterlite_server_passthrough::passthrough::websocket::WebSocketState;

include!("support/sockets.rs");
include!("support/hooks.rs");
include!("support/logging.rs");

pub(super) const TARGET: &str = "wss://api.example.test/v1/realtime";
pub(super) const HOOK_MESSAGE: &str = "boom";
pub(super) const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0c9902b7-01";

pub(super) fn args() -> WebSocketArgs {
    WebSocketArgs {
        target: TARGET.to_owned(),
        custom_headers: IndexMap::new(),
        forward_headers: false,
        endpoint: Some("/v1/realtime".to_owned()),
        cost_per_request: None,
        accept_websocket: true,
        setup_model_rewriter: None,
    }
}

pub(super) fn vertex_args() -> WebSocketArgs {
    let mut request = args();
    request.endpoint = Some("/vertex_ai/live".to_owned());
    request
}

pub(super) fn json(source: &str) -> Json {
    serde_json::from_str(source).unwrap()
}

pub(super) fn as_json<T>(value: &T) -> Json
where
    T: Serialize,
{
    serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
}

pub(super) fn custom_headers(pairs: &[(&str, &str)]) -> IndexMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub(super) fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    map
}

pub(super) fn auth() -> UserAPIKeyAuth {
    auth_from(r#"{"api_key":"sk-test","user_id":"user-1"}"#)
}

pub(super) fn auth_from(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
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
pub(super) struct NormalizeCapture {
    pub(super) status_code: u16,
    pub(super) response_headers: HeaderMap,
    pub(super) body: UpstreamBodyText,
    pub(super) request_method: String,
    pub(super) request_url: Url,
    pub(super) request_headers: HeaderMap,
    pub(super) call_log_model: String,
    pub(super) call_log_stream: Option<bool>,
    pub(super) call_log_id: String,
    pub(super) call_log_user: Option<String>,
    pub(super) call_log_params: IndexMap<String, Json>,
    pub(super) call_details: IndexMap<String, Json>,
    pub(super) payload: Option<Json>,
    pub(super) response_body: Option<PassThroughResponseBody>,
    pub(super) request_body: JsonMap,
    pub(super) url_route: String,
    pub(super) result: String,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) end_time: DateTime<FixedOffset>,
    pub(super) cache_hit: bool,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) kwargs: PassThroughLoggingKwargs,
}

pub(super) struct CapturingNormalizer {
    outcome: Mutex<Option<Result<NormalizedPassthroughPayload, ProviderLogError>>>,
    captures: Mutex<Vec<NormalizeCapture>>,
}

impl CapturingNormalizer {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            outcome: Mutex::new(Some(Ok(NormalizedPassthroughPayload {
                standard_logging_response_object: None,
                kwargs: PassThroughLoggingKwargs::default(),
            }))),
            captures: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn captures(&self) -> Vec<NormalizeCapture> {
        self.captures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    pub(super) fn capture(&self) -> NormalizeCapture {
        let mut captures = self.captures();
        assert_eq!(captures.len(), 1, "one completion per relay");
        captures.remove(0)
    }
}

#[async_trait]
impl PassthroughNormalizer for CapturingNormalizer {
    async fn normalize(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<NormalizedPassthroughPayload, ProviderLogError> {
        self.captures
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record_normalize(&input));
        let outcome = self
            .outcome
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        outcome.unwrap_or_else(|| Err(ProviderLogError::NotBuilt { branch: "fixture" }))
    }
}

fn record_normalize(input: &ProviderLogInput<'_>) -> NormalizeCapture {
    let payload = input
        .logging_obj
        .read(&mut |state| state.model_call_details.get(PAYLOAD_KEY).cloned())
        .flatten();
    NormalizeCapture {
        status_code: input.response.status_code.as_u16(),
        response_headers: input.response.response_headers.clone(),
        body: input.response.body.clone(),
        request_method: input.request_method.to_owned(),
        request_url: input.request_url.clone(),
        request_headers: input.request_headers.clone(),
        call_log_model: input.call_log.model.clone(),
        call_log_stream: input.call_log.stream,
        call_log_id: input.call_log.litellm_call_id.clone(),
        call_log_user: input.call_log.user.clone(),
        call_log_params: input.call_log.litellm_params.clone(),
        call_details: input.call_log.model_call_details.clone(),
        payload,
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

pub(super) struct Harness {
    pub(super) events: Arc<Mutex<Vec<String>>>,
    pub(super) client: Arc<FakeClient>,
    pub(super) upstream: Arc<FakeUpstream>,
    pub(super) hooks: Arc<RecordingHooks>,
    pub(super) factory: Arc<RecordingFactory>,
    pub(super) queue: Arc<RecordingQueue>,
    pub(super) binder: Arc<RecordingBinder>,
    pub(super) connector: Arc<RecordingConnector>,
    pub(super) normalizer: Arc<CapturingNormalizer>,
    completion: Arc<PassThroughSuccessCompletion>,
    auth: UserAPIKeyAuth,
}

impl Harness {
    pub(super) fn new() -> Self {
        Self::with_auth(auth())
    }

    pub(super) fn with_auth(auth: UserAPIKeyAuth) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let client = FakeClient::new(Arc::clone(&events));
        let upstream = FakeUpstream::new();
        let hooks = RecordingHooks::new(Arc::clone(&events));
        let factory = RecordingFactory::new(Arc::clone(&events));
        let queue = RecordingQueue::new(Arc::clone(&events));
        let binder = RecordingBinder::new(Arc::clone(&events));
        let connector = RecordingConnector::new(Arc::clone(&events), Arc::clone(&upstream));
        let normalizer = CapturingNormalizer::new();
        let exits = Arc::new(SilentEarlyExits);
        let completion = testing::completion(
            Arc::clone(&normalizer),
            Arc::clone(&exits),
            Arc::clone(&exits),
            exits,
        );
        Self {
            events,
            client,
            upstream,
            hooks,
            factory,
            queue,
            binder,
            connector,
            normalizer,
            completion: Arc::new(completion),
            auth,
        }
    }

    fn deps(&self) -> WebSocketDeps {
        let hooks_copy: Arc<RecordingHooks> = Arc::clone(&self.hooks);
        let hooks_object: Arc<dyn ProxyHooks> = hooks_copy;
        let factory_copy: Arc<RecordingFactory> = Arc::clone(&self.factory);
        let logs_factory: Arc<dyn LoggingObjectFactory> = factory_copy;
        let queue_copy: Arc<RecordingQueue> = Arc::clone(&self.queue);
        let queue_worker: Arc<dyn StreamLoggingQueue> = queue_copy;
        let binder_copy: Arc<RecordingBinder> = Arc::clone(&self.binder);
        let reservation_binder: Arc<dyn ReservationBinder> = binder_copy;
        let connector_copy: Arc<RecordingConnector> = Arc::clone(&self.connector);
        let upstream_connector: Arc<dyn UpstreamConnector> = connector_copy;
        WebSocketDeps {
            hooks: hooks_object,
            logs: logs_factory,
            worker: queue_worker,
            completion: Arc::clone(&self.completion),
            binder: reservation_binder,
            connector: upstream_connector,
            redactor: Arc::new(Redactor::new(16).unwrap()),
            destinations: LiveProviderHosts::default(),
        }
    }

    pub(super) async fn run(&self, args: &WebSocketArgs) -> Result<(), WebSocketRelayError> {
        WebSocketRelay::new(self.deps())
            .relay(args, self.client.as_ref(), &self.auth)
            .await
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn spec(&self) -> RecordedSpec {
        self.factory.spec()
    }

    pub(super) fn details(&self) -> IndexMap<String, Json> {
        self.factory
            .logging()
            .object
            .read(&mut |state| state.model_call_details.clone())
            .expect("the logging state is present")
    }

    pub(super) fn state(&self) -> StateView {
        self.factory
            .logging()
            .object
            .read(&mut |state| StateView {
                model: state.model.clone(),
                user: state.user.clone(),
                stream: state.stream,
                litellm_params: state.litellm_params.clone(),
            })
            .expect("the logging state is present")
    }
}

#[derive(Clone, Debug)]
pub(super) struct StateView {
    pub(super) model: String,
    pub(super) user: Option<String>,
    pub(super) stream: Option<bool>,
    pub(super) litellm_params: IndexMap<String, Json>,
}

pub(super) fn object(value: &Json) -> &IndexMap<String, Json> {
    match value {
        Json::Object(map) => map,
        other @ (Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            panic!("expected a JSON object, got {other:?}")
        }
    }
}

pub(super) fn close(code: u16, reason: &str) -> CloseFrame {
    CloseFrame {
        code,
        reason: reason.to_owned(),
    }
}

pub(super) fn cause_text(cause: &FailureCause) -> String {
    match cause {
        FailureCause::Other(text) => text.clone(),
        other @ (FailureCause::ModifyResponse(_)
        | FailureCause::Http(_)
        | FailureCause::Proxy(_)) => {
            panic!("expected an Other failure cause, got {other:?}")
        }
    }
}
