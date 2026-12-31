use std::convert::Infallible;
use std::future::pending;
use std::io;
use std::net::SocketAddr;
use std::str;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::tls::Verification;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, AppAuth, HopAuth,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::error::{BackendAuthError, ForwardingError};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_proxy::agent_endpoints::a2a_forwarding::validate_push_url;
use betterlite_redis::request_batch::lock;
use betterlite_server_management::pre_call::failure::{PreCallError, PreCallFailure};
use betterlite_server_management::pre_call::route_type::RouteType;
use betterlite_server_management::pre_call::step_port::PreCallInput;
use betterlite_server_mcp::agent_endpoints::a2a_routes::error::{Halt, InvokeError};
use betterlite_server_mcp::agent_endpoints::a2a_routes::forward::forward_task;
use betterlite_server_mcp::agent_endpoints::a2a_routes::prepare::prepare;
use betterlite_server_mcp::agent_endpoints::a2a_routes::request::{RpcCall, read_call};
use betterlite_server_mcp::agent_endpoints::a2a_routes::{A2aRouteState, A2aServices, Invocation};
use futures_util::FutureExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{
    AGENT, AnsweringAgent, MASTER_KEY, PARAMS, agent, empty_config, key, keyed_state,
    mounted_state, route_state, send_request, state_for,
};
use crate::app::agents::a2a::reservation::{StreamBudget, hold_for_stream};
use crate::app::agents::a2a::setup::{Backend, Setup};
use crate::app::agents::a2a::state::ServerA2a;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::app::pass_through::{IntakeDone, within_intake};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, PreCallReturn, ProxyCallback,
};
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_fakes::FakeCache;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::hooks_service::install_hooks;
use crate::proxy_logging::state::{CallbackEntry, ProxyLogging};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

fn invoke(method: &str, params: &str) -> Request<Body> {
    Request::post("/a2a/helper")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::from(format!(
            r#"{{"jsonrpc":"2.0","id":"setup","method":"{method}","params":{params}}}"#
        )))
        .unwrap()
}

fn card_request() -> Request<Body> {
    Request::get("/a2a/helper/.well-known/agent-card.json")
        .header("authorization", format!("Bearer {MASTER_KEY}"))
        .body(Body::empty())
        .unwrap()
}

#[derive(Clone, Copy)]
pub(super) enum TestBackend {
    Ready,
    Stalled,
    Rejected,
}

impl TestBackend {
    async fn headers(&self, source: &str) -> io::Result<HeaderPairs> {
        match self {
            Self::Ready => Ok(vec![("X-Backend".to_owned(), source.to_owned())]),
            Self::Stalled => pending().await,
            Self::Rejected => Err(io::Error::other("private backend credentials")),
        }
    }
}

impl AppAuth for TestBackend {
    type Failure = io::Error;

    async fn resolve(&self, params: &AgentParams) -> io::Result<Option<HeaderPairs>> {
        assert!(params.contains_key("databricks_oauth"));
        self.headers("app").await.map(Some)
    }
}

impl HopAuth for TestBackend {
    type Failure = io::Error;

    async fn resolve(
        &self,
        params: &AgentParams,
        provider: Option<&str>,
    ) -> io::Result<Option<HeaderPairs>> {
        assert!(!params.contains_key("databricks_oauth"));
        let configured = params
            .get("custom_llm_provider")
            .and_then(AgentJson::as_str);
        assert_eq!(provider, configured);
        self.headers("hop").await.map(Some)
    }
}

impl A2aServices for TestBackend {
    type App = Backend<Self>;
    type Hop = Backend<Self>;
    type Upstream = <ServerA2a as A2aServices>::Upstream;
    type Hooks = <ServerA2a as A2aServices>::Hooks;
}

pub(super) fn with_backend(
    built: A2aRouteState<ServerA2a>,
    resolver: TestBackend,
) -> A2aRouteState<TestBackend> {
    A2aRouteState {
        agents: built.agents,
        access: built.access,
        pre_call: built.pre_call,
        send: built.send,
        client: built.client,
        upstream: built.upstream,
        app_auth: Backend(resolver),
        hop_auth: Backend(resolver),
        custom_urls: built.custom_urls,
        success: built.success,
        failure: built.failure,
        generator: built.generator,
        push_urls: built.push_urls,
        version: built.version,
        keepalive_seconds: built.keepalive_seconds,
    }
}

struct StalledDns;

#[async_trait]
impl Resolve for StalledDns {
    async fn resolve(&self, _host: &str, _port: u16) -> io::Result<Vec<SocketAddr>> {
        pending().await
    }
}

const DATABRICKS: &str = r#"{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{"name":"helper","url":"http://agent.test/a2a"},"litellm_params":{"databricks_oauth":{"client_id":"os.environ/AGENT_CLIENT_ID"}}}"#;

#[tokio::test(start_paused = true)]
async fn a_stalled_databricks_secret_lookup_keeps_the_setup_deadline() {
    let state = keyed_state();
    state
        .shared
        .agents
        .registry
        .register_agent(agent(DATABRICKS));
    let built = with_backend(route_state(&state).unwrap(), TestBackend::Stalled);
    let app = mounted_state(&state, built);
    let response = timeout(Duration::from_secs(91), app.oneshot(send_request()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}

#[rstest]
#[case::app(DATABRICKS, "app")]
#[case::hop(AGENT, "hop")]
#[tokio::test]
async fn backend_headers_are_forwarded_once_per_call(
    #[case] registered: &str,
    #[case] value: &str,
) {
    let state = keyed_state();
    state
        .shared
        .agents
        .registry
        .register_agent(agent(registered));
    let built = with_backend(route_state(&state).unwrap(), TestBackend::Ready);
    let done = Arc::new(Notify::new());
    let (mut call, rpc) = push_call("tasks/get", "{}", &done).await;
    let context = Context::current_with_value(Arc::new(Setup::default()));
    async {
        let Ok(prepared) = Box::pin(prepare(&built, &mut call, &rpc)).await else {
            panic!("agent preparation failed");
        };
        let expected = ("X-Backend".to_owned(), value.to_owned());
        let backend: Vec<_> = prepared
            .forwarding
            .unwrap()
            .into_iter()
            .filter(|(name, _)| name == "X-Backend")
            .collect();
        assert_eq!(backend, vec![expected]);
    }
    .with_context(context)
    .await;
}

#[rstest]
#[case::app(DATABRICKS, true)]
#[case::hop(AGENT, false)]
#[tokio::test]
async fn backend_auth_keeps_the_typed_resolver_error(#[case] registered: &str, #[case] app: bool) {
    let state = keyed_state();
    state
        .shared
        .agents
        .registry
        .register_agent(agent(registered));
    let built = with_backend(route_state(&state).unwrap(), TestBackend::Rejected);
    let done = Arc::new(Notify::new());
    let (mut call, rpc) = push_call("tasks/get", "{}", &done).await;
    let context = Context::current_with_value(Arc::new(Setup::default()));
    let result = Box::pin(prepare(&built, &mut call, &rpc))
        .with_context(context)
        .await;
    let Err(Halt::Failed(InvokeError::BackendAuth(error))) = result else {
        panic!("missing backend failure");
    };
    let cause = match error {
        BackendAuthError::Databricks { source } => {
            assert!(app);
            source
        }
        BackendAuthError::Hop { source } => {
            assert!(!app);
            source
        }
    };
    assert_eq!(cause.to_string(), "private backend credentials");
}

#[tokio::test]
async fn push_validation_keeps_the_forwarding_error() {
    let state = registered_state(false);
    let built = route_state(&state).unwrap();
    let done = Arc::new(Notify::new());
    let (mut call, rpc) = push_call(
        "tasks/pushNotificationConfig/set",
        r#"{"url":"http://127.0.0.1/hook"}"#,
        &done,
    )
    .await;
    let context = Context::current_with_value(Arc::new(Setup::default()));
    let Ok(prepared) = Box::pin(prepare(&built, &mut call, &rpc))
        .with_context(context)
        .await
    else {
        panic!("push validation must follow pre-call and backend auth");
    };
    let result = Box::pin(forward_task(&built, &mut call, rpc, &prepared)).await;
    assert!(matches!(
        result,
        Err(Halt::Failed(InvokeError::Forwarding(
            ForwardingError::PushUrlScheme
        )))
    ));
}

#[tokio::test]
async fn backend_failure_keeps_the_rpc_id_and_releases_admission() {
    let state = keyed_state();
    let configured = r#"{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{"name":"helper"},"litellm_params":{"custom_llm_provider":"agentcore"}}"#;
    state
        .shared
        .agents
        .registry
        .register_agent(agent(configured));
    let slot = SingleSlot::install(&state, PARALLEL_KEY).await;
    let built = with_backend(route_state(&state).unwrap(), TestBackend::Rejected);
    let app = mounted_state(&state, built);
    let response = app.oneshot(send_request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let answer: AgentJson = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(answer["id"], "original");
    assert_eq!(answer["error"]["code"], -32_603_i64);
    assert!(!answer.to_string().contains("private backend credentials"));
    check_released(&state, &slot).await;
}

#[rstest]
#[case::unmounted(Context::new())]
#[case::no_agent(Context::current_with_value(Arc::new(Setup::default())))]
#[tokio::test]
async fn missing_setup_rejects_the_call_before_admission(#[case] context: Context) {
    let (_state, built, slot) = limited_state(false).await;
    let (parts, _body) = send_request().into_parts();
    let caller = key();
    let input = PreCallInput {
        data: JsonMap::new(),
        request: &parts,
        key: &caller,
        route_type: RouteType::SendMessage,
        version: None,
        model: None,
        skip_guardrails: false,
    };
    let result = built.pre_call.pre_call(input).with_context(context).await;
    assert!(matches!(
        result,
        Err(PreCallError {
            failure: PreCallFailure::Proxy(_),
            ..
        })
    ));
    assert!(slot.admitted.notified().now_or_never().is_none());
    assert_slot_available(&slot).await;
}

#[rstest]
#[case::card(card_request(), StatusCode::OK)]
#[case::send(send_request(), StatusCode::OK)]
#[case::invalid(invoke("message/stream", r#"{"message":5}"#), StatusCode::OK)]
#[case::stream(invoke("message/stream", PARAMS), StatusCode::REQUEST_TIMEOUT)]
#[case::subscription(
    invoke("tasks/resubscribe", r#"{"id":"task"}"#),
    StatusCode::REQUEST_TIMEOUT
)]
#[case::v1_stream(invoke("SendStreamingMessage", PARAMS), StatusCode::REQUEST_TIMEOUT)]
#[case::v1_subscription(
    invoke("SubscribeToTask", r#"{"id":"task"}"#),
    StatusCode::REQUEST_TIMEOUT
)]
#[tokio::test(start_paused = true)]
async fn only_generator_streams_wait_for_stalled_pricing(
    #[case] request: Request<Body>,
    #[case] expected: StatusCode,
) {
    let state = registered_state(true);
    let mut built = route_state(&state).unwrap();
    built.send = Arc::new(AnsweringAgent {
        delay: Duration::ZERO,
    });
    // Model an in-flight pricing lookup without blocking any of the backend's reads.
    let hooks = Arc::clone(&built.generator.hooks);
    let mut pricing_lookup = Box::pin(hooks.injection.get_or_init(pending));
    assert!(pricing_lookup.as_mut().now_or_never().is_none());
    let application = mounted_state(&state, built);
    let response = timeout(Duration::from_secs(91), application.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    drop(pricing_lookup);
    assert_eq!(response.status(), expected);
}

struct SingleSlot {
    logging: Arc<ProxyLogging>,
    caller: UserAPIKeyAuth,
    cache: Arc<FakeCache>,
    admitted: Notify,
}

impl SingleSlot {
    async fn install(state: &Arc<ServerState>, fields: &str) -> Arc<Self> {
        let fake = fake_limiter();
        let factory = V3LimiterCallbacks {
            batch_store: fake.batch_store,
            window_size: 60,
        };
        let stashes = Arc::new(RequestStashes::default());
        let set = LimiterHookSet::assemble(&factory, fake.hook, stashes);
        let logging = Arc::clone(&state.shared.proxy_logging);
        logging.install_limiter(set).unwrap();
        let caller =
            UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap()))
                .unwrap();
        let slot = Arc::new(Self {
            logging,
            caller,
            cache: fake.cache,
            admitted: Notify::new(),
        });
        let callback = SlotHook(Arc::downgrade(&slot));
        slot.logging
            .callbacks
            .write()
            .unwrap()
            .push(CallbackEntry::Built(Arc::new(callback)));
        install_hooks(state).await.unwrap();
        slot
    }

    async fn admit(&self, id: &str, data: &mut JsonMap) -> Result<(), ProxyHookError> {
        data.insert(
            "litellm_call_id".to_owned(),
            AgentJson::String(id.to_owned()),
        );
        let limiter = self.logging.limiter.get().unwrap();
        let call_type = HookCallType::Known(CallType::AsendMessage);
        limiter
            .callbacks
            .proxy_hook
            .pre_call(&self.caller, data, call_type)
            .await?;
        Ok(())
    }
}

const PARALLEL_KEY: &str = r#"{"api_key":"key-1","max_parallel_requests":1}"#;
const TPM_KEY: &str = r#"{"api_key":"key-1","max_parallel_requests":1,"tpm_limit":1000000}"#;

// Exercise the real pre-call logging slot and both sides of V3 success accounting.
struct SlotHook(Weak<SingleSlot>);

#[async_trait]
impl ProxyCallback for SlotHook {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.request.pre_call = true;
        hooks.post_call.success = true;
        hooks
    }

    fn class_name(&self) -> &str {
        "SlotHook"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    async fn pre_call(
        &self,
        _key: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let slot = self.0.upgrade().unwrap();
        let id = data["litellm_call_id"].as_str().unwrap().to_owned();
        slot.admit(&id, data).await?;
        let _claimed = slot.logging.dynamic_stashes.claim(Some(&id));
        assert_eq!(slot.cache.active_slots(), 1);
        slot.admitted.notify_one();
        if id == "stall" {
            return pending().await;
        }
        Ok(PreCallReturn::Unchanged)
    }

    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        key: Option<&UserAPIKeyAuth>,
        response: AgentJson,
    ) -> Result<Option<AgentJson>, ProxyHookError> {
        let slot = self.0.upgrade().unwrap();
        let id = data.get("litellm_call_id").and_then(AgentJson::as_str);
        slot.logging.dynamic_stashes.finish_success(id, true);
        let limiter = slot.logging.limiter.get().unwrap();
        limiter
            .callbacks
            .proxy_hook
            .post_call_success(data, key, response)
            .await
    }
}

fn registered_state(pricing: bool) -> Arc<ServerState> {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER_KEY));
    config.sections.stream_usage_cost.enabled = pricing;
    config.sections.user_url_policy.user_url_allowed_hosts = vec!["127.0.0.1".to_owned()];
    let state = state_for(&config);
    state.shared.agents.registry.register_agent(agent(AGENT));
    state
}

async fn limited_state(
    pricing: bool,
) -> (Arc<ServerState>, A2aRouteState<ServerA2a>, Arc<SingleSlot>) {
    let state = registered_state(pricing);
    let slot = SingleSlot::install(&state, PARALLEL_KEY).await;
    let built = route_state(&state).unwrap();
    (state, built, slot)
}

#[rstest]
#[case::send(send_request())]
#[case::stream(invoke("message/stream", PARAMS))]
#[tokio::test(start_paused = true)]
async fn stalled_auth_releases_the_limiter_slot(#[case] request: Request<Body>) {
    let (state, built, slot) = limited_state(false).await;
    let app = mounted_state(&state, with_backend(built, TestBackend::Stalled));
    check_timeout(app, request, &state, &slot).await;
}

#[rstest]
#[case::stream(invoke("message/stream", PARAMS))]
#[case::subscribe(invoke("tasks/resubscribe", r#"{"id":"task"}"#))]
#[tokio::test(start_paused = true)]
async fn stalled_pricing_releases_the_limiter_slot(#[case] request: Request<Body>) {
    let (state, built, slot) = limited_state(true).await;
    let hooks = Arc::clone(&built.generator.hooks);
    let mut lookup = Box::pin(hooks.injection.get_or_init(pending));
    assert!(lookup.as_mut().now_or_never().is_none());
    let app = mounted_state(&state, built);
    check_timeout(app, request, &state, &slot).await;
    drop(lookup);
}

#[tokio::test(start_paused = true)]
async fn timeout_during_pre_call_frees_the_claimed_slot() {
    let (state, built, slot) = limited_state(false).await;
    let mut request = send_request();
    request
        .headers_mut()
        .insert("x-litellm-call-id", "stall".parse().unwrap());
    check_timeout(mounted_state(&state, built), request, &state, &slot).await;
}

async fn check_timeout(
    app: Router,
    request: Request<Body>,
    state: &ServerState,
    slot: &SingleSlot,
) {
    let response = timeout(Duration::from_secs(91), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    check_released(state, slot).await;
}

#[rstest]
#[case::params("[]")]
#[case::config(r#"{"pushNotificationConfig":5}"#)]
#[case::type_mismatch(r#"{"url":5}"#)]
#[case::scheme(r#"{"url":"http://127.0.0.1/hook"}"#)]
#[case::second_url(
    r#"{"url":"https://127.0.0.1/hook","pushNotificationConfig":{"url":"http://127.0.0.1/hook"}}"#
)]
#[tokio::test]
async fn rejected_push_validation_releases_the_slot(#[case] params: &str) {
    let (state, built, slot) = limited_state(false).await;
    let request = invoke("tasks/pushNotificationConfig/set", params);
    let response = mounted_state(&state, built).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    check_released(&state, &slot).await;
}

async fn check_released(state: &ServerState, slot: &SingleSlot) {
    slot.admitted.notified().now_or_never().unwrap();
    drain_tasks(state).await;
    assert_slot_available(slot).await;
}

async fn assert_slot_available(slot: &SingleSlot) {
    assert!(slot.logging.limiter.get().unwrap().stashes.is_empty());
    assert!(slot.logging.dynamic_stashes.is_empty());
    assert_eq!(slot.cache.active_slots(), 0);
    let mut next = serde_json::from_str(r#"{"model":"a2a_agent/helper"}"#).unwrap();
    slot.admit("setup-2", &mut next).await.unwrap();
    assert_eq!(slot.cache.active_slots(), 1);
}

#[tokio::test(start_paused = true)]
async fn setup_timeout_releases_the_stash_and_allows_the_next_request() {
    let (state, built, slot) = limited_state(false).await;
    let budget = StreamBudget {
        logging: Arc::clone(&state.shared.proxy_logging),
        settlement: state.shared.budget.settlement(),
        releaser: state.shared.budget.releaser(),
        tracker: state.shared.http.tracker.clone(),
    };
    let done = Arc::new(Notify::new());
    let mark = Arc::clone(&done);
    let hooks = Arc::clone(&built.generator.hooks);
    let routes = Arc::new(built);
    let handler = move || async move {
        let (mut call, rpc) = push_call("tasks/pushNotificationConfig/set", BOTH, &mark).await;
        let Ok(_prepared) = Box::pin(prepare(&routes, &mut call, &rpc)).await else {
            panic!("agent preparation failed");
        };
        let validator = UrlValidator::new(StalledDns, &[], &Verification::Enabled);
        validate_push_url(&validator, CALLBACK).await.unwrap();
        StatusCode::OK
    };
    let app = Router::new()
        .route("/a2a/helper", post(handler))
        .route_layer(from_fn_with_state(
            (Arc::new(budget), hooks),
            hold_for_stream,
        ));
    let serving = async {
        app.oneshot(invoke("tasks/pushNotificationConfig/set", BOTH))
            .await
            .unwrap()
    };
    let response = timeout(Duration::from_secs(91), within_intake(serving, &done))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    check_released(&state, &slot).await;
}

#[tokio::test]
async fn normal_stream_handoff_keeps_the_limiter_slot_for_the_generator() {
    let (state, built, slot) = limited_state(false).await;
    let app = mounted_state(&state, built);
    let mut request = invoke("message/stream", PARAMS);
    request
        .headers_mut()
        .insert("x-litellm-call-id", "setup-1".parse().unwrap());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    yield_now().await;
    let limiter = slot.logging.limiter.get().unwrap();
    assert!(limiter.stashes.slot(Some("setup-1")).get().is_some());
    assert_eq!(slot.cache.active_slots(), 1);
    drop(response);
    check_released(&state, &slot).await;
}

#[rstest]
#[case::invalid_stream(invoke("message/stream", r#"{"message":5}"#), StatusCode::OK)]
#[case::invalid_send(invoke("message/send", r#"{"message":5}"#), StatusCode::BAD_REQUEST)]
#[case::unknown_method(invoke("unknown", "{}"), StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn an_answer_without_provider_dispatch_releases_admission(
    #[case] request: Request<Body>,
    #[case] expected: StatusCode,
) {
    let (state, built, slot) = limited_state(false).await;
    let response = mounted_state(&state, built).oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    check_released(&state, &slot).await;
}

const V03: &str = r#"{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{"name":"helper","url":"http://agent.test/a2a","protocolVersion":"0.3"}}"#;
const CALLBACK: &str = "https://127.0.0.1/hook";
const BOTH: &str =
    r#"{"url":"https://127.0.0.1/hook","pushNotificationConfig":{"url":"https://127.0.0.1/hook"}}"#;

async fn push_call(method: &str, params: &str, done: &Arc<Notify>) -> (Invocation, RpcCall) {
    let (mut parts, body) = invoke(method, params).into_parts();
    parts.extensions.insert(IntakeDone(Arc::clone(done)));
    let mut call = Invocation {
        agent_id: "helper".to_owned(),
        key: key(),
        parts,
        data: JsonMap::new(),
        body_id: AgentJson::Null,
    };
    let bytes = to_bytes(body, 4096).await.unwrap();
    let Ok(rpc) = read_call::<Infallible>(&mut call, &bytes) else {
        panic!("valid JSON-RPC call");
    };
    (call, rpc)
}

#[rstest]
#[case::task(AGENT, "tasks/get", "{}", 0)]
#[case::flat(
    AGENT,
    "tasks/pushNotificationConfig/set",
    r#"{"url":"https://127.0.0.1/hook"}"#,
    1
)]
#[case::both(AGENT, "tasks/pushNotificationConfig/set", BOTH, 2)]
#[case::lowered(AGENT, "CreateTaskPushNotificationConfig", BOTH, 1)]
#[case::card_wins(V03, "CreateTaskPushNotificationConfig", BOTH, 2)]
#[case::empty(AGENT, "tasks/pushNotificationConfig/set", r#"{"url":""}"#, 0)]
#[tokio::test]
async fn setup_waits_for_each_push_url_before_forwarding(
    #[case] registered: &str,
    #[case] method: &str,
    #[case] params: &str,
    #[case] callbacks: usize,
) {
    let mut config = empty_config();
    config.sections.user_url_policy.user_url_allowed_hosts = vec!["127.0.0.1".to_owned()];
    let state = state_for(&config);
    state
        .shared
        .agents
        .registry
        .register_agent(agent(registered));
    let built = route_state(&state).unwrap();
    let done = Arc::new(Notify::new());
    let (mut call, rpc) = push_call(method, params, &done).await;
    let context = Context::current_with_value(Arc::new(Setup::default()));
    async {
        let Ok(_prepared) = Box::pin(prepare(&built, &mut call, &rpc)).await else {
            panic!("agent preparation failed");
        };
        let validate = async || {
            assert!(done.notified().now_or_never().is_none());
            validate_push_url(&built.push_urls, CALLBACK).await.unwrap();
        };
        if callbacks > 0 {
            validate().await;
        }
        if callbacks == 2 {
            validate().await;
        }
        done.notified().now_or_never().unwrap();
    }
    .with_context(context)
    .await;
}

#[tokio::test]
async fn parallel_limit_precedes_invalid_push_url_and_keeps_headers() {
    let (state, built, slot) = limited_state(false).await;
    let mut data = serde_json::from_str(r#"{"model":"a2a_agent/helper"}"#).unwrap();
    slot.admit("occupied", &mut data).await.unwrap();
    let rejection = slot.admit("competing", &mut data).await.unwrap_err();
    let ProxyHookError::Proxy(expected) = rejection else {
        panic!("missing rate limit response");
    };
    assert_eq!(expected.code, "429");
    let retry = expected.headers.get("retry-after").unwrap();
    let request = invoke(
        "tasks/pushNotificationConfig/set",
        r#"{"url":"http://127.0.0.1/hook"}"#,
    );
    let response = mounted_state(&state, built).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], retry.as_str());
    assert!(
        expected
            .headers
            .keys()
            .all(|name| response.headers().contains_key(name.as_str()))
    );
    assert_eq!(slot.cache.active_slots(), 1);
}

const TASK: &str = r#"{"jsonrpc":"2.0","id":"setup","result":{"id":"task","contextId":"ctx","kind":"task","status":{"state":"completed"}}}"#;
const UPDATE: &str = r#"{"jsonrpc":"2.0","id":"setup","result":{"kind":"status-update","taskId":"task","contextId":"ctx","status":{"state":"completed"},"final":true}}"#;

#[rstest]
#[case::resubscribe("tasks/resubscribe")]
#[case::forward("tasks/get")]
#[tokio::test]
async fn completed_calls_free_both_stashes_and_allow_another_request(#[case] method: &str) {
    let task = reply("200 OK", &[("content-type", "application/json")], TASK);
    let first = if method == "tasks/resubscribe" {
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            &format!("data: {UPDATE}\n\n"),
        )
    } else {
        task.clone()
    };
    let state = keyed_state();
    let tasks = &state.shared.http.tracker;
    let server = tasks
        .spawn_blocking(move || serve_each(vec![first, task]))
        .await
        .unwrap()
        .unwrap();
    let registration = V03.replace("agent.test", &server.address.to_string());
    state
        .shared
        .agents
        .registry
        .register_agent(agent(&registration));
    let slot = SingleSlot::install(&state, PARALLEL_KEY).await;
    let app = mounted_state(&state, route_state(&state).unwrap());
    consume_success(app.clone(), method, "first", &slot).await;
    consume_success(app, "tasks/get", "second", &slot).await;
    let requests = tasks
        .spawn_blocking(move || server.finish())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 2);
}

async fn consume_success(app: Router, method: &str, id: &str, slot: &SingleSlot) {
    let mut request = invoke(method, r#"{"id":"task"}"#);
    request
        .headers_mut()
        .insert("x-litellm-call-id", id.parse().unwrap());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body = str::from_utf8(&bytes).unwrap();
    assert!(body.contains("completed"), "{body}");
    slot.admitted.notified().now_or_never().unwrap();
    assert!(slot.logging.limiter.get().unwrap().stashes.is_empty());
    assert!(slot.logging.dynamic_stashes.is_empty());
    assert_eq!(slot.cache.active_slots(), 0);
}

// Reads the V3 stash as the success event arrives, then hands the event to V3's own success logger.
struct StashWitness {
    slot: Arc<SingleSlot>,
    reserved: Mutex<Option<i64>>,
}

#[async_trait]
impl CallbackLogger for StashWitness {
    fn callback_name(&self) -> &'static str {
        "stash_witness"
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let limiter = self.slot.logging.limiter.get().unwrap();
        let call_id = event.payload.litellm_call_id.as_deref();
        let reserved = limiter
            .stashes
            .slot(call_id)
            .get()
            .map(|stash| lock(&stash.state).reserved_tokens);
        *lock(&self.reserved) = reserved;
        limiter
            .callbacks
            .success
            .async_log_success_event(event)
            .await
    }
}

#[tokio::test]
async fn a_finished_message_stream_settles_after_its_success_log_reads_the_reservation() {
    let events = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        &format!("data: {UPDATE}\n\n"),
    );
    let state = keyed_state();
    let tasks = &state.shared.http.tracker;
    let server = tasks
        .spawn_blocking(move || serve_each(vec![events]))
        .await
        .unwrap()
        .unwrap();
    let registration = V03.replace("agent.test", &server.address.to_string());
    state
        .shared
        .agents
        .registry
        .register_agent(agent(&registration));
    let slot = SingleSlot::install(&state, TPM_KEY).await;
    let witness = Arc::new(StashWitness {
        slot: Arc::clone(&slot),
        reserved: Mutex::default(),
    });
    record_successes(&state, &witness);
    let app = mounted_state(&state, route_state(&state).unwrap());
    let mut request = invoke("message/stream", PARAMS);
    request
        .headers_mut()
        .insert("x-litellm-call-id", "stream-1".parse().unwrap());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let body = str::from_utf8(&bytes).unwrap();
    assert!(body.contains("completed"), "{body}");
    slot.admitted.notified().now_or_never().unwrap();
    drain_tasks(&state).await;
    let reserved = *lock(&witness.reserved);
    assert!(reserved.unwrap() > 0_i64);
    assert_slot_available(&slot).await;
    let requests = tasks
        .spawn_blocking(move || server.finish())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 1);
}
