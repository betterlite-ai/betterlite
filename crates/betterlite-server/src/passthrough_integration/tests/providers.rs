use std::future::ready;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::{AUTH, App, Charge, success_body};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{
    FailureReply, GuardrailCallback, HookOverrides, ProxyCallback, ProxyCallbackSource,
};
use crate::proxy_logging::hooks_service::install_hooks;
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;

const CHAT: &str = "/openai/v1/chat/completions";
const PROMPT: &str = r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hello"}]}"#;
const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";

struct Exchange {
    route: &'static str,
    headers: &'static [(&'static str, &'static str)],
    request: &'static str,
    mime: &'static str,
    reply: &'static str,
    host: &'static str,
    path: &'static str,
}

const ANTHROPIC: Exchange = Exchange {
    route: "/anthropic/v1/messages",
    headers: &[("authorization", AUTH)],
    request: r#"{"model":"claude-sonnet-4-5-20250929","max_tokens":500,"messages":[{"role":"user","content":"hello"}]}"#,
    mime: JSON,
    reply: r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"Hello!"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":1000,"output_tokens":100}}"#,
    host: "api.anthropic.com",
    path: "/v1/messages",
};

const OPENAI: Exchange = Exchange {
    route: CHAT,
    headers: &[("authorization", AUTH)],
    request: PROMPT,
    mime: JSON,
    reply: r#"{"id":"chatcmpl-test","object":"chat.completion","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100}}"#,
    host: "api.openai.com",
    path: "/v1/chat/completions",
};

const VERTEX: Exchange = Exchange {
    route: "/vertex_ai/v1/projects/oracle/locations/us-central1/publishers/google/models/text-embedding-005:predict",
    headers: &[
        ("authorization", AUTH),
        ("x-goog-api-key", "upstream-vertex"),
    ],
    request: r#"{"instances":[{"content":"Hello"}]}"#,
    mime: JSON,
    reply: r#"{"predictions":[{"embeddings":{"values":[0.5],"statistics":{"token_count":1000,"truncated":false}}}]}"#,
    host: "us-central1-aiplatform.googleapis.com",
    path: "/v1/projects/oracle/locations/us-central1/publishers/google/models/text-embedding-005:predict",
};

const GEMINI: Exchange = Exchange {
    // Only the public Gemini mount reads the proxy credential from the query.
    route: "/gemini/v1beta/models/gemini-2.5-flash:streamGenerateContent?key=sk-b102-master&alt=sse",
    headers: &[],
    request: r#"{"contents":[{"role":"user","parts":[{"text":"Hello"}]}]}"#,
    mime: SSE,
    reply: concat!(
        r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"answer"}]},"index":0,"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"candidatesTokenCount":100,"totalTokenCount":1100},"modelVersion":"gemini-2.5-flash","responseId":"gemini-reply"}"#,
        "\n\n"
    ),
    host: "generativelanguage.googleapis.com",
    path: "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
};

async fn relay(app: &mut App, exchange: &Exchange) {
    app.upstream
        .reply(StatusCode::OK, exchange.mime, Body::from(exchange.reply));
    let mut builder = Request::post(exchange.route).header(header::CONTENT_TYPE, JSON);
    for &(name, value) in exchange.headers {
        builder = builder.header(name, value);
    }
    let request = builder.body(Body::from(exchange.request)).unwrap();
    let received = success_body(app.send(request).await).await;
    if exchange.mime == SSE {
        assert_eq!(received.as_ref(), exchange.reply.as_bytes());
    }
    let sent = app.upstream.requests.try_recv().unwrap();
    assert_eq!(sent.host, exchange.host);
    assert_eq!(sent.path, exchange.path);
    assert!(!sent.body.is_empty());
}

pub(super) async fn successes(app: &mut App) {
    relay(app, &ANTHROPIC).await;
    let runtime = Arc::clone(app.runtime());
    relay(app, &OPENAI).await;
    assert!(Arc::ptr_eq(&runtime, app.runtime()));
    relay(app, &VERTEX).await;
    assert!(Arc::ptr_eq(&runtime, app.runtime()));
    relay(app, &GEMINI).await;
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

#[derive(Default)]
struct FailureProbe {
    errors: Mutex<Vec<ProxyHookError>>,
}

#[async_trait]
impl ProxyCallback for FailureProbe {
    fn overrides(&self) -> HookOverrides {
        let mut hooks = HookOverrides::default();
        hooks.post_call.failure = true;
        hooks
    }

    fn class_name(&self) -> &str {
        "PassThroughFailures"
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

    async fn post_call_failure(
        &self,
        _request: &mut JsonMap,
        error: &ProxyHookError,
        _auth: &UserAPIKeyAuth,
        _traceback: Option<&str>,
    ) -> Result<FailureReply, ProxyHookError> {
        self.errors.lock().unwrap().push(error.clone());
        Ok(FailureReply::Original)
    }
}

struct FailureSource(Arc<FailureProbe>);

impl ProxyCallbackSource for FailureSource {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let probe: Arc<dyn ProxyCallback> = Arc::<FailureProbe>::clone(&self.0);
        Box::pin(ready(vec![probe]))
    }
}

pub(super) async fn failure(app: &mut App) {
    let probe = Arc::new(FailureProbe::default());
    add_proxy_callbacks(
        &app.state.shared.proxy_logging,
        Arc::new(FailureSource(Arc::clone(&probe))),
    );
    install_hooks(&app.state).await.unwrap();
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
    let errors = probe.errors.lock().unwrap();
    assert!(
        matches!(
            errors.as_slice(),
            [ProxyHookError::Http { status: 400, detail }] if detail.ends_with(error)
        ),
        "{errors:?}"
    );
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
