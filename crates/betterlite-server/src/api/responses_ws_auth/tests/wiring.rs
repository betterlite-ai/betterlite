#![cfg(test)]

use axum::Router;
use axum::body::Body;
use axum::extract::OriginalUri;
use axum::routing::post;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::key_context::model_access::{
    FallbackRouteProbe as _, KeyModelAuthorizer as _, RequestModelSource as _,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_ws_history::provider::ProviderResolution as _;
use betterlite_core::api::responses_ws_managed::provider::{
    ProviderChunk, ResponsesStream as _, ResponsesStreaming as _,
};
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::{
    StreamSuccessCall, StreamSuccessDispatch as _,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_shapes::websocket::PresidioGuardrailCallback as _;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use chrono::DateTime;
use futures_util::future::BoxFuture;
use http::{Request, header};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use tracing::field::Field;
use tracing::{Event, Subscriber, subscriber};
use tracing_subscriber::{
    Layer, Registry,
    layer::{Context, SubscriberExt as _},
};

use super::super::{
    PATH,
    admission::synthetic,
    live::{Handshake, ModelSource, gateway, retain_headers},
    managed::{Selected, TurnLogging, Turns},
    relay::NoGuard,
    transport::{request_defaults, target_url},
};
use super::{Event as Frame, FLAT, Mode, network, trace};
use crate::app::inference::pre_call::pre_call_step;
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

#[test]
fn secure_url() {
    let request = Request::get("https://proxy.example/responses?model=test")
        .body(())
        .unwrap();
    let mock = synthetic(request.into_parts().0, &Json::Text("test".to_owned())).unwrap();
    assert_eq!(
        mock.extensions().get::<OriginalUri>().unwrap().0,
        "wss://proxy.example/responses?model=test"
    );
    assert_eq!(mock.uri().path(), PATH);
}

#[test]
fn scoped_headers() {
    let mut request = Request::get(PATH)
        .header(header::AUTHORIZATION, "Bearer sk-fixed")
        .body(Body::empty())
        .unwrap();
    retain_headers(&mut request, "/v1/realtime");
    assert!(request.extensions().get::<Handshake>().is_none());
    retain_headers(&mut request, PATH);
    let original = request.extensions().get::<Handshake>().unwrap();
    assert!(
        original
            .0
            .get(header::AUTHORIZATION)
            .unwrap()
            .is_sensitive()
    );
    let mut post_request = Request::post(PATH).body(Body::empty()).unwrap();
    retain_headers(&mut post_request, PATH);
    assert!(post_request.extensions().get::<Handshake>().is_none());
}

#[tokio::test]
async fn model_denials() {
    let server = state_for(&empty_config());
    let source = ModelSource {
        state: &server,
        rule: None,
        route: PATH,
    };
    let data = JsonObject::from([("model".to_owned(), Json::Text("excluded".to_owned()))]);
    let requested = source.model(&data).unwrap();
    assert_eq!(requested, RequestedModels::One("excluded".to_owned()));
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"token":"hash-1","models":["allowed"]}"#).unwrap(),
    ))
    .unwrap();
    let denied = source.authorize(&requested, &auth).await.unwrap_err();
    assert!(denied.to_string().contains("denies"));
    source.probe("excluded").await.unwrap_err();
    let live = gateway(&server, pre_call_step(&server), Router::new());
    let request = Request::post(PATH).body(Bytes::new()).unwrap();
    let missing = live
        .services
        .authorize(&request, &mut auth)
        .await
        .unwrap_err();
    assert_eq!(missing.to_string(), "Model access checks unavailable");
}

// is_valid_fallback_model passes a model route_request routes, the router's own aliases included
#[tokio::test]
async fn fallback_probe_plans_on_the_router() {
    let server = network::server("http://127.0.0.1:1");
    let source = ModelSource {
        state: &server,
        rule: None,
        route: PATH,
    };
    source.probe("gpt-4o").await.unwrap();
    source.probe("gpt-alias").await.unwrap();
    let denial = source.probe("missing").await.unwrap_err();
    assert!(
        denial
            .0
            .message
            .contains("Invalid model name passed in model=missing"),
        "{}",
        denial.0.message
    );
}

// the plan runs route_a2a_agent_request's registry and URL checks, so an agent that can't be called is no valid fallback
#[tokio::test]
async fn fallback_probe_checks_the_agent() {
    let server = network::server("http://127.0.0.1:1");
    let agents = [
        r#"{"agent_id":"agent-1","agent_name":"support","agent_card_params":{"url":"http://agent.example/a2a","name":"support"}}"#,
        r#"{"agent_id":"agent-3","agent_name":"silent","agent_card_params":{"name":"silent"}}"#,
    ];
    let registry = &server.shared.agents.registry;
    agents
        .iter()
        .map(|wire| serde_json::from_str::<AgentResponse>(wire).unwrap())
        .for_each(|agent| registry.register_agent(agent));
    let source = ModelSource {
        state: &server,
        rule: None,
        route: PATH,
    };
    source.probe("a2a/support").await.unwrap();
    let absent = source.probe("a2a/missing").await.unwrap_err().0.message;
    assert!(absent.contains("a2a/missing"), "{absent}");
    let silent = source.probe("a2a/silent").await.unwrap_err().0.message;
    assert!(silent.contains("a2a/silent"), "{silent}");
    assert!(!silent.contains("not allowed"), "{silent}");
}

// the model read-through installs the first router during the probe's refresh, and the retry plans on it
#[tokio::test]
async fn fallback_probe_reads_through_a_missing_model() {
    let server = network::late("http://127.0.0.1:1");
    let source = ModelSource {
        state: &server,
        rule: None,
        route: PATH,
    };
    source.probe("gpt-4o").await.unwrap();
    assert!(server.shared.router.get().is_some());
}

async fn session_error(state: &Arc<ServerState>, model: &str) -> Object {
    let live = gateway(state, pre_call_step(state), Router::new());
    let socket = trace(FLAT, Mode::Normal, false);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let request = Request::get(PATH).body(()).unwrap();
    let parts = request.into_parts().0;
    Box::pin(live.session(socket.as_ref(), parts, key, Some(model.to_owned()))).await;
    let text = socket.observed().into_iter().find_map(|event| {
        if let Frame::Text(sent) = event {
            Some(sent)
        } else {
            None
        }
    });
    serde_json::from_str(&text.unwrap()).unwrap()
}

// _raise_if_model_fully_blocked answers 403 before any pick, and an unknown model keeps route_request's 400
#[tokio::test]
async fn blocked_and_unknown_models_fail_the_session() {
    let server = network::paused("http://127.0.0.1:1");
    let blocked = session_error(&server, "gpt-4o").await;
    assert_eq!(blocked.get("status").and_then(JsonValue::as_i64), Some(403));
    let refused = blocked.get("error").unwrap().get("message").unwrap();
    assert!(
        refused.as_str().unwrap().contains("Model is blocked"),
        "{refused}"
    );
    let unknown = session_error(&server, "unlisted").await;
    assert_eq!(unknown.get("status").and_then(JsonValue::as_i64), Some(400));
    let missing = unknown.get("error").unwrap().get("message").unwrap();
    assert!(
        missing
            .as_str()
            .unwrap()
            .contains("Invalid model name passed in model=unlisted"),
        "{missing}"
    );
}

#[test]
fn native_defaults() {
    let metadata: JsonObject =
        serde_json::from_str(r#"{"metadata":{"identity":"private"}}"#).unwrap();
    assert!(request_defaults(&metadata).unwrap().is_none());
    let params: JsonObject = serde_json::from_str(r#"{"instructions":"speak"}"#).unwrap();
    let defaults = request_defaults(&params).unwrap().unwrap();
    assert_eq!(
        defaults.fill_missing,
        BTreeMap::from([("instructions".to_owned(), Json::Text("speak".to_owned()))])
    );
    let extra: JsonObject = serde_json::from_str(r#"{"extra_body":{"color":"red"}}"#).unwrap();
    let overrides = request_defaults(&extra).unwrap().unwrap();
    assert_eq!(
        overrides.overrides.get("color"),
        Some(&Json::Text("red".to_owned()))
    );
}

#[tokio::test]
async fn native_urls() {
    let server = network::server("https://provider.test");
    let deployment = server
        .executor
        .deployments
        .iter()
        .find(|item| item.model_group == "gpt-4o")
        .unwrap();
    let url = target_url(deployment, "test", "openai").unwrap();
    assert_eq!(url.as_str(), "wss://provider.test/v1/responses?model=test");
    let mut configured = deployment.clone();
    configured
        .override_base("http://provider.test/v1?model=fixed")
        .unwrap();
    assert_eq!(
        target_url(&configured, "test", "openai").unwrap().query(),
        Some("model=fixed")
    );
    configured
        .override_base("http://provider.test/v1?foo=bar")
        .unwrap();
    assert_eq!(
        target_url(&configured, "test", "openai").unwrap().query(),
        Some("foo=bar&model=test")
    );
}

#[tokio::test]
async fn native_no_guard() {
    let data = BTreeMap::new();
    assert!(NoGuard.presidio_settings(&data).is_none());
    assert_eq!(
        NoGuard
            .check_pii("verbatim", false, None, &data)
            .await
            .unwrap(),
        "verbatim"
    );
}

#[tokio::test]
async fn managed_events() {
    let resolver = Selected("anthropic/claude".to_owned());
    assert_eq!(resolver.resolve("group").unwrap(), "anthropic");
    check_events("data: 1\n\ndata: 2\n\ndata: [DONE]\n\n").await;
}

#[tokio::test]
async fn managed_eof() {
    check_events("data: 1\n\ndata: 2").await;
}

async fn check_events(payload: &'static str) {
    let router = mock_turns(payload);
    let state = state_for(&empty_config());
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"token":"hash-1","models":["allowed"]}"#).unwrap(),
    ))
    .unwrap();
    let service = Turns {
        router: &router,
        context: None,
        authorized: "group",
        key: &key,
        source: ModelSource {
            state: &state,
            rule: None,
            route: PATH,
        },
    };
    let data = serde_json::from_str(r#"{"api_key":"private","stream":true}"#).unwrap();
    let Err(denial) = service.stream("excluded", &data).await else {
        panic!("an ungranted model reached the provider")
    };
    assert!(denial.to_string().contains("denies"));
    let mut stream = service.stream("allowed", &data).await.unwrap();
    let Some(ProviderChunk::Json(first)) = stream.next_chunk().await.unwrap() else {
        panic!("missing first event")
    };
    let Some(ProviderChunk::Json(second)) = stream.next_chunk().await.unwrap() else {
        panic!("missing second event")
    };
    assert_eq!(serde_json::to_string(&first).unwrap(), "1");
    assert_eq!(serde_json::to_string(&second).unwrap(), "2");
    assert!(stream.next_chunk().await.unwrap().is_none());
}

#[derive(Clone, Default)]
struct Records(Arc<Mutex<Vec<String>>>);
impl<S> Layer<S> for Records
where
    S: Subscriber,
{
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        event.record(&mut |field: &Field, value: &dyn Debug| {
            if field.name() == "message" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        });
    }
}
impl ProxyHooks for Records {
    fn pre_call_hook<'call>(
        &'call self,
        _call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<Object>, ProxyHookError>> {
        Box::pin(async { Ok(None) })
    }
    fn during_call_hook<'call>(
        &'call self,
        _call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        Box::pin(async { Ok(()) })
    }
    fn post_call_success_hook<'call>(
        &'call self,
        _call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(async { Ok(JsonValue::Null) })
    }
    fn post_call_failure_hook<'call>(
        &'call self,
        input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        assert_eq!(input.route, Some(PATH));
        self.0
            .lock()
            .unwrap()
            .push(format!("hook: {}", input.error));
        Box::pin(async { None })
    }
    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async { BTreeMap::new() })
    }
    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

#[tokio::test]
async fn live_failure() {
    let state = state_for(&empty_config());
    let record = Records::default();
    let _guard = subscriber::set_default(Registry::default().with(record.clone()));
    install_hooks_service(&state.shared.proxy_logging, Arc::new(record.clone()));
    let live = gateway(&state, pre_call_step(&state), Router::new());
    let socket = trace(FLAT, Mode::Normal, false);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let request = Request::get(PATH).body(()).unwrap();
    Box::pin(live.session(
        socket.as_ref(),
        request.into_parts().0,
        key,
        Some("unlisted".to_owned()),
    ))
    .await;
    let logs = record.0.lock().unwrap();
    assert!(
        logs.iter()
            .any(|message| message.contains("Responses WebSocket error"))
    );
    assert!(
        logs.iter()
            .any(|message| message.contains("hook: 400:") && message.contains("unlisted"))
    );
}

#[tokio::test]
async fn turn_logging() {
    let server = state_for(&empty_config());
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let request = Request::post(PATH).body(()).unwrap();
    let step = pre_call_step(&server);
    let input = PreCallInput {
        data: serde_json::from_str(r#"{"model":"test"}"#).unwrap(),
        request: &request.into_parts().0,
        key: &key,
        route_type: RouteType::ResponsesWebsocket,
        version: None,
        model: Some("test"),
        skip_guardrails: false,
    };
    let mut output = step.pre_call(input).await.unwrap();
    let record = Records::default();
    let _guard = subscriber::set_default(Registry::default().with(record.clone()));
    let now = DateTime::UNIX_EPOCH.fixed_offset();
    TurnLogging
        .dispatch_success(StreamSuccessCall {
            state: &mut output.logging,
            correlation: &mut CorrelationContext::default(),
            result: SuccessResult::Other(Json::Null),
            start_time: now,
            end_time: now,
            cache_hit: false,
            kwargs: &PassThroughLoggingKwargs::default(),
        })
        .await;
    assert!(
        record
            .0
            .lock()
            .unwrap()
            .iter()
            .any(|message| message.contains("Responses WebSocket turn done"))
    );
}

fn mock_turns(payload: &'static str) -> Router {
    Router::new().route(
        PATH,
        post(move |body: Bytes| async move {
            let data: JsonObject = serde_json::from_slice(&body).unwrap();
            assert_eq!(data.get("model"), Some(&Json::Text("allowed".to_owned())));
            assert_eq!(data.get("stream"), Some(&Json::Bool(true)));
            assert!(!data.contains_key("api_key"));
            payload
        }),
    )
}
