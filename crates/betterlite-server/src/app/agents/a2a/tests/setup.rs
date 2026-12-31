use std::convert::Infallible;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::routing::post;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::agents::json::AgentJson;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{
    AgentParams, AppAuth, HopAuth,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::HeaderPairs;
use betterlite_proxy::agent_endpoints::a2a_forwarding::validate_push_url;
use betterlite_server_management::pre_call::failure::PreCallError;
use betterlite_server_management::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use betterlite_server_mcp::agent_endpoints::a2a_routes::prepare::prepare;
use betterlite_server_mcp::agent_endpoints::a2a_routes::request::{RpcCall, read_call};
use betterlite_server_mcp::agent_endpoints::a2a_routes::{A2aRouteState, A2aServices, Invocation};
use futures_util::FutureExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Notify;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{
    AGENT, AnsweringAgent, MASTER_KEY, PARAMS, agent, empty_config, key, keyed_state,
    mounted_state, route_state, send_request, state_for,
};
use crate::app::agents::a2a::reservation::{StreamBudget, hold_for_stream};
use crate::app::agents::a2a::setup::{Backend, Setup, SetupDeadline};
use crate::app::agents::a2a::state::ServerA2a;
use crate::app::inference::chat_stream::tests::logging_state;
use crate::app::pass_through::{IntakeDone, within_intake};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::V3LimiterCallbacks;
use crate::proxy_logging::adapters::limiter::stashes::RequestStashes;
use crate::proxy_logging::adapters::limiter::testing_fakes::FakeCache;
use crate::proxy_logging::adapters::limiter::testing_support::fake_limiter;
use crate::proxy_logging::state::ProxyLogging;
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

pub(super) struct StalledAuth;

impl AppAuth for StalledAuth {
    type Failure = Infallible;

    async fn resolve(&self, params: &AgentParams) -> Result<Option<HeaderPairs>, Infallible> {
        assert!(params.contains_key("databricks_oauth"));
        pending().await
    }
}

impl HopAuth for StalledAuth {
    type Failure = Infallible;

    async fn resolve(
        &self,
        params: &AgentParams,
        _provider: Option<&str>,
    ) -> Result<Option<HeaderPairs>, Infallible> {
        assert!(!params.contains_key("databricks_oauth"));
        pending().await
    }
}

impl A2aServices for StalledAuth {
    type App = Backend<Self>;
    type Hop = Backend<Self>;
    type Upstream = <ServerA2a as A2aServices>::Upstream;
    type Hooks = <ServerA2a as A2aServices>::Hooks;
}

pub(super) fn stall_auth(built: A2aRouteState<ServerA2a>) -> A2aRouteState<StalledAuth> {
    A2aRouteState {
        agents: built.agents,
        access: built.access,
        pre_call: built.pre_call,
        send: built.send,
        client: built.client,
        upstream: built.upstream,
        app_auth: Backend(StalledAuth),
        hop_auth: Backend(StalledAuth),
        custom_urls: built.custom_urls,
        success: built.success,
        failure: built.failure,
        generator: built.generator,
        push_urls: built.push_urls,
        version: built.version,
        keepalive_seconds: built.keepalive_seconds,
    }
}

#[tokio::test(start_paused = true)]
async fn a_stalled_databricks_secret_lookup_keeps_the_setup_deadline() {
    let state = keyed_state();
    let configured = r#"{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{"name":"helper","url":"http://agent.test/a2a"},"litellm_params":{"databricks_oauth":{"client_id":"os.environ/AGENT_CLIENT_ID"}}}"#;
    state
        .shared
        .agents
        .registry
        .register_agent(agent(configured));
    let built = route_state(&state).unwrap();
    let app = mounted_state(&state, stall_auth(built));
    let response = timeout(Duration::from_secs(91), app.oneshot(send_request()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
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
    fn install(state: &ServerState) -> Arc<Self> {
        let fake = fake_limiter();
        let factory = V3LimiterCallbacks {
            batch_store: fake.batch_store,
            window_size: 60,
        };
        let stashes = Arc::new(RequestStashes::default());
        let set = LimiterHookSet::assemble(&factory, fake.hook, stashes);
        let logging = Arc::clone(&state.shared.proxy_logging);
        logging.install_limiter(set).unwrap();
        let fields = r#"{"api_key":"key-1","max_parallel_requests":1}"#;
        let caller =
            UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap()))
                .unwrap();
        Arc::new(Self {
            logging,
            caller,
            cache: fake.cache,
            admitted: Notify::new(),
        })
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

#[async_trait]
impl PreCall<UserAPIKeyAuth> for SingleSlot {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        let mut data = input.data;
        self.admit("setup-1", &mut data).await.unwrap();
        let _slot = self.logging.dynamic_stashes.claim(Some("setup-1"));
        assert_eq!(self.cache.active_slots(), 1);
        let mut competing = data.clone();
        let rejected = self.admit("competing", &mut competing).await.unwrap_err();
        assert!(matches!(rejected, ProxyHookError::Proxy(error) if error.code == "429"));
        self.admitted.notify_one();
        Ok(PreCallOutput {
            data,
            logging: logging_state(),
        })
    }
}

fn registered_state(pricing: bool) -> Arc<ServerState> {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from(MASTER_KEY));
    config.sections.stream_usage_cost.enabled = pricing;
    let state = state_for(&config);
    state.shared.agents.registry.register_agent(agent(AGENT));
    state
}

fn limited_state(pricing: bool) -> (Arc<ServerState>, A2aRouteState<ServerA2a>, Arc<SingleSlot>) {
    let state = registered_state(pricing);
    let slot = SingleSlot::install(&state);
    let mut built = route_state(&state).unwrap();
    built.pre_call = Arc::new(SetupDeadline {
        step: Arc::<SingleSlot>::clone(&slot),
    });
    (state, built, slot)
}

#[rstest]
#[case::authentication(false)]
#[case::pricing(true)]
#[tokio::test(start_paused = true)]
async fn setup_timeout_releases_the_stash_and_allows_the_next_request(#[case] pricing: bool) {
    let (state, built, slot) = limited_state(pricing);
    let hooks = Arc::clone(&built.generator.hooks);
    let mut lookup = Box::pin(hooks.injection.get_or_init(pending));
    let (app, request) = if pricing {
        assert!(lookup.as_mut().now_or_never().is_none());
        (
            mounted_state(&state, built),
            invoke("message/stream", PARAMS),
        )
    } else {
        (mounted_state(&state, stall_auth(built)), send_request())
    };
    let response = timeout(Duration::from_secs(91), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    drop(lookup);
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    check_released(&state, &slot).await;
}

async fn check_released(state: &ServerState, slot: &SingleSlot) {
    slot.admitted.notified().now_or_never().unwrap();
    drain_tasks(state).await;
    assert!(slot.logging.limiter.get().unwrap().stashes.is_empty());
    assert!(slot.logging.dynamic_stashes.is_empty());
    assert_eq!(slot.cache.active_slots(), 0);
    let mut next = serde_json::from_str(r#"{"model":"a2a_agent/helper"}"#).unwrap();
    slot.admit("setup-2", &mut next).await.unwrap();
    assert_eq!(slot.cache.active_slots(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_timeout_waiting_for_push_validation_releases_the_slot() {
    let (state, built, slot) = limited_state(false);
    let budget = StreamBudget {
        settlement: state.shared.budget.settlement(),
        releaser: state.shared.budget.releaser(),
        tracker: state.shared.http.tracker.clone(),
    };
    let streams = (Arc::new(budget), Arc::clone(&built.generator.hooks));
    let done = Arc::new(Notify::new());
    let mark = Arc::clone(&done);
    let routes = Arc::new(built);
    let handler = move || async move {
        let (mut call, rpc) = push_call("tasks/pushNotificationConfig/set", BOTH, &mark).await;
        let Ok(_prepared) = Box::pin(prepare(&routes, &mut call, &rpc)).await else {
            panic!("agent preparation failed");
        };
        // Model a pending DNS lookup after successful backend authentication.
        pending::<StatusCode>().await
    };
    let app = Router::new()
        .route("/a2a/helper", post(handler))
        .route_layer(from_fn_with_state(streams, hold_for_stream));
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
    let (state, built, slot) = limited_state(false);
    let app = mounted_state(&state, built);
    let response = app.oneshot(invoke("message/stream", PARAMS)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drain_tasks(&state).await;
    let limiter = slot.logging.limiter.get().unwrap();
    assert!(limiter.stashes.slot(Some("setup-1")).get().is_some());
    assert_eq!(slot.cache.active_slots(), 1);
    drop(response);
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
    let context = Context::current_with_value(Setup::default());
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
