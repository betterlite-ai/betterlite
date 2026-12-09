use std::sync::Arc;

use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::StreamExt as _;
use serde_json::json;
use tower::ServiceExt as _;

use super::super::errors::ExceptionView;
use super::super::generator::PlainSteps;
use super::super::handler::routes_with;
use super::super::hooks::RunHooks;
use super::super::state::RunRouteState;
use super::support::{
    DispatchCall, FakeDispatch, FakeHooks, KEY_FIELDS, body_json, named, ok_events, post,
    post_with_key, run_reply, run_state, send, server_with,
};

const ALIAS_BODY: &str = r#"{"assistant_id":"asst_a","stream":false,"additional_instructions":"extra","metadata":{"turn":"first"}}"#;

#[tokio::test]
async fn assistant_run_aliases() {
    let reply = run_reply("run_a", "completed");
    let dispatch = Arc::new(FakeDispatch::polled(reply.clone()));
    let expected = serde_json::to_value(&reply).expect("the reply encodes");
    assert_alias("/v1/threads/thread_a/runs", &dispatch, &expected).await;
    assert_alias("/threads/thread_a/runs", &dispatch, &expected).await;
    let calls = dispatch.calls();
    assert_eq!(calls.len(), 2);
    assert_alias_calls(&calls);
}

fn assert_alias_calls(calls: &[DispatchCall]) {
    for call in calls {
        assert_eq!(call.thread_id, "thread_a");
        assert!(
            matches!(call.data.get("assistant_id"), Some(Json::Text(value)) if value == "asst_a")
        );
        assert!(matches!(call.data.get("stream"), Some(Json::Bool(false))));
        assert!(
            matches!(call.data.get("additional_instructions"), Some(Json::Text(value)) if value == "extra")
        );
        assert!(matches!(call.data.get("metadata"), Some(Json::Object(_))));
        assert!(call.data.contains_key("proxy_server_request"));
    }
}

// The production router builder, not the test seam: both aliases are registered.
#[tokio::test]
async fn assistant_run_production_routes_register_both_aliases() {
    assert_production_route("/v1/threads/thread_a/runs").await;
    assert_production_route("/threads/thread_a/runs").await;
}

async fn assert_production_route(uri: &str) {
    let server = server_with("");
    let app = Router::new()
        .merge(routes_with(Arc::new(RunRouteState::production(&server))))
        .layer(Extension(Arc::clone(&server)));
    let response = app
        .oneshot(post(uri, "{"))
        .await
        .expect("the route answers");
    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "{uri}"
    );
}

async fn assert_alias(uri: &str, dispatch: &Arc<FakeDispatch>, expected: &JsonValue) {
    let hooks = Arc::new(FakeHooks::new());
    let run = run_state(Some(dispatch.clone()), hooks.clone(), Arc::new(PlainSteps));
    let request = post_with_key(uri, ALIAS_BODY, KEY_FIELDS);
    let response = send(server_with(""), run, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(
        headers.get(CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/json"))
    );
    assert_eq!(
        headers.get("x-litellm-model-region"),
        Some(&HeaderValue::from_static("eu"))
    );
    assert_eq!(
        headers.get("x-litellm-version"),
        Some(&HeaderValue::from_static(env!("CARGO_PKG_VERSION")))
    );
    assert_eq!(
        headers.get("x-litellm-key-spend"),
        Some(&HeaderValue::from_static("0.1"))
    );
    assert!(headers.get("x-litellm-model-api-base").is_none());
    assert_eq!(&body_json(response).await, expected);
    assert_eq!(hooks.success_calls().len(), 1);
}

#[tokio::test]
async fn assistant_run_terminal_records_keep_their_payloads() {
    requires_action_keeps_its_tool_calls().await;
    failed_keeps_its_last_error().await;
}

async fn requires_action_keeps_its_tool_calls() {
    let mut acting = run_reply("run_a", "requires_action");
    acting.required_action = Some(json!({
        "type": "submit_tool_outputs",
        "submit_tool_outputs": {"tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}
    }));
    let response = send(
        server_with(""),
        run_state(
            Some(Arc::new(FakeDispatch::polled(acting))),
            Arc::new(FakeHooks::new()),
            Arc::new(PlainSteps),
        ),
        post("/v1/threads/thread_a/runs", ALIAS_BODY),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(
        body["required_action"]["submit_tool_outputs"]["tool_calls"][0]["id"],
        json!("call_1")
    );
}

async fn failed_keeps_its_last_error() {
    let mut failed = run_reply("run_b", "failed");
    failed.last_error = Some(json!({"code": "server_error", "message": "boom"}));
    let response = send(
        server_with(""),
        run_state(
            Some(Arc::new(FakeDispatch::polled(failed))),
            Arc::new(FakeHooks::new()),
            Arc::new(PlainSteps),
        ),
        post("/v1/threads/thread_a/runs", ALIAS_BODY),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], json!("failed"));
    assert_eq!(body["last_error"]["message"], json!("boom"));
}

// Production installs pass-through hooks until B8399 wires the real ProxyLogging callbacks.
#[tokio::test]
async fn assistant_run_production_hooks_pass_through() {
    let server = server_with("");
    let run = RunRouteState::production(&server);
    let data = JsonMap::new();
    let source = ok_events(vec![named("thread.run.created", json!({"id": "run_1"}))]);
    let mut passed = run
        .hooks
        .streaming(None, source, &data)
        .await
        .expect("the production streaming hook passes through");
    assert!(passed.next().await.is_some());
    assert!(passed.next().await.is_none());
    let failure = ExceptionView::plain(String::from("boom"));
    assert!(
        run.hooks
            .failure(None, &failure, &data)
            .await
            .expect("the production failure hook reports nothing")
            .is_none()
    );
    run.hooks.success_status("call_9");
}

#[tokio::test]
async fn assistant_run_stream_values_other_than_true_poll() {
    assert_stream_value_polls("{}").await;
    assert_stream_value_polls(r#"{"stream":null}"#).await;
    assert_stream_value_polls(r#"{"stream":false}"#).await;
    assert_stream_value_polls(r#"{"stream":1}"#).await;
    assert_stream_value_polls(r#"{"stream":"true"}"#).await;
}

async fn assert_stream_value_polls(body: &str) {
    let dispatch = Arc::new(FakeDispatch::polled(run_reply("run_a", "completed")));
    let hooks = Arc::new(FakeHooks::new());
    let run = run_state(Some(dispatch.clone()), hooks, Arc::new(PlainSteps));
    let response = send(server_with(""), run, post("/threads/thread_a/runs", body)).await;
    assert_eq!(response.status(), StatusCode::OK, "body {body}");
    assert_eq!(
        response.headers().get(CONTENT_TYPE),
        Some(&HeaderValue::from_static("application/json")),
        "body {body}"
    );
    assert_eq!(dispatch.calls().len(), 1, "body {body}");
}

#[tokio::test]
async fn assistant_run_polling_headers_carry_the_call_id() {
    let hooks = Arc::new(FakeHooks::new());
    let run = run_state(
        Some(Arc::new(FakeDispatch::polled(run_reply(
            "run_a",
            "completed",
        )))),
        hooks.clone(),
        Arc::new(PlainSteps),
    );
    let body = r#"{"assistant_id":"asst_a","litellm_call_id":"call_9"}"#;
    let response = send(
        server_with(""),
        run,
        post("/v1/threads/thread_a/runs", body),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(
        headers.get("x-litellm-call-id"),
        Some(&HeaderValue::from_static("call_9"))
    );
    assert!(headers.get("x-litellm-model-id").is_none());
    assert!(headers.get("x-litellm-cache-key").is_none());
    assert!(headers.get("x-litellm-model-api-base").is_none());
    assert_eq!(hooks.success_calls(), vec![String::from("call_9")]);
}
