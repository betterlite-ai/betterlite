use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::{AUTH, App, Charge, success_body};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;

const CHAT: &str = "/openai/v1/chat/completions";
const PROMPT: &str = r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hello"}]}"#;
const VERTEX: &str = "/vertex_ai/v1/projects/oracle/locations/us-central1/publishers/google/models/text-embedding-005:predict";
const GEMINI: &str =
    "/gemini/v1beta/models/gemini-2.5-flash:streamGenerateContent?key=sk-b102-master&alt=sse";
const JSON: &str = "application/json";

async fn anthropic(app: &mut App) {
    let request = r#"{"model":"claude-sonnet-4-5-20250929","max_tokens":500,"messages":[{"role":"user","content":"hello"}]}"#;
    let message = r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"Hello!"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1000,"output_tokens":100}}"#;
    app.upstream
        .reply(StatusCode::OK, JSON, Body::from(message));
    let response = app.post("/anthropic/v1/messages", request).await;
    let _body = success_body(response).await;
    let sent = app.upstream.requests.try_recv().unwrap();
    assert_eq!(sent.host, "api.anthropic.com");
    assert_eq!(sent.path, "/v1/messages");
    assert!(!sent.body.is_empty());
}

async fn openai(app: &mut App) {
    let completion = r#"{"id":"chatcmpl-test","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100}}"#;
    app.upstream
        .reply(StatusCode::OK, JSON, Body::from(completion));
    let response = app.post(CHAT, PROMPT).await;
    let _body = success_body(response).await;
    let sent = app.upstream.requests.try_recv().unwrap();
    assert_eq!(sent.host, "api.openai.com");
    assert_eq!(sent.path, "/v1/chat/completions");
}

async fn vertex(app: &mut App) {
    let embeddings = r#"{"predictions":[{"embeddings":{"values":[0.5],"statistics":{"token_count":1000,"truncated":false}}}]}"#;
    app.upstream
        .reply(StatusCode::OK, JSON, Body::from(embeddings));
    let request = Request::post(VERTEX)
        .header(header::AUTHORIZATION, AUTH)
        .header("x-goog-api-key", "upstream-vertex")
        .header(header::CONTENT_TYPE, JSON)
        .body(Body::from(r#"{"instances":[{"content":"Hello"}]}"#))
        .unwrap();
    let _body = success_body(app.send(request).await).await;
    let sent = app.upstream.requests.try_recv().unwrap();
    assert_eq!(sent.host, "us-central1-aiplatform.googleapis.com");
    assert!(sent.path.ends_with("/text-embedding-005:predict"));
}

async fn gemini(app: &mut App) {
    let event = concat!(
        r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"answer"}]},"index":0,"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"candidatesTokenCount":100,"totalTokenCount":1100},"modelVersion":"gemini-2.5-flash","responseId":"gemini-reply"}"#,
        "\n\n"
    );
    app.upstream
        .reply(StatusCode::OK, "text/event-stream", Body::from(event));
    // Only the public Gemini mount reads the proxy credential from the query.
    let request = Request::post(GEMINI)
        .header(header::CONTENT_TYPE, JSON)
        .body(Body::from(
            r#"{"contents":[{"role":"user","parts":[{"text":"Hello"}]}]}"#,
        ))
        .unwrap();
    let bytes = success_body(app.send(request).await).await;
    assert_eq!(bytes.as_ref(), event.as_bytes());
    let sent = app.upstream.requests.try_recv().unwrap();
    assert_eq!(sent.host, "generativelanguage.googleapis.com");
    assert!(
        sent.path
            .ends_with("/gemini-2.5-flash:streamGenerateContent")
    );
}

pub(super) async fn successes(app: &mut App) {
    anthropic(app).await;
    let runtime = Arc::clone(app.runtime());
    openai(app).await;
    assert!(Arc::ptr_eq(&runtime, app.runtime()));
    vertex(app).await;
    assert!(Arc::ptr_eq(&runtime, app.runtime()));
    gemini(app).await;
    assert!(Arc::ptr_eq(&runtime, app.runtime()));
    // The callbacks can complete in either order. Each charge distinguishes its provider.
    let expected = [
        Charge {
            prompt: 1000,
            completion: 100,
            total: 1100,
            cost: Decimal::new(45, 4),
        },
        Charge {
            prompt: 1000,
            completion: 100,
            total: 1100,
            cost: Decimal::new(21, 5),
        },
        Charge {
            prompt: 1000,
            completion: 0,
            total: 1000,
            cost: Decimal::new(1, 4),
        },
        Charge {
            prompt: 1000,
            completion: 100,
            total: 1100,
            cost: Decimal::new(55, 5),
        },
    ];
    app.shutdown(&expected).await;
}

pub(super) async fn failure(app: &mut App) {
    let hooks = Arc::new(RecordingProxyHooks::default());
    install_hooks_service(
        &app.state.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let error = r#"{"error":{"message":"unavailable","type":"invalid_request_error","param":"model","code":"model_not_found"}}"#;
    app.upstream
        .reply(StatusCode::BAD_REQUEST, JSON, Body::from(error));
    let response = app.post(CHAT, PROMPT).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(bytes.as_ref(), error.as_bytes());
    assert_eq!(
        app.upstream.requests.try_recv().unwrap().path,
        "/v1/chat/completions"
    );
    app.shutdown(&[]).await;
    assert_eq!(hooks.calls().failures, 1);
}

pub(super) async fn bytes(app: &mut App) {
    let binary = b"\x00\xff\x01\x80";
    app.upstream.reply(
        StatusCode::OK,
        "application/octet-stream",
        Body::from(binary.as_slice()),
    );
    let request = Request::get("/openai_passthrough/v1/files/file-xyz/content")
        .header(header::AUTHORIZATION, AUTH)
        .body(Body::empty())
        .unwrap();
    let response = app.send(request).await;
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    let received = success_body(response).await;
    assert_eq!(received.as_ref(), binary);
    assert_eq!(
        app.upstream.requests.try_recv().unwrap().path,
        "/v1/files/file-xyz/content"
    );
    app.shutdown(&[Charge {
        prompt: 0,
        completion: 0,
        total: 0,
        cost: Decimal::ZERO,
    }])
    .await;
}

pub(super) async fn configuration(app: &mut App) {
    for path in [
        "/config/pass_through_endpoint",
        "/config/pass_through_endpoint/team/team-a",
    ] {
        let request = Request::get(path)
            .header(header::AUTHORIZATION, AUTH)
            .body(Body::empty())
            .unwrap();
        let response = app.router.clone().oneshot(request).await.unwrap();
        // Both readers reach their database check on this in-memory server.
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
    for (method, path) in [
        (Method::POST, "/config/pass_through_endpoint"),
        (Method::POST, "/config/pass_through_endpoint/endpoint-a"),
        (
            Method::DELETE,
            "/config/pass_through_endpoint?endpoint_id=endpoint-a",
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let response = app.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    app.shutdown(&[]).await;
}
