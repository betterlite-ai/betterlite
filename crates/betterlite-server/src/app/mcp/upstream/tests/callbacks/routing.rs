#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_mcp::sampling_convert::response::SamplingResponse;
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::upstream_auth::RawHeaders;
use http::{HeaderMap, HeaderValue, StatusCode, Uri, header::CONTENT_TYPE};
use indexmap::IndexMap;
use rmcp::model::{ErrorCode, ErrorData};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{Receiver, Sender, channel};
use tokio::task::JoinSet;
use tokio::time::sleep;

use super::{handlers, sampling};
use crate::app::inference::chat_stream::tests::booted;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::app::start;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::{ServerState, logging_wiring};

const ANSWER: &str = r#"{"id":"chatcmpl-sample","object":"chat.completion","created":7,"model":"gpt-4o-mini-2024-07-18","choices":[{"index":0,"message":{"role":"assistant","content":"Hello."},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
const CONTEXT: &str = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, you requested 9000 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
const POLICY: &str = r#"{"error":{"message":"Request rejected","type":"invalid_request_error","code":"content_policy_violation"}}"#;
const FLAT_POLICY: &str = r#"{"message":"Request rejected","type":"invalid_request_error","code":"content_policy_violation"}"#;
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

struct Failures(Sender<Arc<LoggerEvent>>);

#[async_trait]
impl CallbackLogger for Failures {
    fn callback_name(&self) -> &'static str {
        "sampling_failures"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0.try_send(event).unwrap();
        Ok(())
    }
}

fn observe_failures(state: &ServerState) -> Receiver<Arc<LoggerEvent>> {
    let (sender, events) = channel(4);
    let recorder = Failures(sender);
    let identity = CallbackIdentity {
        class_name: recorder.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let sink = CallbackSink::Logger(Arc::new(recorder));
    assert_eq!(
        registry.register(identity, sink, CallbackList::Failure),
        Registration::Registered
    );
    events
}

async fn provider_reply(path: &str) -> (StatusCode, &'static str) {
    if path.starts_with("/limited/") {
        (StatusCode::TOO_MANY_REQUESTS, LIMIT)
    } else if path.starts_with("/context/") {
        (StatusCode::BAD_REQUEST, CONTEXT)
    } else if path.starts_with("/policy/") {
        (StatusCode::BAD_REQUEST, POLICY)
    } else if path.starts_with("/flat/") {
        (StatusCode::BAD_REQUEST, FLAT_POLICY)
    } else if path.starts_with("/v1/messages") {
        (StatusCode::FORBIDDEN, DENIED)
    } else if path.starts_with("/timeout/") {
        (
            StatusCode::REQUEST_TIMEOUT,
            r#"{"error":{"message":"provider timeout"}}"#,
        )
    } else {
        if path.starts_with("/slow/") {
            sleep(Duration::from_secs(2)).await;
        }
        (StatusCode::OK, ANSWER)
    }
}

async fn gateway(extra: &str) -> Gateway {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, attempts) = channel(8);
    let provider = Router::new().fallback(
        move |uri: Uri, headers: HeaderMap, body: String| async move {
            sent.try_send(Attempt {
                path: uri.path().to_owned(),
                headers,
                body,
            })
            .unwrap();
            let (status, response) = provider_reply(uri.path()).await;
            let mut fields = HeaderMap::new();
            fields.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            if status == StatusCode::TOO_MANY_REQUESTS {
                fields.insert("set-cookie", HeaderValue::from_static("session=private"));
                fields.insert("llm_provider-set-cookie", HeaderValue::from_static("id=x"));
                fields.insert("x-api-key", HeaderValue::from_static("private"));
                fields.insert("www-authenticate", HeaderValue::from_static("Bearer"));
                fields.insert("proxy-authenticate", HeaderValue::from_static("Basic"));
                fields.insert("retry-after", HeaderValue::from_static("120"));
                fields.insert("x-request-id", HeaderValue::from_static("req-limited"));
            }
            (status, fields, response)
        },
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, provider).await.unwrap();
    });
    let (_routes, state) = Box::pin(booted(&settings(address, extra))).await;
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
    model_info: {{id: sample, access_groups: [basic]}}
    litellm_params: {{model: openai/gpt-4o-mini, api_key: sk-config, api_base: 'http://{address}/sample/v1'}}
  - model_name: limited
    model_info: {{id: limited, access_groups: [premium]}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/limited/v1'}}
  - model_name: context
    model_info: {{id: context}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/context/v1'}}
  - model_name: policy
    model_info: {{id: policy}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/policy/v1'}}
  - model_name: flat
    model_info: {{id: flat}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/flat/v1'}}
  - model_name: claude
    model_info: {{id: claude}}
    litellm_params: {{model: anthropic/claude-3-haiku-20240307, api_key: sk-config, api_base: 'http://{address}'}}
  - model_name: slow
    model_info: {{id: slow}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/slow/v1'}}
  - model_name: timeout
    model_info: {{id: timeout}}
    litellm_params: {{model: openai/gpt-4o, api_key: sk-config, api_base: 'http://{address}/timeout/v1'}}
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
    assert!(server.attempts.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn failure_omits_credentials() {
    let server = Box::pin(gateway(
        "litellm_settings: {default_mcp_sampling_model: limited}",
    ))
    .await;
    let mut failures = observe_failures(&server.state);
    server.sample(&[]).await.unwrap();
    drain_tasks(&server.state).await;
    let failure = failures.try_recv().unwrap();
    let headers = failure
        .payload
        .hidden_params
        .additional_headers
        .as_ref()
        .unwrap();
    assert!(!headers.contains_key("set-cookie"));
    assert!(!headers.contains_key("llm_provider-set-cookie"));
    assert!(!headers.contains_key("x-api-key"));
    assert!(!headers.contains_key("www-authenticate"));
    assert!(!headers.contains_key("proxy-authenticate"));
    assert_eq!(headers["retry-after"], Json::Text("120".to_owned()));
    assert_eq!(
        headers["x-request-id"],
        Json::Text("req-limited".to_owned())
    );
    server.stop().await;
}

#[tokio::test]
async fn fallback_logs_usage_once() {
    let mut server = Box::pin(gateway(
        "  allowed_fails: 0\nlitellm_settings: {default_mcp_sampling_model: limited}",
    ))
    .await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&server.state, &seen);
    let mut failures = observe_failures(&server.state);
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
    assert!(server.attempts.is_empty());
    drain_tasks(&server.state).await;
    check_rate_limit(&server.state, &mut failures);
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let response = serde_json::to_value(logged[0].response.as_ref().unwrap()).unwrap();
    assert_eq!(response["id"], "chatcmpl-sample");
    assert_eq!(response["model"], "gpt-4o-mini-2024-07-18");
    assert_eq!(response["usage"]["total_tokens"], 7_i32);
    server.stop().await;
}

fn check_rate_limit(state: &ServerState, failures: &mut Receiver<Arc<LoggerEvent>>) {
    let failure = failures.try_recv().unwrap();
    assert!(failures.is_empty());
    let information = failure.payload.error_information.as_ref().unwrap();
    assert_eq!(
        information
            .error_provider_request_id
            .as_ref()
            .unwrap()
            .as_deref(),
        Some("req-limited")
    );
    let runtime = state.token_limits.as_ref().unwrap();
    let cooldown = runtime
        .cooldowns
        .local_min_cooldown(&["limited".to_owned()])
        .unwrap();
    assert_eq!(cooldown.to_bits(), 120.0_f64.to_bits());
    let counters = &runtime.counters;
    assert_eq!(counters.failures_for_minute("limited"), 1);
    assert_eq!(counters.failures_for_minute("sample"), 0);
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
    let mut failures = observe_failures(&server.state);
    let result = server.sample(&headers).await.unwrap();
    drain_tasks(&server.state).await;
    let failure = failures.try_recv().unwrap();
    assert!(failures.is_empty());
    assert!(failure.payload.error_information.is_some());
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
#[case::terminal("context", None)]
#[case::fallback("context", Some("context_window_fallbacks"))]
#[case::policy("policy", Some("content_policy_fallbacks"))]
#[case::flat_policy("flat", Some("content_policy_fallbacks"))]
#[tokio::test]
async fn context_limit(#[case] primary: &str, #[case] fallback: Option<&str>) {
    let policy = fallback
        .map(|key| format!("  {key}: [{{{primary}: [sample]}}]\n"))
        .unwrap_or_default();
    let extra = format!("{policy}litellm_settings: {{default_mcp_sampling_model: {primary}}}");
    let mut server = Box::pin(gateway(&extra)).await;
    let result = server.sample(&[]).await;
    assert_eq!(
        server.attempts.try_recv().unwrap().path,
        format!("/{primary}/v1/chat/completions")
    );
    if fallback.is_some() {
        let SamplingResponse::Message(message) = result.unwrap() else {
            panic!("expected the configured fallback");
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
    assert!(server.attempts.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn deployment_headers_win() {
    let mut server = Box::pin(gateway(
        "litellm_settings: {default_mcp_sampling_model: sample}\ngeneral_settings: {forward_client_headers_to_llm_api: true}",
    )).await;
    configure_deployment_headers(&server.state);
    let headers = [
        ("x-tenant".to_owned(), SecretString::from("caller")),
        ("x-trace-id".to_owned(), SecretString::from("forwarded")),
    ];
    let result = server.sample(&headers).await.unwrap();
    assert!(matches!(result, SamplingResponse::Message(_)));
    let sent = server.attempts.try_recv().unwrap();
    assert_eq!(sent.headers["x-tenant"], "configured");
    assert_eq!(sent.headers["x-trace-id"], "forwarded");
    assert!(!sent.body.contains("x-tenant"));
    server.stop().await;
}

fn configure_deployment_headers(state: &ServerState) {
    let router = state.shared.router.get().unwrap();
    let mut live = router
        .catalog
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let deployment = Arc::make_mut(&mut live)
        .models
        .iter_mut()
        .find(|row| row.model_name == "sample")
        .unwrap();
    let extra = serde_json::from_str::<Json>(r#"{"x-tenant":"configured"}"#).unwrap();
    deployment
        .litellm_params
        .insert("extra_headers".to_owned(), extra);
}

const KEY_ALIAS: &str = r#"{"api_key":"sk-sampling","aliases":{"public":"sample"}}"#;
const TEAM_THEN_KEY_ALIAS: &str = r#"{"api_key":"sk-sampling","team_model_aliases":{"public":"limited"},"aliases":{"limited":"sample"}}"#;

#[rstest]
#[case::target_only(KEY_ALIAS, "sample", None)]
#[case::source_only(KEY_ALIAS, "public", Some("mcp-trace"))]
#[case::team_then_key(TEAM_THEN_KEY_ALIAS, "public", Some("mcp-trace"))]
#[tokio::test]
async fn forwarding_before_key_alias(
    #[case] key: &str,
    #[case] grant: &str,
    #[case] expected: Option<&str>,
) {
    let extra = format!(
        "litellm_settings:
  default_mcp_sampling_model: public
  model_group_settings:
    forward_client_headers_to_llm_api: [{grant}]
general_settings:
  forward_client_headers_to_llm_api: false"
    );
    let mut server = Box::pin(gateway(&extra)).await;
    let fields = serde_json::from_str(key).unwrap();
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let headers = [("x-trace-id".to_owned(), SecretString::from("mcp-trace"))];
    let callbacks = handlers(&server.state, Some(&caller), &headers).await;
    let result = callbacks
        .sampling
        .unwrap()
        .respond(sampling())
        .await
        .unwrap();
    assert!(matches!(result, SamplingResponse::Message(_)));
    let sent = server.attempts.try_recv().unwrap();
    assert_eq!(sent.path, "/sample/v1/chat/completions");
    let trace = sent
        .headers
        .get("x-trace-id")
        .map(|value| value.to_str().unwrap());
    assert_eq!(trace, expected);
    assert!(!sent.body.contains("mcp-trace"));
    assert!(server.attempts.is_empty());
    server.stop().await;
}

#[rstest]
#[case::forward("true", "null", true)]
#[case::disabled("false", "null", false)]
#[case::listed("false", "[limited]", true)]
#[case::unlisted("false", "[sample]", false)]
#[case::empty_list("null", "[]", true)]
#[case::wildcard("null", "['lim*']", true)]
#[case::global_unlisted("true", "[sample]", true)]
#[case::global_listed("true", "[limited]", true)]
#[case::unset("null", "null", false)]
#[case::only_listed("null", "[limited]", true)]
#[case::only_unlisted("null", "[sample]", false)]
#[case::off_empty("false", "[]", true)]
#[case::off_pattern("false", "['lim*']", true)]
#[case::on_empty("true", "[]", true)]
#[case::on_pattern("true", "['lim*']", true)]
#[case::access_group("false", "[premium]", true)]
#[case::fallback_group_only("false", "[basic]", false)]
#[tokio::test]
async fn trace_header(#[case] global: &str, #[case] groups: &str, #[case] forward: bool) {
    let extra = format!(
        "litellm_settings:
  default_mcp_sampling_model: limited
  model_group_settings:
    forward_client_headers_to_llm_api: {groups}
general_settings:
  litellm_key_header_name: X-Proxy-Key
  forward_client_headers_to_llm_api: {global}"
    );
    let mut server = Box::pin(gateway(&extra)).await;
    let headers = [
        ("X-Trace-Id", "mcp-trace"),
        ("Anthropic-Beta", "mcp-beta"),
        ("Anthropic-Beta-Feature", "mcp-feature"),
        ("X-Stainless-Lang", "blocked"),
        ("Authorization", "blocked"),
        ("X-LiteLLM-Api-Key", "blocked"),
        ("X-Proxy-Key", "blocked"),
        ("X-Api-Key", "blocked"),
        ("X-Goog-Api-Key", "blocked"),
        ("X-MCP-Docs-Auth", "blocked"),
        ("Cookie", "blocked"),
    ]
    .map(|(name, value)| (name.to_owned(), SecretString::from(value)));
    let result = server.sample(&headers).await.unwrap();
    assert!(matches!(result, SamplingResponse::Message(_)));
    let initial = server.attempts.try_recv().unwrap();
    let fallback = server.attempts.try_recv().unwrap();
    assert_eq!(initial.path, "/limited/v1/chat/completions");
    assert_eq!(fallback.path, "/sample/v1/chat/completions");
    check_headers(&initial, forward);
    check_headers(&fallback, forward);
    assert!(server.attempts.is_empty());
    server.stop().await;
}

fn check_headers(sent: &Attempt, forward: bool) {
    let header = |name: &str| sent.headers.get(name).map(|value| value.to_str().unwrap());
    assert_eq!(header("x-trace-id"), forward.then_some("mcp-trace"));
    assert_eq!(header("anthropic-beta"), forward.then_some("mcp-beta"));
    assert_eq!(
        header("anthropic-beta-feature"),
        forward.then_some("mcp-feature")
    );
    assert!(sent.headers.values().all(|value| value != "blocked"));
    assert!(!sent.body.contains("mcp-trace"));
    assert!(!sent.body.contains("mcp-beta"));
    assert!(!sent.body.contains("mcp-feature"));
    assert!(!sent.body.contains("blocked"));
}

#[rstest]
#[case::caller_deadline("slow", "0.2", 0)]
#[case::early_provider_408("timeout", "30", 1)]
#[tokio::test]
async fn sampling_timeout_failures(#[case] model: &str, #[case] seconds: &str, #[case] count: i64) {
    let settings = format!("litellm_settings: {{default_mcp_sampling_model: {model}}}");
    let mut server = Box::pin(gateway(&settings)).await;
    let mut failures = observe_failures(&server.state);
    let headers = [("x-litellm-timeout".to_owned(), SecretString::from(seconds))];
    let result = server.sample(&headers).await.unwrap();
    assert!(matches!(result, SamplingResponse::Error(_)), "{result:?}");
    assert_eq!(
        server.attempts.try_recv().unwrap().path,
        format!("/{model}/v1/chat/completions")
    );
    drain_tasks(&server.state).await;
    let event = failures.try_recv().unwrap();
    assert!(failures.is_empty());
    let info = event.payload.error_information.as_ref().unwrap();
    assert_eq!(info.error_code.as_ref().unwrap().as_deref(), Some("408"));
    if model == "slow" {
        let elapsed = event
            .payload
            .end_time
            .checked_sub(event.payload.start_time)
            .unwrap();
        assert!(
            elapsed >= Decimal::new(1, 1),
            "logged latency was {elapsed}"
        );
    }
    let counters = &server.state.token_limits.as_ref().unwrap().counters;
    assert_eq!(counters.failures_for_minute(model), count);
    server.stop().await;
}
