use super::routes;
use axum::Extension;
use axum::body::to_bytes;
use betterlite_auth::{agent_policy::AgentResponse, agent_registry::AgentRegistryApi as _};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_openai::stream::SseParser;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use rstest::rstest;
use std::error::Error as _;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt as _;

use axum::http::StatusCode;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};

use super::{ANSWER, CHAT_ANSWER, STREAM};
use crate::app::inference::router_routing::single::HeaderError;
use crate::custom_headers::input::CustomHeadersError;
use crate::routes::chat::call_hooks::tests::{Exchanged, drain_tasks, exchanged, posted};
use crate::routes::embeddings::tests::router_logging_calls::{Endpoint, routed_app};
use crate::routes::tests::state_for;

const TEXT: Endpoint = Endpoint {
    model: "text-completion-openai/gpt-3.5-turbo-instruct",
    path: "/v1/completions",
    request: r#"{"model":"routed","prompt":"hi"}"#,
    answer: ANSWER,
};

#[test]
fn router_header_error_sources() {
    let malformed = || serde_json::from_str::<String>("{").unwrap_err();
    let key = HeaderError::from(CustomHeadersError::KeyFields(malformed()));
    assert!(key.source().unwrap().is::<CustomHeadersError>());
    let logging = HeaderError::from(ResponseRewriteError::Encode(malformed()));
    assert!(logging.source().unwrap().is::<ResponseRewriteError>());
}

#[rstest]
#[case::engines("/engines/org/model/completions")]
#[case::deployments("/openai/deployments/org/model/completions")]
#[tokio::test]
async fn router_slash_model(#[case] path: &str) {
    TEXT.path_model(path).await;
}

#[tokio::test]
async fn router_added_after_startup() {
    TEXT.added().await;
}

#[tokio::test]
async fn router_retries_provider() {
    TEXT.retry().await;
}

#[tokio::test]
async fn router_logging_deployments() {
    TEXT.logging().await;
}

#[tokio::test]
async fn router_logging_cooldown() {
    TEXT.cooled(false).await;
}

#[rstest]
#[case::group(false, "routed")]
#[case::raw(true, "gpt-3.5-turbo-instruct")]
#[tokio::test]
async fn router_streams_text(#[case] raw: bool, #[case] model: &str) {
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve_each(vec![
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"failed","type":"server_error"}}"#,
        ),
        reply("200 OK", &headers, STREAM),
    ])
    .unwrap();
    let (app, state, _) = routed_app(
        TEXT.model,
        upstream.address,
        "    model_info: {id: streaming}\nrouter_settings: {num_retries: 1, retry_after: 0}",
    )
    .await;
    let data = format!(
        r#"{{"model":"routed","prompt":"hi","stream":true,"metadata":{{"_complexity_router_return_raw_model_name":{raw}}}}}"#
    );
    let request = posted(TEXT.path, &data);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.headers()["x-litellm-attempted-retries"], "1");
    assert_eq!(upstream.finish().unwrap().len(), 2);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-model-id"], "streaming");
    let body = String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains(&format!(r#""model":"{model}""#)), "{body}");
    assert!(body.contains(" hello"));
    assert!(body.contains(" there"));
    assert!(body.ends_with("data: [DONE]\n\n"));
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_overrides_generation_options_on_fallback() {
    TEXT.fallback(
        "max_tokens",
        JsonValue::from(20_i64),
        &JsonValue::from(4_i64),
        "context_window_fallbacks",
    )
    .await;
}

#[tokio::test]
async fn router_first_completion() {
    TEXT.empty_handle(true).await;
}

#[tokio::test]
async fn router_direct_completion_omits_deployment_headers() {
    TEXT.empty_handle(false).await;
}

#[tokio::test]
async fn router_returns_raw_model() {
    TEXT.raw_model().await;
}

#[tokio::test]
async fn router_disabled_mock_has_missing_attributes() {
    let (app, state, _) = routed_app(TEXT.model, "127.0.0.1:1".parse().unwrap(), "").await;
    let request = posted(
        TEXT.path,
        r#"{"model":"routed","prompt":"hi","mock_testing_fallbacks":true}"#,
    );
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let answer: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(answer["error"]["type"], "None");
    assert_eq!(answer["error"]["param"], "None");
    assert_eq!(answer["error"]["code"], "400");
    drain_tasks(&state).await;
}

#[rstest]
#[case::missing("missing", StatusCode::BAD_REQUEST)]
#[case::forbidden("support", StatusCode::FORBIDDEN)]
#[tokio::test]
async fn router_agent_authorization(#[case] name: &str, #[case] expected: StatusCode) {
    let (_full, state, _) = routed_app(TEXT.model, "127.0.0.1:1".parse().unwrap(), "").await;
    let card = r#"{"agent_id":"one","agent_name":"support","agent_card_params":{"url":"http://agent.example/a2a","name":"support","description":"answers"}}"#;
    let agent: AgentResponse = serde_json::from_str(card).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let auth = caller_through_key_stage(
        r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["two"]}}"#,
    );
    let app = routes(&state)
        .layer(Extension(Arc::clone(&state)))
        .layer(Extension(auth));
    let body = TEXT.request.replace("routed", &format!("a2a/{name}"));
    let response = app.oneshot(posted(TEXT.path, &body)).await.unwrap();
    assert_eq!(response.status(), expected);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let reply: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(reply["error"]["type"], "None");
    assert_eq!(reply["error"]["param"], "None");
    assert_eq!(reply["error"]["code"], expected.as_str());
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_chat_model_and_context_fallback() {
    let chat = Endpoint {
        model: "openai/gpt-4o",
        answer: CHAT_ANSWER,
        ..TEXT
    };
    chat.raw_model().await;
    chat.fallback(
        "temperature",
        JsonValue::from(0.5_f64),
        &JsonValue::from(0.2_f64),
        "context_window_fallbacks",
    )
    .await;
}

#[tokio::test]
async fn router_replaces_prompt_on_fallback() {
    TEXT.fallback(
        "prompt",
        JsonValue::from(vec!["first", "second"]),
        &JsonValue::from("replacement"),
        "fallbacks",
    )
    .await;
}

#[tokio::test]
async fn router_refresh_before_agent_lookup() {
    let endpoint = Endpoint {
        request: r#"{"model":"a2a/new","prompt":"hi"}"#,
        ..TEXT
    };
    endpoint.empty_handle(true).await;
}

async fn fallback_response(target: &str, data: &str, backup: Serving) -> Exchanged {
    let primary = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"failed","type":"server_error"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let extra = format!(
        "  - model_name: backup\n    litellm_params: {{model: {}, api_key: backup, api_base: http://{}/v1}}\nrouter_settings:\n  num_retries: 0\n  model_group_alias: {{public-backup: backup}}\n  fallbacks: [{{routed: [{target}]}}]",
        TEXT.model, backup.address
    );
    let (app, state, _) = routed_app(TEXT.model, primary.address, &extra).await;
    let response = exchanged(app, posted(TEXT.path, data), backup).await;
    assert!(primary.finish().unwrap().body.contains("hi"));
    drain_tasks(&state).await;
    response
}

#[rstest]
#[case::inherited("backup", StatusCode::OK)]
#[case::shorter("{model: backup, timeout: 0.1}", StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn router_fallback_timeout(#[case] target: &str, #[case] expected: StatusCode) {
    let headers = [("content-type", "application/json")];
    let backup = serve(
        reply("200 OK", &headers, ANSWER),
        Duration::from_millis(500),
    )
    .unwrap();
    let data = r#"{"model":"routed","prompt":"hi","timeout":5}"#;
    let response = fallback_response(target, data, backup).await;
    let sent: JsonValue = serde_json::from_str(&response.sent).unwrap();
    assert_eq!(sent["prompt"], "hi");
    assert!(sent.get("timeout").is_none());
    // LiteLLM returns the primary error when the backup times out.
    assert_eq!(response.status, expected, "{}", response.body);
}

#[rstest]
#[case::group("backup", false, "backup")]
#[case::alias("public-backup", false, "public-backup")]
#[case::raw("public-backup", true, "gpt-3.5-turbo-instruct")]
#[tokio::test]
async fn router_stream_fallback_model(
    #[case] target: &str,
    #[case] raw: bool,
    #[case] model: &str,
) {
    let headers = [("content-type", "text/event-stream")];
    let backup = serve(reply("200 OK", &headers, STREAM), Duration::ZERO).unwrap();
    let data = format!(
        r#"{{"model":"routed","prompt":"hi","stream":true,"metadata":{{"_complexity_router_return_raw_model_name":{raw}}}}}"#
    );
    let response = fallback_response(target, &data, backup).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(response.headers["x-litellm-attempted-fallbacks"], "1");
    assert_eq!(response.headers["x-litellm-model-group"], target);
    let stamp = format!(r#""model":"{model}""#);
    assert_eq!(
        response.body.matches(&stamp).count(),
        2,
        "{}",
        response.body
    );
    assert!(response.body.ends_with("data: [DONE]\n\n"));
}

#[tokio::test]
async fn router_direct_stream_has_no_model_group() {
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve(reply("200 OK", &headers, STREAM), Duration::ZERO).unwrap();
    let state = state_for(&TEXT.startup(upstream.address, "configured"));
    assert!(state.shared.router.get().is_none());
    let app = routes(&state).layer(Extension(Arc::clone(&state)));
    let data = format!(
        r#"{{"model":"{}","prompt":"direct","stream":true,"api_key":"direct-key","api_base":"http://{}/v1","metadata":{{"model_group":"caller-value"}}}}"#,
        TEXT.model, upstream.address
    );
    let response = app.oneshot(posted(TEXT.path, &data)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.headers().contains_key("x-litellm-model-group"));
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(body.ends_with(b"data: [DONE]\n\n"));
    assert!(
        upstream
            .finish()
            .unwrap()
            .head
            .contains("Bearer direct-key")
    );
    assert!(state.shared.router.get().is_none());
    drain_tasks(&state).await;
}

#[rstest]
#[case::engines("/engines/routed/completions")]
#[case::deployments("/openai/deployments/routed/completions")]
#[tokio::test]
async fn router_stream_path_model(#[case] path: &str) {
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve(reply("200 OK", &headers, STREAM), Duration::ZERO).unwrap();
    let (app, state, _) = routed_app(TEXT.model, upstream.address, "").await;
    let request = posted(path, r#"{"prompt":"hi","stream":true}"#);
    let response = exchanged(app, request, upstream).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    assert_eq!(
        response.body.matches(r#""model":"routed""#).count(),
        2,
        "{}",
        response.body
    );
    drain_tasks(&state).await;
}

#[tokio::test]
async fn router_stream_error_envelope() {
    let events = concat!(
        r#"data: {"id":"c","model":"m","object":"chat.completion.chunk","created":1,"choices":[{"index":0,"delta":{"content":"hello"}}]}"#,
        "\n\n",
        r#"data: {"error":{"message":"upstream failed sk-private","type":"rate_limit_error","param":null,"code":429}}"#,
        "\n\ndata: [DONE]\n\n",
    );
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve(reply("200 OK", &headers, events), Duration::ZERO).unwrap();
    let (app, state, _) = routed_app("openai/gpt-4o", upstream.address, "").await;
    let request = posted(
        TEXT.path,
        r#"{"model":"routed","prompt":"hi","stream":true}"#,
    );
    let response = exchanged(app, request, upstream).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.body);
    let mut parser = SseParser::default();
    let mut frames = parser.push(response.body.as_bytes()).unwrap();
    frames.extend(parser.finish());
    assert_eq!(frames.len(), 2, "{}", response.body);
    let first: JsonValue = serde_json::from_slice(&frames[0]).unwrap();
    assert_eq!(first["model"], "routed");
    let error: JsonValue = serde_json::from_slice(&frames[1]).unwrap();
    assert_eq!(error["error"]["code"], "429");
    assert_eq!(error.as_object().unwrap().len(), 1);
    assert!(!response.body.contains("sk-private"));
    drain_tasks(&state).await;
}
