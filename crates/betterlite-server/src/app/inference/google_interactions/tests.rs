#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tower::ServiceExt as _;

use crate::app::inference::google::mount;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::rewrites::CliOverrides;
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::shared::SharedCli;

const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const RESULT: &str =
    r#"{"id":"job-1","model":"provider","status":"completed","steps":[{"text":"answer"}]}"#;
const CALL_ID: &str = "call-9";
const EVENTS: &str =
    "data: {\"id\":\"one\"}\n\ndata: {\"event_type\":\"interaction.completed\",\"id\":\"two\"}\n\n";
const RESPONSES_JSON: &str = r#"{"id":"resp_1","object":"response","created_at":1,"status":"completed","model":"oracle-model","output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"bridged answer","annotations":[]}]}],"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}}"#;
const RESPONSES_EVENTS: &str = concat!(
    "event: response.output_text.delta\n",
    r#"data: {"type":"response.output_text.delta","sequence_number":1,"item_id":"msg_1","output_index":0,"content_index":0,"delta":"bridged delta"}"#,
    "\n\n",
    "event: response.completed\n",
    r#"data: {"type":"response.completed","sequence_number":2,"response":{"id":"resp_1","object":"response","created_at":1,"status":"completed","model":"oracle-model","output":[]}}"#,
    "\n\n"
);

// the interaction routes merged by google::mount behind the key check, over the recording hooks
struct Harness {
    router: Router,
    hooks: Arc<RecordingProxyHooks>,
    statuses: Arc<RecordingStatusWriter>,
}

fn upstream(status: &str, body: &str) -> Serving {
    serve(reply(status, &JSON, body), Duration::ZERO).unwrap()
}

// gemini-group's deployment sits on one mock and GEMINI_API_BASE on the other, so each request shows which client ran
fn harness(deployed: SocketAddr, direct: SocketAddr, retries: u8, routed: bool) -> Harness {
    let yaml = format!(
        "general_settings:
  master_key: sk-master
model_list:
  - model_name: gemini-group
    litellm_params:
      model: gemini/gemini-2.5-flash
      api_key: sk-deployment
      api_base: http://{deployed}
router_settings:
  num_retries: {retries}
"
    );
    let lookup = BTreeMap::from([
        ("GEMINI_API_KEY".to_owned(), "sk-direct".to_owned()),
        ("GEMINI_API_BASE".to_owned(), format!("http://{direct}")),
    ]);
    build(&yaml, lookup, (!routed).then_some("gemini-2.5-flash"))
}

// a CLI model stands in for the router, as LiteLLM's direct branch needs one
fn build(yaml: &str, lookup: BTreeMap<String, String>, user_model: Option<&str>) -> Harness {
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(yaml)
    .unwrap();
    let state = if let Some(model) = user_model {
        let executor = chat_executor(&config, &lookup, StdRng::seed_from_u64(5)).unwrap();
        let mut values = shared(
            Arc::clone(&executor.model_cost),
            executor.client.clone(),
            lookup,
        )
        .unwrap();
        values.cli = SharedCli {
            user_model: Some(model.to_owned()),
            cli_overrides: CliOverrides {
                temperature: None,
                request_timeout: None,
                max_tokens: None,
                api_base: None,
                headers: None,
            },
        };
        Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(values),
        ))
    } else {
        let state = state_for(&config);
        assert!(install_router(&state, false));
        state
    };
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let statuses = Arc::new(RecordingStatusWriter::default());
    install_request_status_writer(
        &state.shared.proxy_logging,
        Arc::<RecordingStatusWriter>::clone(&statuses),
    );
    let calls = router_calls(&state).unwrap();
    Harness {
        router: with_key_auth(mount(Router::new(), &state, &calls), &state),
        hooks,
        statuses,
    }
}

async fn send(harness: &Harness, method: Method, path: &str, body: &str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .header("x-litellm-call-id", CALL_ID)
        .body(Body::from(body.to_owned()))
        .unwrap();
    harness.router.clone().oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn sent_with(head: &str, key: &str) {
    let lowered = head.to_ascii_lowercase();
    let wanted = format!("x-goog-api-key: {key}");
    assert!(lowered.contains(&wanted), "{head}");
}

#[tokio::test]
async fn a_model_group_create_runs_on_the_picked_deployment() {
    let deployed = upstream("200 OK", RESULT);
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    let body = r#"{"model":"gemini-group","input":"hello"}"#;
    let response = send(&harness, Method::POST, "/v1beta/interactions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-call-id"], CALL_ID);
    let answered = text(response).await;
    assert!(answered.contains("answer"), "{answered}");
    let sent = deployed.finish().unwrap();
    assert_eq!(sent.line, "POST /v1beta/interactions HTTP/1.1");
    sent_with(&sent.head, "sk-deployment");
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    let calls = harness.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::AcreateInteraction)]
    );
    assert_eq!(
        harness.statuses.statuses(),
        vec![(CALL_ID.to_owned(), RequestStatus::Success)]
    );
}

#[rstest]
#[case::agent_only(r#"{"agent":"research","input":"hello"}"#)]
#[case::model_is_the_agent(r#"{"model":"research","agent":"research","input":"hello"}"#)]
#[tokio::test]
async fn an_agent_create_runs_on_the_environment_client(#[case] body: &str) {
    let deployed = upstream("200 OK", RESULT);
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    let response = send(&harness, Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = direct.finish().unwrap();
    assert_eq!(sent.line, "POST /v1beta/interactions HTTP/1.1");
    sent_with(&sent.head, "sk-direct");
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data["agent"], "research");
    assert!(data.get("model").is_none(), "{data}");
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::get(
    Method::GET,
    "/v1beta/interactions/job-1",
    "aget_interaction",
    "GET /v1beta/interactions/job-1 HTTP/1.1"
)]
#[case::delete(
    Method::DELETE,
    "/interactions/job-1",
    "adelete_interaction",
    "DELETE /v1beta/interactions/job-1 HTTP/1.1"
)]
#[case::cancel(
    Method::POST,
    "/interactions/job-1/cancel",
    "acancel_interaction",
    "POST /v1beta/interactions/job-1:cancel HTTP/1.1"
)]
#[tokio::test]
async fn an_item_call_runs_on_the_environment_client(
    #[case] method: Method,
    #[case] path: &str,
    #[case] route: &'static str,
    #[case] line: &str,
) {
    let deployed = upstream("200 OK", RESULT);
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    let response = send(&harness, method, path, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = direct.finish().unwrap();
    assert_eq!(sent.line, line);
    sent_with(&sent.head, "sk-direct");
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(
        harness.hooks.calls().during,
        vec![HookCallType::Unlisted(route)]
    );
    assert_eq!(
        harness.statuses.statuses(),
        vec![(CALL_ID.to_owned(), RequestStatus::Success)]
    );
}

#[tokio::test]
async fn an_unknown_model_is_a_router_error_and_reaches_no_mock() {
    let deployed = upstream("200 OK", RESULT);
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    let body = r#"{"model":"nope","input":"hello"}"#;
    let response = send(&harness, Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let answered = text(response).await;
    assert!(
        answered.contains("Invalid model name passed in model=nope"),
        "{answered}"
    );
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert!(harness.statuses.statuses().is_empty());
}

#[tokio::test]
async fn a_failed_attempt_retries_and_the_answer_counts_it() {
    let failing = reply(
        "500 Internal Server Error",
        &JSON,
        r#"{"error":{"message":"boom","status":"INTERNAL"}}"#,
    );
    let deployed = serve_each(vec![failing, reply("200 OK", &JSON, RESULT)]).unwrap();
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 1, true);
    let body = r#"{"model":"gemini-group","input":"hello"}"#;
    let response = send(&harness, Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-attempted-retries"], "1");
    assert_eq!(deployed.finish().unwrap().len(), 2);
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_streamed_create_answers_the_events_then_done() {
    let stream_type = [("content-type", "text/event-stream")];
    let direct = serve(reply("200 OK", &stream_type, EVENTS), Duration::ZERO).unwrap();
    let deployed = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    let body = r#"{"agent":"research","input":"hello","stream":true}"#;
    let response = send(&harness, Method::POST, "/v1beta/interactions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mime = response.headers()[CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(mime.starts_with("text/event-stream"), "{mime}");
    let events = text(response).await;
    assert!(
        events.find("one").unwrap() < events.find("two").unwrap(),
        "{events}"
    );
    assert!(!events.contains("_hidden_params"), "{events}");
    assert!(events.ends_with("data: [DONE]\n\n"), "{events}");
    let sent = direct.finish().unwrap();
    assert_eq!(sent.line, "POST /v1beta/interactions?alt=sse HTTP/1.1");
}

#[tokio::test]
async fn a_failing_during_hook_leaves_both_mocks_without_a_request() {
    let deployed = upstream("200 OK", RESULT);
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    harness.hooks.set_during(Err(ProxyHookError::Http {
        status: 400,
        detail: "blocked by moderation".to_owned(),
    }));
    let body = r#"{"model":"gemini-group","input":"hello"}"#;
    let response = send(&harness, Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.headers()["x-litellm-call-id"], CALL_ID);
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(harness.hooks.calls().failures, 1);
    assert!(harness.statuses.statuses().is_empty());
}

#[tokio::test]
async fn without_a_router_the_create_runs_the_sdk_call_directly() {
    let deployed = upstream("200 OK", RESULT);
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, false);
    let body = r#"{"model":"gemini-2.5-flash","input":"hello"}"#;
    let response = send(&harness, Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = direct.finish().unwrap();
    sent_with(&sent.head, "sk-direct");
    assert!(matches!(deployed.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::negative_timeout(r#"{"agent":"research","input":"hello","timeout":-1}"#, "timeout")]
#[case::bad_stream(r#"{"agent":"research","input":"hello","stream":"yes"}"#, "stream")]
#[tokio::test]
async fn an_invalid_argument_is_the_callers_400_naming_the_field(
    #[case] body: &str,
    #[case] field: &str,
) {
    let deployed = upstream("200 OK", RESULT);
    let direct = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    let response = send(&harness, Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let answered = text(response).await;
    assert!(answered.contains(field), "{answered}");
    assert!(matches!(direct.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_provider_quota_failure_keeps_its_class_and_status() {
    let direct = upstream("429 Too Many Requests", "429 Quota exceeded");
    let deployed = upstream("200 OK", RESULT);
    let harness = harness(deployed.address, direct.address, 0, true);
    let body = r#"{"agent":"research","input":"hello"}"#;
    let response = send(&harness, Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["x-litellm-call-id"], CALL_ID);
    let answered = text(response).await;
    assert!(!answered.contains("Quota exceeded"), "{answered}");
    direct.finish().unwrap();
}

// a model group on an openai deployment has no native interactions, so the create goes through the /v1/responses provider to the mock
fn bridged(responses: SocketAddr) -> Harness {
    let yaml = format!(
        "general_settings:
  master_key: sk-master
model_list:
  - model_name: oracle-chat
    litellm_params:
      model: openai/oracle-model
      api_key: sk-bridge
      api_base: http://{responses}/v1
router_settings:
  num_retries: 0
"
    );
    build(&yaml, BTreeMap::new(), None)
}

const BRIDGED: &str = r#"{"model":"oracle-chat","input":"hello"}"#;

#[tokio::test]
async fn bridge_answers_a_complete_interaction_from_the_responses_call() {
    let responses = upstream("200 OK", RESPONSES_JSON);
    let harness = bridged(responses.address);
    let response = send(&harness, Method::POST, "/interactions", BRIDGED).await;
    let status = response.status();
    let answered = text(response).await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert!(answered.contains("bridged answer"), "{answered}");
    let sent = responses.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/responses HTTP/1.1");
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer sk-bridge"), "{head}");
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data["model"], "oracle-model");
}

#[tokio::test]
async fn bridge_streams_interaction_events_from_the_responses_events() {
    let stream_type = [("content-type", "text/event-stream")];
    let events = reply("200 OK", &stream_type, RESPONSES_EVENTS);
    let responses = serve(events, Duration::ZERO).unwrap();
    let harness = bridged(responses.address);
    let body = r#"{"model":"oracle-chat","input":"hello","stream":true}"#;
    let response = send(&harness, Method::POST, "/interactions", body).await;
    let status = response.status();
    let mime = response.headers()[CONTENT_TYPE]
        .to_str()
        .unwrap()
        .to_owned();
    let answered = text(response).await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert!(mime.starts_with("text/event-stream"), "{mime}");
    assert!(answered.contains("bridged delta"), "{answered}");
    assert!(answered.contains("interaction.completed"), "{answered}");
    assert!(answered.ends_with("data: [DONE]\n\n"), "{answered}");
    let sent = responses.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/responses HTTP/1.1");
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data["stream"], true);
}

#[rstest]
#[case::failed_response(
    r#"{"type":"response.failed","sequence_number":1,"response":{"id":"resp_1","object":"response","created_at":1,"status":"failed","model":"oracle-model","output":[],"error":{"code":"server_error","message":"upstream broke"}}}"#,
    "500"
)]
#[case::error_event(
    r#"{"type":"error","sequence_number":1,"code":"server_error","message":"upstream broke"}"#,
    "500"
)]
#[case::rate_limited_response(
    r#"{"type":"response.failed","sequence_number":1,"response":{"id":"resp_1","object":"response","created_at":1,"status":"failed","model":"oracle-model","output":[],"error":{"code":"rate_limit_exceeded","message":"slow down"}}}"#,
    "429"
)]
#[tokio::test]
async fn bridge_failure_event_never_ends_as_a_completed_interaction(
    #[case] failure: &str,
    #[case] code: &str,
) {
    let created = r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_1","object":"response","created_at":1,"status":"in_progress","model":"oracle-model","output":[]}}"#;
    let events = format!("data: {created}\n\ndata: {failure}\n\n");
    let stream_type = [("content-type", "text/event-stream")];
    let responses = serve(reply("200 OK", &stream_type, &events), Duration::ZERO).unwrap();
    let harness = bridged(responses.address);
    let body = r#"{"model":"oracle-chat","input":"hello","stream":true}"#;
    let response = send(&harness, Method::POST, "/interactions", body).await;
    let answered = text(response).await;
    assert!(!answered.contains("interaction.completed"), "{answered}");
    let frames: Vec<JsonValue> = answered
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    assert!(frames.len() >= 2, "{answered}");
    assert!(frames[0]["error"].is_null(), "{answered}");
    let ended = &frames[frames.len() - 1];
    assert!(ended["error"].is_object(), "{answered}");
    assert!(
        ended["error"]["code"].to_string().contains(code),
        "{answered}"
    );
    responses.finish().unwrap();
}

#[tokio::test]
async fn bridge_failure_from_the_responses_upstream_keeps_its_status() {
    let responses = upstream(
        "429 Too Many Requests",
        r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#,
    );
    let harness = bridged(responses.address);
    let response = send(&harness, Method::POST, "/interactions", BRIDGED).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    responses.finish().unwrap();
}
