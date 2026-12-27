#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::sampling_convert::response::SamplingResponse;
use betterlite_server_mcp::mcp::upstream_auth::RawHeaders;
use http::{HeaderMap, StatusCode, Uri, header::CONTENT_TYPE};
use rmcp::model::{ErrorCode, ErrorData};
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{Receiver, channel};
use tokio::task::JoinSet;

use super::{handlers, sampling};
use crate::app::inference::chat_stream::tests::booted;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::app::start;
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::{ServerState, logging_wiring};

const ANSWER: &str = r#"{"id":"chatcmpl-sample","object":"chat.completion","created":7,"model":"gpt-4o-mini-2024-07-18","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
const CONTEXT: &str = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 9000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
const LIMIT: &str =
    r#"{"error":{"message":"slow down","type":"rate_limit_error","code":"rate_limit_exceeded"}}"#;
const DENIED: &str =
    r#"{"type":"error","error":{"type":"permission_error","message":"access denied"}}"#;

struct Attempt {
    path: String,
    headers: HeaderMap,
    body: String,
}

struct Gateway {
    state: Arc<ServerState>,
    attempts: Receiver<Attempt>,
    tasks: JoinSet<()>,
}

async fn gateway(extra: &str) -> Gateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, attempts) = channel(8);
    let provider = Router::new().fallback(
        move |uri: Uri, headers: HeaderMap, body: String| async move {
            let path = uri.path().to_owned();
            let reply = if path.starts_with("/limited/") {
                (StatusCode::TOO_MANY_REQUESTS, LIMIT)
            } else if path.starts_with("/context/") {
                (StatusCode::BAD_REQUEST, CONTEXT)
            } else if path.starts_with("/v1/messages") {
                (StatusCode::FORBIDDEN, DENIED)
            } else {
                (StatusCode::OK, ANSWER)
            };
            sent.try_send(Attempt {
                path,
                headers,
                body,
            })
            .unwrap();
            (reply.0, [(CONTENT_TYPE, "application/json")], reply.1)
        },
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    let yaml = settings(address, extra);
    let (_routes, state) = Box::pin(booted(&yaml)).await;
    assert!(install_router(&state, false));
    Box::pin(start(&state)).await.unwrap();
    Gateway {
        state,
        attempts,
        tasks,
    }
}

fn settings(address: SocketAddr, extra: &str) -> String {
    format!("model_list:
  - model_name: public
    model_info: {{id: public}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/public/v1'}}
  - model_name: sample
    model_info: {{id: sample}}
    litellm_params: {{model: openai/gpt-4o-mini, api_key: sk-config, api_base: 'http://{address}/sample/v1'}}
  - model_name: limited
    model_info: {{id: limited}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/limited/v1'}}
  - model_name: context
    model_info: {{id: context}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/context/v1'}}
  - model_name: claude
    model_info: {{id: claude}}
    litellm_params: {{model: anthropic/claude-3-haiku-20240307, api_key: sk-config, api_base: 'http://{address}'}}
router_settings:
  num_retries: 0
  fallbacks: [{{limited: [sample]}}]
{extra}")
}

impl Gateway {
    async fn sample(&self, headers: &RawHeaders) -> Result<SamplingResponse, ErrorData> {
        let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
            "api_key".to_owned(),
            JsonData::String("sk-sampling".to_owned()),
        )])))
        .unwrap();
        let callbacks = handlers(&self.state, Some(&caller), headers).await;
        callbacks.sampling.unwrap().respond(sampling()).await
    }

    async fn stop(mut self) {
        self.tasks.shutdown().await;
        logging_wiring::Slot::wiring(&self.state)
            .unwrap()
            .pipeline
            .stop()
            .await;
    }
}

#[tokio::test]
async fn keeps_authorized_model() {
    let mut server = Box::pin(gateway(
        "general_settings:
  completion_model: public
litellm_settings:
  default_mcp_sampling_model: sample",
    ))
    .await;
    let result = server.sample(&[]).await.unwrap();
    assert!(matches!(result, SamplingResponse::Message(_)), "{result:?}");
    assert_eq!(
        server.attempts.try_recv().unwrap().path,
        "/sample/v1/chat/completions"
    );
    assert!(server.attempts.try_recv().is_err());
    server.stop().await;
}

#[tokio::test]
async fn fallback_logs_usage_once() {
    let mut server = Box::pin(gateway(
        "litellm_settings: {default_mcp_sampling_model: limited}",
    ))
    .await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&server.state, &seen);
    let failures = record_failures(&server.state);
    let result = server.sample(&[]).await.unwrap();
    let SamplingResponse::Message(message) = result else {
        panic!("expected the fallback completion, got {result:?}");
    };
    assert_eq!(message.model, "gpt-4o-mini-2024-07-18");
    assert_eq!(
        server.attempts.try_recv().unwrap().path,
        "/limited/v1/chat/completions"
    );
    assert_eq!(
        server.attempts.try_recv().unwrap().path,
        "/sample/v1/chat/completions"
    );
    assert!(server.attempts.try_recv().is_err());
    drain_tasks(&server.state).await;
    assert_eq!(failures.call_ids().len(), 1);
    let counters = &server.state.token_limits.as_ref().unwrap().counters;
    assert_eq!(counters.failures_for_minute("limited"), 1);
    assert_eq!(counters.failures_for_minute("sample"), 0);
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let response = serde_json::to_value(logged[0].response.as_ref().unwrap()).unwrap();
    assert_eq!(response["id"], "chatcmpl-sample");
    assert_eq!(response["model"], "gpt-4o-mini-2024-07-18");
    assert_eq!(response["usage"]["total_tokens"], 7);
    server.stop().await;
}

#[tokio::test]
async fn anthropic_denial_propagates() {
    let mut server = Box::pin(gateway(
        "litellm_settings: {default_mcp_sampling_model: claude}",
    ))
    .await;
    let error = server.sample(&[]).await.unwrap_err();
    assert_eq!(error.code, ErrorCode(0));
    assert!(
        server
            .attempts
            .try_recv()
            .unwrap()
            .path
            .starts_with("/v1/messages")
    );
    server.stop().await;
}

#[rstest]
#[case::enabled(true, "Bearer sk-upstream")]
#[case::disabled(false, "Bearer sk-config")]
#[tokio::test]
async fn provider_auth(#[case] forward: bool, #[case] expected: &str) {
    let extra = format!(
        "litellm_settings: {{default_mcp_sampling_model: sample}}
general_settings:
  forward_openai_org_id: true
  forward_llm_provider_auth_headers: {forward}"
    );
    let mut server = Box::pin(gateway(&extra)).await;
    let headers = [
        (
            "x-litellm-api-key".to_owned(),
            SecretString::from("sk-sampling"),
        ),
        ("x-api-key".to_owned(), SecretString::from("sk-upstream")),
        (
            "openai-organization".to_owned(),
            SecretString::from("org-sample"),
        ),
        ("x-litellm-timeout".to_owned(), SecretString::from("17")),
    ];
    let result = server.sample(&headers).await.unwrap();
    assert!(matches!(result, SamplingResponse::Message(_)), "{result:?}");
    let sent = server.attempts.try_recv().unwrap();
    assert_eq!(sent.headers["authorization"], expected);
    assert_eq!(sent.headers["openai-organization"], "org-sample");
    assert!(!sent.body.contains("sk-sampling"));
    assert!(!sent.body.contains("sk-upstream"));
    let body: BTreeMap<String, JsonData> = serde_json::from_str(&sent.body).unwrap();
    assert!(!body.contains_key("api_key"));
    assert!(!body.contains_key("organization"));
    assert!(!body.contains_key("timeout"));
    let again = server.sample(&[]).await.unwrap();
    assert!(matches!(again, SamplingResponse::Message(_)));
    let regular = server.attempts.try_recv().unwrap();
    assert_eq!(regular.headers["authorization"], "Bearer sk-config");
    assert!(!regular.headers.contains_key("openai-organization"));
    server.stop().await;
}

#[tokio::test]
async fn fallback_keeps_provider_auth() {
    let mut server = Box::pin(gateway(
        "litellm_settings: {default_mcp_sampling_model: limited}
general_settings:
  forward_llm_provider_auth_headers: true",
    ))
    .await;
    let headers = [
        (
            "x-litellm-api-key".to_owned(),
            SecretString::from("sk-proxy"),
        ),
        ("x-api-key".to_owned(), SecretString::from("sk-sample")),
    ];
    let failures = record_failures(&server.state);
    let result = server.sample(&headers).await.unwrap();
    assert_eq!(failures.call_ids().len(), 1);
    let SamplingResponse::Message(message) = result else {
        panic!("expected a sampled reply, got {result:?}");
    };
    assert_eq!(message.model, "gpt-4o-mini-2024-07-18");
    let primary = server.attempts.try_recv().unwrap();
    let fallback = server.attempts.try_recv().unwrap();
    assert_eq!(primary.path, "/limited/v1/chat/completions");
    assert_eq!(fallback.path, "/sample/v1/chat/completions");
    assert_eq!(primary.headers["authorization"], "Bearer sk-sample");
    assert_eq!(fallback.headers["authorization"], "Bearer sk-sample");
    assert!(!fallback.body.contains("sk-sample"));
    server.stop().await;
}

#[rstest]
#[case::terminal(false)]
#[case::fallback(true)]
#[tokio::test]
async fn context_limit(#[case] fallback: bool) {
    let extra = if fallback {
        "  context_window_fallbacks: [{context: [sample]}]\nlitellm_settings: {default_mcp_sampling_model: context}"
    } else {
        "litellm_settings: {default_mcp_sampling_model: context}"
    };
    let mut server = Box::pin(gateway(extra)).await;
    let result = server.sample(&[]).await;
    assert_eq!(
        server.attempts.try_recv().unwrap().path,
        "/context/v1/chat/completions"
    );
    if fallback {
        let SamplingResponse::Message(message) = result.unwrap() else {
            panic!("expected the context-window fallback");
        };
        assert_eq!(message.model, "gpt-4o-mini-2024-07-18");
        assert_eq!(
            server.attempts.try_recv().unwrap().path,
            "/sample/v1/chat/completions"
        );
    } else {
        let error = result.unwrap_err();
        assert_eq!(error.code, ErrorCode(0));
        assert!(error.message.contains("maximum context length"), "{error}");
    }
    assert!(server.attempts.try_recv().is_err());
    server.stop().await;
}

#[rstest]
#[case::forward(true)]
#[case::disabled(false)]
#[tokio::test]
async fn trace_header(#[case] forward: bool) {
    let extra = format!(
        "litellm_settings: {{default_mcp_sampling_model: limited}}
general_settings:
  forward_client_headers_to_llm_api: {forward}"
    );
    let mut server = Box::pin(gateway(&extra)).await;
    let headers = [("x-trace-id".to_owned(), SecretString::from("mcp-trace"))];
    let result = server.sample(&headers).await.unwrap();
    assert!(matches!(result, SamplingResponse::Message(_)));
    let check = |sent: &Attempt, path: &str| {
        assert_eq!(sent.path, path);
        assert_eq!(
            sent.headers
                .get("x-trace-id")
                .map(|value| value.to_str().unwrap()),
            forward.then_some("mcp-trace")
        );
        assert!(!sent.body.contains("mcp-trace"));
    };
    check(
        &server.attempts.try_recv().unwrap(),
        "/limited/v1/chat/completions",
    );
    check(
        &server.attempts.try_recv().unwrap(),
        "/sample/v1/chat/completions",
    );
    assert!(server.attempts.try_recv().is_err());
    server.stop().await;
}
