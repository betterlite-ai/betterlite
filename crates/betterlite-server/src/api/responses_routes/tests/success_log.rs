use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::response_id_codecs::response::decode_response_id;
use betterlite_core::stream_log_assembly::LoggedStreamAssembler;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_models::decisions::Json;
use betterlite_vertex::gemini_response::logging::transform;
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use rstest::rstest;
use tokio::task::yield_now;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::RESPONSE;
use super::create_stream_failure_and_security::parse_events;
use crate::app::inference::stream_generator::native::tests::{
    GUARD, assert_guardrails, recording_stream,
};
use crate::app::inference::success_logging::tests::recording::{
    Logged, SeenSuccesses, record_successes,
};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::executor_and_shared;
use crate::routes::tests::router;
use crate::state::ServerState;

const CALL_ID: &str = "call-logged";

const CHAT_ANSWER: &str = r#"{"id":"chatcmpl-log","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

const CHAT_STREAM: &str = concat!(
    "data: {\"id\":\"chatcmpl-log\",\"object\":\"chat.completion.chunk\",\"created\":1741476542,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-log\",\"object\":\"chat.completion.chunk\",\"created\":1741476542,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3,\"total_tokens\":5}}\n\n",
    "data: [DONE]\n\n",
);

const UPSTREAM_ERROR: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

// the server's Shared assembles a Responses terminal event into the logged response; state_for's chat assembler leaves it a stream event
pub(super) fn assembling_state(config: &Config) -> Arc<ServerState> {
    let (executor, mut shared) = executor_and_shared(config, BTreeMap::new(), None);
    shared.stream_assembler = Arc::new(LoggedStreamAssembler {
        chat: ChatStreamAssembler,
        gemini: transform,
    });
    Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

fn serving(upstream_reply: (&str, &str, &str)) -> (Serving, Arc<ServerState>) {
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
    let state = assembling_state(&config);
    super::install(&state);
    (upstream, state)
}

async fn post(state: &Arc<ServerState>, request: &str) -> Response {
    let app = router(Arc::clone(state), Router::new(), Router::new());
    app.oneshot(
        Request::post("/v1/responses")
            .header("authorization", "Bearer sk-test-master")
            .header("content-type", "application/json")
            .header("x-litellm-call-id", CALL_ID)
            .extension(Arc::clone(&state.chat_calls().unwrap().counter))
            .body(Body::from(request.to_owned()))
            .unwrap(),
    )
    .await
    .unwrap()
}

// one create through the booted router against a canned upstream, and every success the logger saw once the server drained
async fn logged_exchange(
    upstream_reply: (&str, &str, &str),
    request: &str,
) -> (StatusCode, String, Vec<Logged>) {
    let (upstream, state) = serving(upstream_reply);
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let response = post(&state, request).await;
    let answered = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    drain_tasks(&state).await;
    upstream.finish().unwrap();
    (
        answered,
        String::from_utf8(bytes.to_vec()).unwrap(),
        seen.logged(),
    )
}

fn logged_response(logged: &[Logged]) -> &IndexMap<String, Json> {
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert_eq!(logged[0].call_id, CALL_ID);
    let Some(Json::Object(response)) = &logged[0].response else {
        panic!("the logged payload should hold the response: {logged:?}");
    };
    response
}

#[tokio::test]
async fn responses_success_log_full_create_reaches_the_logger_once_with_the_response_id() {
    let (status, body, logged) = logged_exchange(
        ("200 OK", "application/json", RESPONSE),
        r#"{"model":"gpt-4o","input":"hello"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let response = logged_response(&logged);
    let Some(Json::Text(id)) = response.get("id") else {
        panic!("the logged response should carry its id: {response:?}");
    };
    assert_eq!(
        decode_response_id(id).response_id.as_deref(),
        Some("resp_a")
    );
    assert_eq!(
        response.get("object"),
        Some(&Json::Text(String::from("response")))
    );
}

#[tokio::test]
async fn responses_success_log_streamed_create_reaches_the_logger_once_with_the_terminal_response()
{
    let stream = format!(
        "data: {{\"type\":\"response.created\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\ndata: {{\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{RESPONSE}}}\n\n"
    );
    let (status, body, logged) = logged_exchange(
        ("200 OK", "text/event-stream", &stream),
        r#"{"model":"gpt-4o","input":"hello","stream":true}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = parse_events(&body);
    let Some(Json::Object(terminal)) = events.last() else {
        panic!("the stream should end on its terminal event: {body}");
    };
    assert_eq!(
        terminal.get("type"),
        Some(&Json::Text(String::from("response.completed")))
    );
    let Some(Json::Object(answered)) = terminal.get("response") else {
        panic!("the terminal event should carry its response: {body}");
    };
    let response = logged_response(&logged);
    assert_eq!(response.get("id"), answered.get("id"));
    assert_eq!(response.get("status"), answered.get("status"));
}

#[rstest]
#[case::cut_stream(
    ("200 OK", "text/event-stream", "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"resp_a\",\"object\":\"response\",\"created_at\":1741476542,\"status\":\"in_progress\",\"model\":\"gpt-4o\",\"output\":[]}}\n\n"),
    r#"{"model":"gpt-4o","input":"hello","stream":true}"#,
    "ended before a terminal event"
)]
#[case::upstream_500(
    ("500 Internal Server Error", "application/json", UPSTREAM_ERROR),
    r#"{"model":"gpt-4o","input":"hello"}"#,
    r#""error""#
)]
#[tokio::test]
async fn responses_success_log_never_reaches_the_logger_without_a_served_reply(
    #[case] upstream_reply: (&str, &str, &str),
    #[case] request: &str,
    #[case] answered: &str,
) {
    let (_status, body, logged) = logged_exchange(upstream_reply, request).await;
    assert!(body.contains(answered), "{body}");
    assert!(logged.is_empty(), "{logged:?}");
}

#[rstest]
#[case::full(("200 OK", "application/json", CHAT_ANSWER), false)]
#[case::stream(("200 OK", "text/event-stream", CHAT_STREAM), true)]
#[tokio::test]
async fn responses_success_log_chat_deployment_logs_the_chat_response_once(
    #[case] upstream_reply: (&str, &str, &str),
    #[case] streaming: bool,
) {
    let request = format!(
        r#"{{"model":"gpt-4o","input":"hello","stream":{streaming},"use_chat_completions_api":true}}"#
    );
    let (status, body, logged) = logged_exchange(upstream_reply, &request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.contains("output_text"), "{body}");
    let response = logged_response(&logged);
    assert_eq!(
        response.get("id"),
        Some(&Json::Text(String::from("chatcmpl-log")))
    );
    assert_eq!(
        response.get("object"),
        Some(&Json::Text(String::from("chat.completion")))
    );
}

const STREAM_BODY: &str = r#"{"model":"gpt-4o","input":"hello","stream":true}"#;
const CHAT_BODY: &str =
    r#"{"model":"gpt-4o","input":"hello","stream":true,"use_chat_completions_api":true}"#;

fn terminal_server() -> (Serving, Arc<ServerState>) {
    let events = format!(
        "data: {{\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\n"
    );
    serving(("200 OK", "text/event-stream", &events))
}

#[rstest]
#[case::post_call(true)]
#[case::immediate(false)]
#[tokio::test]
async fn responses_deferred_log_terminal(#[case] guarded: bool) {
    let (upstream, state) = terminal_server();
    let (runtime, seen) = recording_stream(&state, guarded);
    let response = post(&state, STREAM_BODY).await;
    assert_eq!(response.status(), StatusCode::OK);
    if guarded {
        assert!(seen.logged().is_empty());
    } else {
        // The unarmed iterator dispatches at response.completed, before anyone asks it for EOF.
        timeout(Duration::from_secs(10), async {
            while seen.logged().is_empty() {
                yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let body = str::from_utf8(&bytes).unwrap();
    assert!(body.contains("response.completed"), "{body}");
    drain_tasks(&state).await;
    runtime.stop_workers().await;
    upstream.finish().unwrap();
    let logged = seen.logged();
    let events = parse_events(body);
    let [Json::Object(event)] = events.as_slice() else {
        panic!("expected just the terminal event, got {body}");
    };
    let Some(Json::Object(answered)) = event.get("response") else {
        panic!("missing response in {body}");
    };
    assert_eq!(logged_response(&logged).get("id"), answered.get("id"));
    if guarded {
        assert_eq!(runtime.worker.stats().accepted, 1);
        assert_guardrails(&logged[0], &[GUARD]);
    } else {
        assert_eq!(runtime.worker.stats().accepted, 0);
        assert!(logged[0].guardrails.is_empty());
    }
}

#[tokio::test]
async fn responses_deferred_log_disconnect_after_terminal() {
    let (upstream, state) = terminal_server();
    let (runtime, seen) = recording_stream(&state, true);
    let response = post(&state, STREAM_BODY).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(runtime.worker.stats().accepted, 0);
    drop(response);
    drain_tasks(&state).await;
    runtime.stop_workers().await;
    upstream.finish().unwrap();
    assert_eq!(runtime.worker.stats().accepted, 1);
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    assert!(logged[0].guardrails.is_empty());
}

#[tokio::test]
async fn responses_deferred_log_bridged_chat() {
    let (upstream, state) = serving(("200 OK", "text/event-stream", CHAT_STREAM));
    let (runtime, seen) = recording_stream(&state, true);
    let response = post(&state, CHAT_BODY).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("output_text"));
    drain_tasks(&state).await;
    runtime.stop_workers().await;
    upstream.finish().unwrap();
    assert_eq!(runtime.worker.stats().accepted, 0);
    let logged = seen.logged();
    let fields = logged_response(&logged);
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text("chatcmpl-log".to_owned()))
    );
    assert_guardrails(&logged[0], &[GUARD]);
}

#[tokio::test]
async fn responses_deferred_log_disconnect_after_text() {
    let (upstream, state) = serving(("200 OK", "text/event-stream", CHAT_STREAM));
    let (runtime, seen) = recording_stream(&state, true);
    let response = post(&state, CHAT_BODY).await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut frames = response.into_body().into_data_stream();
    loop {
        let frame = frames.next().await.unwrap().unwrap();
        let text = str::from_utf8(&frame).unwrap();
        assert!(!text.contains("response.completed"), "{text}");
        if text.contains("response.output_text.done") {
            break;
        }
    }
    assert!(seen.logged().is_empty());
    drop(frames);
    drain_tasks(&state).await;
    runtime.stop_workers().await;
    upstream.finish().unwrap();
    let logged = seen.logged();
    let fields = logged_response(&logged);
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text("chatcmpl-log".to_owned()))
    );
    assert_eq!(
        fields.get("object"),
        Some(&Json::Text("chat.completion".to_owned()))
    );
    assert!(logged[0].guardrails.is_empty());
}
