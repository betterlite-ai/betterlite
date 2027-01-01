use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use tower::ServiceExt as _;

use super::blocked_create_body_and_stream::{Block, services};
use super::create_stream_failure_and_security::header_output;
use super::{JSON_TYPE, RESPONSE, install, router_config};
use crate::api::responses_routes::blocked::FailureReporter;
use crate::api::responses_routes::handler::{CreateCaller, CreateState, create, execute};
use crate::app::inference::failure_logging::tests::CALL_ID;
use crate::app::inference::gateway_compaction::GatewayCompaction;
use crate::first_byte_sse::ProducedResponse;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::failure_ports::tests::{SeenFailures, record_failures};
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{executor_and_shared, router};
use crate::state::ServerState;

const UPSTREAM_ERROR: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

const CUT_STREAM: &str = "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"created_at\":1741476542,\"status\":\"in_progress\",\"model\":\"gpt-4o\",\"output\":[]}}\n\n";

const CREATE: &str = r#"{"model":"gpt-4o","input":"hello"}"#;

// what one failed or served create left behind: the answer, the recording proxy hooks and every failure the logger saw
struct Exchange {
    status: StatusCode,
    body: String,
    test: TestProxyLogging,
    seen: Arc<SeenFailures>,
}

// the server over a config, with recording proxy hooks in its slot and a recording failure logger in its registry
pub(super) fn recorded_state(
    config: &Config,
) -> (Arc<ServerState>, TestProxyLogging, Arc<SeenFailures>) {
    let test = proxy_logging().unwrap();
    let (executor, mut shared) = executor_and_shared(config, BTreeMap::new(), None);
    shared.proxy_logging = Arc::clone(&test.logging);
    let state = Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let seen = record_failures(&state);
    (state, test, seen)
}

// one create through the booted router against a canned upstream, read once the server drained its logging
async fn exchange(upstream_reply: (&str, &str, &str), request: &str) -> Exchange {
    let (upstream_status, content_type, upstream_body) = upstream_reply;
    let upstream = serve(
        reply(
            upstream_status,
            &[("content-type", content_type)],
            upstream_body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }.load(&format!(
        "model_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-test-master\nrouter_settings: {{num_retries: 0}}\n", upstream.address
    )).unwrap();
    let (state, test, seen) = recorded_state(&config);
    install(&state);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let response = app
        .oneshot(
            Request::post("/v1/responses")
                .header("authorization", "Bearer sk-test-master")
                .header("content-type", "application/json")
                .header("x-litellm-call-id", CALL_ID)
                .body(Body::from(request.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    drain_tasks(&state).await;
    upstream.finish().unwrap();
    Exchange {
        status,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
        test,
        seen,
    }
}

// the standalone create state over a recorded server, so a test can swap its pre-call step or its guardrail
fn standalone() -> (CreateState, TestProxyLogging) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let (server, test, _seen) = recorded_state(&config);
    let mut state = services(&config);
    state.server = server;
    (state, test)
}

async fn post_create(state: CreateState) -> Response {
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(state));
    app.oneshot(
        Request::post("/v1/responses")
            .header("content-type", "application/json")
            .body(Body::from(CREATE))
            .unwrap(),
    )
    .await
    .unwrap()
}

struct Rejecting;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Rejecting {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        Err(PreCallError {
            data: input.data,
            failure: PreCallFailure::Http {
                status: 429,
                detail: serde_json::from_str(r#""slow down""#).unwrap(),
            },
        })
    }
}

#[tokio::test]
async fn responses_failure_log_upstream_500_logs_once_and_runs_the_failure_hook_once() {
    let failed = exchange(
        (
            "500 Internal Server Error",
            "application/json",
            UPSTREAM_ERROR,
        ),
        CREATE,
    )
    .await;
    assert_eq!(
        failed.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        failed.body
    );
    assert_eq!(failed.seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    assert_eq!(failed.test.hooks.calls().failures, 1);
}

#[tokio::test]
async fn responses_failure_log_served_create_logs_no_failure() {
    let served = exchange(("200 OK", "application/json", RESPONSE), CREATE).await;
    assert_eq!(served.status, StatusCode::OK, "{}", served.body);
    assert!(served.seen.call_ids().is_empty());
    assert_eq!(served.test.hooks.calls().failures, 0);
}

// the iterator's _handle_failure runs on a stream that ends early and on an error after its terminal event, never on a clean end
#[rstest]
#[case::cut_after_its_first_event(CUT_STREAM.to_owned(), "ended before a terminal event", 1)]
#[case::broken_after_its_terminal_event(
    format!("data: {{\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{RESPONSE}}}\n\ndata: 42\n\n"),
    "response.completed",
    1
)]
#[case::ended_on_its_terminal_event(
    format!("data: {{\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{RESPONSE}}}\n\n"),
    "response.completed",
    0
)]
#[tokio::test]
async fn responses_failure_log_stream_logs_one_failure_unless_it_ends_on_its_terminal_event(
    #[case] stream: String,
    #[case] shown: &str,
    #[case] failures: usize,
) {
    let streamed = exchange(
        ("200 OK", "text/event-stream", &stream),
        r#"{"model":"gpt-4o","input":"hello","stream":true}"#,
    )
    .await;
    assert!(streamed.body.contains(shown), "{}", streamed.body);
    assert_eq!(
        streamed.seen.call_ids(),
        vec![Some(CALL_ID.to_owned()); failures]
    );
}

#[tokio::test]
async fn responses_failure_log_pre_call_rejection_runs_the_failure_hook_once() {
    let (mut state, test) = standalone();
    state.pre_call = Arc::new(Rejecting);
    let response = post_create(state).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(test.hooks.calls().failures, 1);
}

#[tokio::test]
async fn responses_failure_log_blocked_response_runs_the_failure_hook_once() {
    let (mut state, test) = standalone();
    state.guardrail = Some(Arc::new(Block));
    state.failure = Some(Arc::new(FailureReporter));
    let response = post_create(state).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(test.hooks.calls().failures, 1);
}

// a polling worker's create logs through the wrapper, and only the foreground handler runs _handle_llm_api_exception
#[rstest]
#[case::background(true, 0)]
#[case::foreground(false, 1)]
#[tokio::test]
async fn responses_failure_log_background_create_logs_once_and_runs_no_failure_hook(
    #[case] polled: bool,
    #[case] hook_calls: usize,
) {
    let upstream = serve(
        reply("500 Internal Server Error", &JSON_TYPE, UPSTREAM_ERROR),
        Duration::ZERO,
    )
    .unwrap();
    let config = router_config(upstream.address, None, "num_retries: 0");
    let (server, test, seen) = recorded_state(&config);
    install(&server);
    let mut state = services(&config);
    state.server = server;
    let mut prepared = header_output();
    prepared.data = serde_json::from_str(r#"{"model":"primary","input":"hi"}"#).unwrap();
    prepared.logging.litellm_call_id = CALL_ID.to_owned();
    let caller = CreateCaller {
        address: None,
        context: None,
        client_model: None,
        counter: None,
        headers: HeaderMap::new(),
        polled,
        compaction: GatewayCompaction::default(),
    };
    let ProducedResponse::Plain(response) = execute(&state, prepared, caller).await else {
        panic!("expected a rejection")
    };
    upstream.finish().unwrap();
    drain_tasks(&state.server).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    assert_eq!(test.hooks.calls().failures, hook_calls);
}
