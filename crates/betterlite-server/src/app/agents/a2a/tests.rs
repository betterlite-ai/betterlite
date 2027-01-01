#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error as _;
use std::future::{Future, pending, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use betterlite_a2a::agentcore_transform::{AgentCoreError, TransformError};
use betterlite_a2a::completion_bridge::EventSource as _;
use betterlite_a2a::completion_bridge::dispatch::{BridgeError, CompletionError};
use betterlite_a2a::send::error::{SendCallError, SendEntryError};
use betterlite_a2a::streaming_iterator::{StreamSuccessCall, StreamSuccessDispatch as _};
use betterlite_a2a::watsonx_credentials::token_cache::TokenStore as _;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::ReservationFinality;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::provider::a2a::{JsonRpcId, LiteLLMSendMessageResponse};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_stream::error::{MessageError, StreamError};
use betterlite_proxy::agent_endpoints::a2a_stream::ports::{StreamOpen, UpstreamAgentStream as _};
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_base::middleware::budget_release::{BudgetReleaseLayer, ReservationReleaser};
use betterlite_server_mcp::agent_endpoints::a2a_routes;
use betterlite_server_mcp::agent_endpoints::a2a_routes::ports::{
    AgentFinder, AgentGate as _, AgentSend, FailureHook as _, PortFailure, SendRequest,
    SuccessHook as _,
};
use betterlite_server_mcp::agent_endpoints::a2a_routes::{A2aRouteState, A2aServices};
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use futures_util::future::{Either, select};
use futures_util::stream;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::time::{advance, sleep, timeout};
use tower::ServiceExt as _;
use uuid::Uuid;

mod budget;
mod guardrailed;
mod setup;
mod streaming;

use super::hooks::{A2aLogging, hook_failure};
use super::lookup::A2aAccess;
use super::reservation::{StreamBudget, hold_for_stream};
use super::runtime::a2a_runtime;
use super::send::{A2aSend, EntryError, port_failure};
use super::setup::Setup;
use super::state::route_state;
use super::stream::{raised, stream_call};
use super::{routes, routes_with_budget};
use crate::app::agents::a2a_ports::error::{A2aCompletionError, A2aProviderError};
use crate::app::agents::mount;
use crate::app::agents::services::access_groups::ServerAccessGroupReads;
use crate::app::agents::services::tests::{Groups, access_reads};
use crate::app::inference::chat_stream::tests::logging_state;
use crate::app::inference::shared_stream_ports::PerStreamHooks;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::{RecordingProxyHooks, proxy_logging};
use crate::registry_read_through::{RegistryReadThrough, Resync, ResyncError};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::{empty_config, state_for, state_in};
use crate::spend::settlement::ports::ReservationSettlement;
use crate::sse_data_generator::types::{
    CleanupOutcome, FailureKind, FailureParam, FailureType, ItemStream, StreamFailure,
    StreamHooks as _,
};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use opentelemetry::Context;

const AGENT: &str = r#"{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{"name":"helper","url":"http://agent.test/a2a"}}"#;
const MANAGED: &str = r#"{"agent_id":"agent-2","agent_name":"managed","agent_card_params":{},"identity_managed":true}"#;
const PARAMS: &str =
    r#"{"message":{"messageId":"m-1","role":"user","parts":[{"kind":"text","text":"hi"}]}}"#;
const MISSING_CLIENT: &str = "Either a2a_client or api_base is required for standard A2A flow";
const MASTER_KEY: &str = "sk-a2a-test";

fn agent(text: &str) -> AgentResponse {
    serde_json::from_str(text).unwrap()
}

fn json(text: &str) -> AgentJson {
    serde_json::from_str(text).unwrap()
}

// the read-through's resync: it counts its calls, and when it holds an agent it registers it and answers true
struct CountingResync {
    registry: Arc<AgentRegistry>,
    loads: Option<AgentResponse>,
    calls: Arc<AtomicUsize>,
}

impl Resync for CountingResync {
    fn resync(&self, _key: &str) -> impl Future<Output = Result<bool, ResyncError>> + Send {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(loaded) = self.loads.clone() {
            self.registry.register_agent(loaded);
        }
        ready(Ok(self.loads.is_some()))
    }
}

fn counting_reads(
    state: &ServerState,
    loads: Option<AgentResponse>,
    calls: &Arc<AtomicUsize>,
) -> ServerAccessGroupReads<CountingResync> {
    let shared = access_reads(state, &Arc::new(Groups::default()));
    let resync = CountingResync {
        registry: Arc::clone(&shared.registry),
        loads,
        calls: Arc::clone(calls),
    };
    ServerAccessGroupReads {
        registry: Arc::clone(&shared.registry),
        read_through: Arc::new(RegistryReadThrough::new(resync)),
        has_database: true,
        teams: Arc::clone(&shared.teams),
    }
}

#[rstest]
#[case::by_id("agent-1")]
#[case::by_name("helper")]
#[tokio::test]
async fn lookup_finds_a_config_agent_without_the_read_through(#[case] key: &str) {
    let state = state_for(&empty_config());
    state.shared.agents.registry.register_agent(agent(AGENT));
    let calls = Arc::new(AtomicUsize::new(0));
    let reads = counting_reads(&state, None, &calls);
    let found = reads.agent(key).await.unwrap();
    assert_eq!(found.agent_id, "agent-1");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn lookup_asks_the_read_through_once_after_both_misses() {
    let state = state_for(&empty_config());
    let calls = Arc::new(AtomicUsize::new(0));
    let reads = counting_reads(&state, None, &calls);
    assert!(reads.agent("missing").await.is_none());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn lookup_reads_the_registry_again_when_the_read_through_loaded_the_agent() {
    let state = state_for(&empty_config());
    let calls = Arc::new(AtomicUsize::new(0));
    let reads = counting_reads(&state, Some(agent(AGENT)), &calls);
    let found = reads.agent("helper").await.unwrap();
    assert_eq!(found.agent_name, "helper");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn route_state_is_built_over_the_shared_registry_and_settings() {
    let state = state_for(&empty_config());
    state.shared.agents.registry.register_agent(agent(AGENT));
    let built = route_state(&state).unwrap();
    let found = built.agents.agent("helper").await.unwrap();
    assert_eq!(found.agent_id, "agent-1");
    assert_eq!(built.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(built.custom_urls.proxy_base_url, None);
    assert_eq!(built.keepalive_seconds, None);
    assert!(Arc::ptr_eq(
        built.generator.redactor.as_ref().unwrap(),
        &state.redactor
    ));
}

fn keyed_state() -> Arc<ServerState> {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER_KEY));
    state_for(&config)
}

#[rstest]
#[case::card("GET", "/a2a/agent-1/.well-known/agent-card.json")]
#[case::legacy_card("GET", "/a2a/agent-1/.well-known/agent.json")]
#[case::invoke("POST", "/a2a/agent-1")]
#[case::send("POST", "/a2a/agent-1/message/send")]
#[case::v1_send("POST", "/v1/a2a/agent-1/message/send")]
#[tokio::test]
async fn mounted_routes_refuse_a_request_without_a_key(#[case] method: &str, #[case] path: &str) {
    let state = keyed_state();
    let application = with_key_auth(mount(Router::new(), &state), &state);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = application.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::card("GET", "/a2a/agent-1/.well-known/agent-card.json")]
#[case::legacy_card("GET", "/a2a/agent-1/.well-known/agent.json")]
#[case::invoke("POST", "/a2a/agent-1")]
#[case::send("POST", "/a2a/agent-1/message/send")]
#[case::v1_send("POST", "/v1/a2a/agent-1/message/send")]
#[tokio::test(start_paused = true)]
async fn key_auth_times_out_an_incomplete_upload(#[case] method: &str, #[case] path: &str) {
    let state = keyed_state();
    let application = with_key_auth(routes(&state), &state);
    let partial =
        stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"{"))]).chain(stream::pending());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from_stream(partial))
        .unwrap();
    let response = timeout(Duration::from_secs(91), application.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}

fn key() -> UserAPIKeyAuth {
    let fields = r#"{"api_key":"hashed-key-1","user_id":"user-1"}"#;
    UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap()
}

#[rstest]
#[case::plain_agent(AGENT, "agent-1", true)]
#[case::managed_without_identity_row(MANAGED, "agent-2", false)]
#[tokio::test]
async fn access_answers_through_the_shared_resolver(
    #[case] registered: &str,
    #[case] agent_id: &str,
    #[case] allowed: bool,
) {
    let state = state_for(&empty_config());
    state
        .shared
        .agents
        .registry
        .register_agent(agent(registered));
    let gate = A2aAccess {
        access: Arc::clone(&state.jwt_team_authorization.agents.access),
    };
    assert_eq!(gate.is_allowed(agent_id, &key()).await.unwrap(), allowed);
}

#[rstest]
#[case::session_id(
    &SendEntryError::Bridge(BridgeError::Provider(A2aProviderError::AgentCore(Box::new(
        AgentCoreError::Transform(TransformError::SessionId { session_id: "short".to_owned() })
    )))),
    true
)]
#[case::missing_params(
    &SendEntryError::Bridge(BridgeError::Provider(A2aProviderError::AgentCore(Box::new(
        AgentCoreError::Transform(TransformError::MissingParams)
    )))),
    false
)]
#[case::provider_delivery(
    &SendEntryError::Bridge(BridgeError::Provider(A2aProviderError::Delivery)),
    false
)]
#[case::call(&SendEntryError::Call(SendCallError::MissingClient), false)]
fn send_failures_answer_bad_request_only_for_a_bad_request_error(
    #[case] error: &EntryError,
    #[case] bad_request: bool,
) {
    let message = error.to_string();
    let expected = if bad_request {
        PortFailure::BadRequest { message }
    } else {
        PortFailure::Failed { message }
    };
    assert_eq!(
        format!("{:?}", port_failure(error)),
        format!("{expected:?}")
    );
}

#[rstest]
#[case::http(ProxyHookError::Http { status: 403, detail: "denied".to_owned() }, r#"Http { status: 403, detail: String("denied") }"#)]
#[case::guardrail(
    ProxyHookError::GuardrailRaised { message: "blocked".to_owned(), guardrail_name: None, status: 400, blocked_content: true },
    r#"Failed { message: "blocked" }"#
)]
#[case::rejected(
    ProxyHookError::RejectedRequest { message: "rejected".to_owned(), model: "m".to_owned() },
    r#"BadRequest { message: "rejected" }"#
)]
#[case::provider_400(ProxyHookError::Provider { status: 400, message: "bad".to_owned() }, r#"BadRequest { message: "bad" }"#)]
#[case::provider_429(ProxyHookError::Provider { status: 429, message: "slow".to_owned() }, r#"Failed { message: "slow" }"#)]
#[case::other(ProxyHookError::Other("boom".to_owned()), r#"Failed { message: "boom" }"#)]
fn success_hook_failures_keep_the_route_answer(
    #[case] error: ProxyHookError,
    #[case] expected: &str,
) {
    assert_eq!(format!("{:?}", hook_failure(error)), expected);
}

struct AnsweringAgent {
    delay: Duration,
}

#[async_trait]
impl AgentSend for AnsweringAgent {
    async fn send(
        &self,
        _request: SendRequest,
        _logging: &mut LoggingState,
    ) -> Result<LiteLLMSendMessageResponse, PortFailure> {
        sleep(self.delay).await;
        Ok(
            serde_json::from_str(r#"{"jsonrpc":"2.0","id":"reply","result":{"kind":"message"}}"#)
                .unwrap(),
        )
    }

    fn enqueue_deferred(&self, _logging: &mut LoggingState) {}
}

fn send_request() -> Request<Body> {
    Request::post("/a2a/helper/message/send")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from(format!(
            r#"{{"jsonrpc":"2.0","id":"original","method":"message/send","params":{PARAMS}}}"#
        )))
        .unwrap()
}

#[rstest]
#[case::past_the_auth_deadline(31)]
#[case::past_the_intake_deadline(91)]
#[tokio::test(start_paused = true)]
async fn a_slow_send_keeps_the_agent_reply(#[case] seconds: u64) {
    let state = keyed_state();
    state.shared.agents.registry.register_agent(agent(AGENT));
    let mut built = route_state(&state).unwrap();
    built.send = Arc::new(AnsweringAgent {
        delay: Duration::from_secs(seconds),
    });
    let application = mounted_state(&state, built);
    let response = application.oneshot(send_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let answer: AgentJson = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["result"]["kind"], "message");
}

fn mounted_state<P>(state: &Arc<ServerState>, built: A2aRouteState<P>) -> Router
where
    P: A2aServices<Hooks = PerStreamHooks>,
{
    let settlements = Arc::new(Settlements::default());
    let budget = StreamBudget {
        logging: Arc::clone(&state.shared.proxy_logging),
        settlement: Arc::<Settlements>::clone(&settlements),
        releaser: settlements,
        tracker: state.shared.http.tracker.clone(),
    };
    let ports = (Arc::new(budget), Arc::clone(&built.generator.hooks));
    let mounted = a2a_routes::routes(built).route_layer(from_fn_with_state(ports, hold_for_stream));
    with_key_auth(mounted, state)
}

struct StalledAgents;

#[async_trait]
impl AgentFinder for StalledAgents {
    async fn agent(&self, _agent_id: &str) -> Option<AgentResponse> {
        pending().await
    }
}

#[rstest]
#[case::agent_lookup(false)]
#[case::backend_auth(true)]
#[tokio::test(start_paused = true)]
async fn a_stalled_setup_answers_408_at_the_intake_deadline(#[case] backend: bool) {
    let state = keyed_state();
    state.shared.agents.registry.register_agent(agent(AGENT));
    let mut built = route_state(&state).unwrap();
    let application = if backend {
        let stalled = setup::with_backend(built, setup::TestBackend::Stalled);
        mounted_state(&state, stalled)
    } else {
        built.agents = Arc::new(StalledAgents);
        mounted_state(&state, built)
    };
    let response = timeout(Duration::from_secs(91), application.oneshot(send_request()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn a_post_call_guardrail_runs_the_failure_hook_and_keeps_the_request_id() {
    let state = keyed_state();
    state.shared.agents.registry.register_agent(agent(AGENT));
    let mut built = route_state(&state).unwrap();
    built.send = Arc::new(AnsweringAgent {
        delay: Duration::ZERO,
    });
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_success(Err(ProxyHookError::GuardrailRaised {
        message: "blocked".to_owned(),
        guardrail_name: None,
        status: 400,
        blocked_content: true,
    }));
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let application = mounted_state(&state, built);
    let response = application.oneshot(send_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let answer: AgentJson = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["id"], "original");
    assert_eq!(answer["error"]["code"], -32_603_i64);
    assert_eq!(hooks.calls().successes, 1);
    assert_eq!(hooks.calls().failures, 1);
}

#[test]
fn stream_call_converts_the_open_request() {
    let open = StreamOpen {
        request_id: json(r#""req-2""#),
        params: serde_json::from_str(PARAMS).unwrap(),
        api_base: Some("http://agent.test/a2a".to_owned()),
        litellm_params: None,
        agent_id: Some("agent-1".to_owned()),
        metadata: Some(json(r#"{"tags":["a"]}"#)),
        proxy_server_request: None,
        agent_extra_headers: Some(vec![("X-Trace".to_owned(), "t-1".to_owned())]),
    };
    let call = stream_call(open).unwrap();
    assert_eq!(call.request.id, JsonRpcId::String("req-2".to_owned()));
    assert_eq!(call.api_base.as_deref(), Some("http://agent.test/a2a"));
    assert!(call.litellm_params.is_empty());
    assert_eq!(call.agent_id.as_deref(), Some("agent-1"));
    assert_eq!(
        serde_json::to_value(&call.metadata).unwrap(),
        json(r#"{"tags":["a"]}"#)
    );
    assert!(call.proxy_server_request.is_none());
    let headers = BTreeMap::from([("X-Trace".to_owned(), "t-1".to_owned())]);
    assert_eq!(call.agent_extra_headers, Some(headers));
}

#[rstest]
#[case::hooked(
    Ok(json(r#"{"result":"hooked"}"#)),
    r#"Ok(Object {"result": String("hooked")})"#
)]
#[case::refused(
    Err(ProxyHookError::Http { status: 403, detail: "denied".to_owned() }),
    r#"Err(Http { status: 403, detail: String("denied") })"#
)]
#[tokio::test]
async fn success_hook_answers_what_the_proxy_hooks_return(
    #[case] hooked: Result<AgentJson, ProxyHookError>,
    #[case] expected: &str,
) {
    let test = proxy_logging().unwrap();
    test.hooks.set_success(hooked);
    let hooks = A2aLogging {
        logging: Arc::clone(&test.logging),
    };
    let answer = hooks
        .post_call_success(&key(), &mut JsonMap::new(), json(r#"{"result":"agent"}"#))
        .await;
    assert_eq!(format!("{answer:?}"), expected);
    assert_eq!(test.hooks.calls().successes, 1);
}

#[tokio::test]
async fn failure_hook_hands_the_error_text_to_the_proxy_hooks_once() {
    let test = proxy_logging().unwrap();
    let hooks = A2aLogging {
        logging: Arc::clone(&test.logging),
    };
    hooks
        .post_call_failure(&key(), &mut JsonMap::new(), &SendCallError::MissingClient)
        .await;
    let handed = test.hooks.handed_failures();
    assert_eq!(handed.len(), 1);
    assert_eq!(
        handed[0].error,
        ProxyHookError::Other(MISSING_CLIENT.to_owned())
    );
}

#[tokio::test]
async fn send_logs_the_parked_reply_once_after_the_hook() {
    let state = keyed_state();
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let send = A2aSend {
        runtime: Arc::new(a2a_runtime(&state).unwrap()),
    };
    let mut logging = logging_state();
    logging.stream = Some(false);
    logging.call_type = "asend_message".to_owned();
    logging.deferred.defer_async_logging = true;
    let reply =
        serde_json::from_str(r#"{"jsonrpc":"2.0","id":"send-id","result":{"kind":"message"}}"#)
            .unwrap();
    send.runtime.park_reply(&mut logging, &reply);
    assert!(seen.logged().is_empty());
    let setup = Arc::new(Setup::default());
    {
        let _scope = Context::current_with_value(Arc::clone(&setup)).attach();
        send.enqueue_deferred(&mut logging);
        send.enqueue_deferred(&mut logging);
    }
    assert!(setup.deferred.initialized());
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "call-end");
    let Some(Json::Object(body)) = &logged[0].response else {
        panic!("the logger receives the agent response");
    };
    assert_eq!(body.get("id"), Some(&Json::Text("send-id".to_owned())));
}

#[tokio::test]
async fn stream_completion_logs_the_assembled_agent_result() {
    let state = keyed_state();
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let runtime = a2a_runtime(&state).unwrap();
    let mut logging = logging_state();
    logging.stream = Some(false);
    logging.call_type = "asend_message".to_owned();
    let result = serde_json::from_str::<Json>(
        r#"{"id":"stream-id","jsonrpc":"2.0","usage":{"total_tokens":7}}"#,
    )
    .unwrap();
    let call = StreamSuccessCall {
        result: result.clone(),
        start_time: logging.start_time,
        end_time: logging.start_time,
        cache_hit: None,
        prefer_async_handlers: true,
    };
    (&runtime).dispatch(&mut logging, call).await;
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "call-end");
    assert_eq!(logged[0].response.as_ref(), Some(&result));
}

#[tokio::test]
async fn send_without_an_agent_url_fails_by_name() {
    let state = state_for(&empty_config());
    let send = A2aSend {
        runtime: Arc::new(a2a_runtime(&state).unwrap()),
    };
    let request = SendRequest {
        request_id: json(r#""req-3""#),
        params: serde_json::from_str(PARAMS).unwrap(),
        model: "a2a_agent/helper".to_owned(),
        api_base: None,
        litellm_params: BTreeMap::new(),
        agent_id: "agent-1".to_owned(),
        metadata: json("{}"),
        proxy_server_request: None,
        agent_extra_headers: None,
    };
    let failed = send.send(request, &mut logging_state()).await.unwrap_err();
    assert_eq!(
        format!("{failed:?}"),
        format!("Failed {{ message: {MISSING_CLIENT:?} }}")
    );
}

#[tokio::test]
async fn upstream_stream_without_an_agent_url_yields_one_error() {
    let state = state_for(&empty_config());
    let upstream = route_state(&state).unwrap().upstream;
    let open = StreamOpen {
        request_id: json(r#""req-4""#),
        params: serde_json::from_str(PARAMS).unwrap(),
        api_base: None,
        litellm_params: None,
        agent_id: Some("agent-1".to_owned()),
        metadata: None,
        proxy_server_request: None,
        agent_extra_headers: None,
    };
    let events: Vec<_> = upstream.stream(open).collect().await;
    let [Err(StreamError::Agent(failed))] = events.as_slice() else {
        panic!("a stream without an agent url yields one agent error");
    };
    assert_eq!(failed.to_string(), MISSING_CLIENT);
}

#[rstest]
#[case::set("bedrock-token", true)]
#[case::empty("", false)]
#[tokio::test]
async fn agentcore_reads_the_bedrock_bearer_token_only_when_set(
    #[case] token: &str,
    #[case] configured: bool,
) {
    let timeout_setting = ("DEFAULT_A2A_AGENT_TIMEOUT".to_owned(), "3.5".to_owned());
    let environment = BTreeMap::from([
        ("AWS_BEARER_TOKEN_BEDROCK".to_owned(), token.to_owned()),
        ("OTHER_SECRET".to_owned(), "sensitive".to_owned()),
        timeout_setting.clone(),
    ]);
    let state = state_in(&empty_config(), environment);
    let runtime = a2a_runtime(&state).unwrap();
    assert_eq!(runtime.environment, BTreeMap::from([timeout_setting]));
    let bearer = runtime.providers.agentcore.configured_bearer;
    assert_eq!(
        bearer.map(|secret| secret.expose_secret().to_owned()),
        configured.then(|| token.to_owned())
    );
}

#[tokio::test(start_paused = true)]
async fn native_and_bridge_ports_use_the_mounted_sources() {
    let mut runtime = a2a_runtime(&keyed_state()).unwrap();
    assert!(runtime.environment.is_empty());
    runtime.source.uuid = || Uuid::from_u128(42);
    runtime.source.wall = || DateTime::<Utc>::MAX_UTC;
    let mut source = runtime.source;
    let trace = || (runtime.source.uuid)().to_string();
    let (native, bridge) = runtime.send_ports(&mut source, &trace);
    assert_eq!((native.trace_ids)(), Uuid::from_u128(42).to_string());
    assert_eq!(bridge.source.next_uuid(), Uuid::from_u128(42));
    assert_eq!(bridge.source.now(), DateTime::<Utc>::MAX_UTC);
    let start = (runtime.source.monotonic)();
    let elapsed = Duration::from_secs(3);
    advance(elapsed).await;
    assert_eq!((runtime.source.monotonic)().duration_since(start), elapsed);
}

#[rstest]
#[case::default(None, Duration::from_secs(600))]
#[case::configured(Some(1.5_f64), Duration::from_millis(1500))]
#[tokio::test]
async fn agentcore_uses_the_server_timeout_without_a_bearer(
    #[case] seconds: Option<f64>,
    #[case] expected: Duration,
) {
    let mut config = empty_config();
    config.litellm_settings.request_timeout = seconds;
    let runtime = a2a_runtime(&state_in(&config, BTreeMap::new())).unwrap();
    assert!(runtime.providers.agentcore.configured_bearer.is_none());
    assert_eq!(runtime.providers.agentcore.timeout, expected);
}

#[tokio::test]
async fn watsonx_cache_evicts_the_oldest_unused_token_after_1024_entries() {
    let runtime = a2a_runtime(&state_for(&empty_config())).unwrap();
    let cache = &runtime.providers.tokens;
    let expires = Duration::from_secs(60);
    (0_u16..1024_u16).for_each(|index| {
        cache.insert(index.to_string(), SecretString::from("token"), expires);
    });
    // Touch the first token so the next insertion should evict the second.
    assert!(cache.lookup("0", Duration::ZERO).is_some());
    cache.insert("extra".to_owned(), SecretString::from("token"), expires);
    assert!(cache.lookup("1", Duration::ZERO).is_none());
    assert!(cache.lookup("0", Duration::ZERO).is_some());
}

#[rstest]
#[case::default_blocks_private_hosts("", false)]
#[case::allowed_host("general_settings:\n  user_url_allowed_hosts: [127.0.0.1]\n", true)]
#[tokio::test]
async fn push_urls_follow_the_allowed_hosts(#[case] yaml: &str, #[case] allowed: bool) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    let built = route_state(&state_for(&config)).unwrap();
    let validated = built.push_urls.validate_url("https://127.0.0.1/hook").await;
    assert_eq!(validated.is_ok(), allowed);
}

#[rstest]
#[case::native(SendEntryError::Call(SendCallError::MissingClient), MISSING_CLIENT)]
#[case::bridge(
    SendEntryError::Bridge(BridgeError::Provider(A2aProviderError::Delivery)),
    "the A2A provider config failed"
)]
fn stream_failures_are_raised_with_their_text(#[case] error: EntryError, #[case] text: &str) {
    let failed = raised(error);
    assert_eq!(failed.to_string(), text);
    if matches!(failed, MessageError::Agent(_)) {
        assert_eq!(format!("{failed:?}"), "MessageError::Agent");
    }
}

#[test]
fn a_bridge_stream_error_keeps_the_provider_cause_until_framing() {
    let error = SendEntryError::Bridge(BridgeError::Provider(A2aProviderError::Delivery));
    let issue = raised(error);
    let MessageError::Bridge(bridge) = &issue else {
        panic!("a provider failure belongs to the bridge");
    };
    let cause = issue.source().unwrap();
    assert!(matches!(
        cause.downcast_ref::<BridgeError<A2aCompletionError, A2aProviderError>>(),
        Some(BridgeError::Provider(A2aProviderError::Delivery))
    ));
    assert_eq!(cause.to_string(), bridge.to_string());
    assert!(matches!(
        cause.source().unwrap().downcast_ref::<A2aProviderError>(),
        Some(A2aProviderError::Delivery)
    ));
}

#[test]
fn a_completion_failure_keeps_the_rejected_response_shape() {
    let failure = CompletionError::Completion(A2aCompletionError::Unexpected);
    let issue = raised(SendEntryError::Bridge(BridgeError::Completion(failure)));
    let bridge = issue.source().unwrap();
    assert!(matches!(
        bridge
            .source()
            .unwrap()
            .downcast_ref::<A2aCompletionError>(),
        Some(A2aCompletionError::Unexpected)
    ));
    assert_eq!(issue.to_string(), "the A2A completion call failed");
}

fn text(value: &str) -> StreamItem {
    StreamItem::Text(value.to_owned())
}

#[tokio::test]
async fn the_generator_skips_chunk_accumulation_without_callbacks_or_cost() {
    let built = route_state(&state_for(&empty_config())).unwrap();
    built.generator.hooks.prepare().await;
    assert!(!built.generator.hooks.needs_iterator_wrap());
    assert!(!built.generator.hooks.needs_per_chunk_hook());
    assert!(built.generator.cost.is_none());
}

#[tokio::test]
async fn per_stream_hooks_pass_items_through_without_callbacks() {
    let built = route_state(&state_for(&empty_config())).unwrap();
    let hooks = &built.generator.hooks;
    let items: ItemStream = stream::iter([Ok(text("one")), Ok(text("two"))]).boxed();
    let wrapped: Vec<_> = hooks
        .wrap_iterator(items, &key(), &JsonObject::new())
        .collect()
        .await;
    let [Ok(StreamItem::Text(first)), Ok(StreamItem::Text(second))] = wrapped.as_slice() else {
        panic!("the wrapper keeps both items");
    };
    assert_eq!((first.as_str(), second.as_str()), ("one", "two"));
    let hooked = hooks
        .chunk_hook(text("three"), &key(), &JsonObject::new(), Some(""))
        .await
        .unwrap();
    let StreamItem::Text(third) = hooked else {
        panic!("the chunk hook keeps the item");
    };
    assert_eq!(third, "three");
}

#[tokio::test]
async fn per_stream_hooks_hand_a_stream_failure_to_the_proxy_hooks() {
    let state = state_for(&empty_config());
    let recording = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&recording),
    );
    let built = route_state(&state).unwrap();
    let hooks = &built.generator.hooks;
    let failure = StreamFailure {
        message: "boom".to_owned(),
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code: None,
        code: None,
        body: None,
        kind: FailureKind::Other,
    };
    hooks
        .failure_hook(&key(), &failure, &JsonObject::new())
        .await
        .unwrap();
    let handed = recording.handed_failures();
    assert_eq!(handed.len(), 1);
    assert_eq!(handed[0].error, ProxyHookError::Other("boom".to_owned()));
}

#[tokio::test]
async fn per_stream_cleanup_releases_the_stash_of_the_call_its_request_data_names() {
    let state = state_for(&empty_config());
    let stashes = &state.shared.proxy_logging.dynamic_stashes;
    let _slot = stashes.claim(Some("call-7"));
    let built = route_state(&state).unwrap();
    built.generator.cleanup.finalize(CleanupOutcome {
        request: None,
        request_data: serde_json::from_str(r#"{"litellm_call_id":"call-7"}"#).unwrap(),
        key: key(),
        response: None,
        stream_completed: false,
        client_disconnected: true,
    });
    timeout(Duration::from_secs(5), async {
        while !stashes.is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

type Reconciliation = (
    ReservationHandle,
    Decimal,
    ReservationFinality,
    AdjustmentMode,
);

#[derive(Default)]
struct Settlements {
    released: AtomicUsize,
    reconciled: Mutex<Vec<Reconciliation>>,
}

#[async_trait]
impl ReservationReleaser for Settlements {
    type Reservation = ReservationHandle;
    type Error = SettlementError;

    async fn release(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        self.released.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl ReservationSettlement for Settlements {
    async fn reconcile(
        &self,
        reservation: &ReservationHandle,
        actual_cost: Decimal,
        finality: ReservationFinality,
        mode: AdjustmentMode,
    ) -> Result<(), SettlementError> {
        self.reconciled
            .lock()
            .unwrap()
            .push((reservation.clone(), actual_cost, finality, mode));
        Ok(())
    }

    async fn release(&self, _: &ReservationHandle) -> Result<(), SettlementError> {
        panic!("cancel must charge the input")
    }

    async fn invalidate(&self, _: &ReservationHandle) -> Result<(), SettlementError> {
        panic!("cancel must reconcile the reservation")
    }
}

async fn stamp(request: Request<Body>, next: Next) -> Response {
    let extensions = request.extensions();
    let slot = extensions
        .get::<ReservationSlot<ReservationHandle>>()
        .unwrap();
    slot.set(extensions.get::<ReservationHandle>().unwrap().clone());
    next.run(request).await
}

async fn reserved_response(
    state: &Arc<ServerState>,
    settlements: &Arc<Settlements>,
    reservation: &ReservationHandle,
    listener: &TcpListener,
    params: &str,
) -> Response {
    let agent_url = format!("http://{}/agent", listener.local_addr().unwrap());
    let registered = format!(
        r#"{{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{{"name":"helper","url":"{agent_url}"}}}}"#
    );
    state
        .shared
        .agents
        .registry
        .register_agent(agent(&registered));
    let budget = StreamBudget {
        logging: Arc::clone(&state.shared.proxy_logging),
        settlement: Arc::<Settlements>::clone(settlements),
        releaser: Arc::<Settlements>::clone(settlements),
        tracker: state.shared.http.tracker.clone(),
    };
    let application = with_key_auth(routes_with_budget(state, budget), state)
        .layer(from_fn(stamp))
        .layer(BudgetReleaseLayer {
            releaser: Arc::clone(settlements),
            tasks: state.shared.http.tracker.clone(),
        });
    let request = Request::post("/a2a/helper")
        .extension(reservation.clone())
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from(format!(
            r#"{{"jsonrpc":"2.0","id":"req-5","method":"message/stream","params":{params}}}"#
        )))
        .unwrap();
    application.oneshot(request).await.unwrap()
}

#[tokio::test]
async fn an_unread_invalid_params_stream_leaves_the_reservation_to_the_edge() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = keyed_state();
    let settlements = Arc::new(Settlements::default());
    let reservation = ReservationHandle::new(Decimal::from(5_i64), Vec::new(), Decimal::ONE);
    let invalid = r#"{"message":5}"#;
    let response = reserved_response(&state, &settlements, &reservation, &listener, invalid).await;
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    drain_tasks(&state).await;
    assert_eq!(settlements.released.load(Ordering::SeqCst), 1);
    assert!(settlements.reconciled.lock().unwrap().is_empty());
}

#[rstest]
#[case::unpolled(false)]
#[case::waiting_for_agent(true)]
#[tokio::test]
async fn a_stream_dropped_before_its_first_event_releases_the_reservation_once(#[case] poll: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = keyed_state();
    let settlements = Arc::new(Settlements::default());
    let input = Decimal::new(213, 2);
    let reservation = ReservationHandle::new(Decimal::from(5_i64), Vec::new(), input);
    let response = reserved_response(&state, &settlements, &reservation, &listener, PARAMS).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    let _socket = if poll {
        let connected = select(Box::pin(listener.accept()), frames.next());
        let Either::Left((accepted, _pending)) =
            timeout(Duration::from_secs(5), connected).await.unwrap()
        else {
            panic!("the stream ended or emitted an event before the agent connected");
        };
        Some(accepted.unwrap())
    } else {
        None
    };
    assert_eq!(settlements.released.load(Ordering::SeqCst), 0);
    assert!(settlements.reconciled.lock().unwrap().is_empty());
    drop(frames);
    drain_tasks(&state).await;
    assert_eq!(settlements.released.load(Ordering::SeqCst), 0);
    let calls = settlements.reconciled.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let (settled, cost, finality, mode) = &calls[0];
    assert!(Arc::ptr_eq(&settled.0, &reservation.0));
    assert_eq!(*cost, input);
    assert_eq!(*finality, ReservationFinality::Finalize);
    assert_eq!(*mode, AdjustmentMode::Apply);
}
