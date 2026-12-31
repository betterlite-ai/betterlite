use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_core::agents::json::AgentJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::validate_push_url;
use betterlite_server_mcp::agent_endpoints::a2a_routes::Invocation;
use betterlite_server_mcp::agent_endpoints::a2a_routes::prepare::prepare;
use betterlite_server_mcp::agent_endpoints::a2a_routes::request::{RpcCall, read_call};
use futures_util::FutureExt as _;
use opentelemetry::{Context, context::FutureExt as _};
use rstest::rstest;
use tokio::sync::Notify;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{
    AGENT, AnsweringAgent, MASTER_KEY, PARAMS, agent, empty_config, key, keyed_state,
    mounted_state, route_state, send_request, state_for,
};
use crate::app::agents::a2a::setup::Setup;
use crate::app::agents::a2a_backend_auth::databricks::DatabricksAppAuth;
use crate::app::pass_through::IntakeDone;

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

#[tokio::test(start_paused = true)]
async fn a_stalled_databricks_secret_lookup_keeps_the_setup_deadline() {
    let state = keyed_state();
    let configured = r#"{"agent_id":"agent-1","agent_name":"helper","agent_card_params":{"name":"helper","url":"http://agent.test/a2a"},"litellm_params":{"databricks_oauth":{"client_id":"os.environ/AGENT_CLIENT_ID"}}}"#;
    state
        .shared
        .agents
        .registry
        .register_agent(agent(configured));
    let mut built = route_state(&state).unwrap();
    let isolated = keyed_state();
    built.app_auth.0 = DatabricksAppAuth::new(
        state.shared.http.clone(),
        isolated.shared.live_secrets.clone(),
    )
    .unwrap();
    let _held = isolated.shared.live_secrets.environment.lock().await;
    let app = mounted_state(&state, built);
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
    let state = keyed_state();
    state.shared.agents.registry.register_agent(agent(AGENT));
    let mut built = route_state(&state).unwrap();
    built.send = Arc::new(AnsweringAgent {
        delay: Duration::ZERO,
    });
    // Isolate pricing from the live environment used by backend auth.
    let mut config = empty_config();
    config.sections.stream_usage_cost.enabled = true;
    let pricing = state_for(&config);
    built.generator = route_state(&pricing).unwrap().generator;
    let _held = pricing.shared.live_secrets.environment.lock().await;
    let application = mounted_state(&state, built);
    let response = timeout(Duration::from_secs(91), application.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), expected);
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
