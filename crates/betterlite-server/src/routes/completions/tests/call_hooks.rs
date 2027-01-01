use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::text_completion_request::CompletionRequest;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tower::ServiceExt as _;

use super::{ANSWER, CHAT_ANSWER, CHAT_STREAM, STREAM};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::guardrails::callback_caps::errors::{ModifiedResponseError, ProxyHookError};
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::routes::chat::call_hooks::failure::{RaisedAt, clause_step_exception, hook_exception};
use crate::routes::chat::call_hooks::tests::{assert_generated_id, exchanged, json, posted};
use crate::routes::completions::error::{internal_failure, pre_call_failure};
use crate::routes::completions::options::chat_input;
use crate::routes::embeddings::tests::router_logging_calls::routed_app;

const TEXT_MODEL: &str = "openai/gpt-3.5-turbo-instruct";

fn hook_headers() -> BTreeMap<String, String> {
    BTreeMap::from([(String::from("x-hook"), String::from("checked"))])
}

#[tokio::test]
async fn completion_answer_is_the_post_call_body_with_the_hook_headers() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"id": "hooked", "object": "text_completion"})));
    test.hooks.set_headers(hook_headers());
    let request = posted("/v1/completions", r#"{"model":"routed","prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body, json!({"id": "hooked", "object": "text_completion"}));
    assert_eq!(exchange.headers["x-hook"], "checked");
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::AtextCompletion)]
    );
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    assert!(
        exchange.sent.contains(r#""prompt":"hi""#),
        "{}",
        exchange.sent
    );
}

#[tokio::test]
async fn completion_stream_sends_the_hook_headers_before_the_body() {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks.set_headers(hook_headers());
    let body = r#"{"model":"routed","prompt":"hi","stream":true}"#;
    let exchange = exchanged(app, posted("/v1/completions", body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(exchange.headers["x-hook"], "checked");
    assert!(exchange.body.contains(" hello"), "{}", exchange.body);
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::AtextCompletion)]
    );
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.successes, 0);
}

// LiteLLM's except clause reads a status_code a ProxyException lacks and answers 500; the step's 400 is kept (docs/deviations/B8803.yaml)
#[tokio::test]
async fn a_completion_step_failure_keeps_its_status() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    let request = posted("/v1/completions", r#"{"model":7,"prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "'model' must be a string.");
    assert_eq!(body["error"]["param"], "model");
    assert_eq!(body["error"]["code"], "400");
    assert_generated_id(&exchange.headers);
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    assert!(test.hooks.calls().during.is_empty());
}

#[tokio::test]
async fn a_completion_during_call_refusal_answers_the_except_clause() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks.set_during(Err(ProxyHookError::Http {
        status: 403,
        detail: String::from("moderation refused"),
    }));
    let request = posted("/v1/completions", r#"{"model":"routed","prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "403: moderation refused");
    assert_eq!(body["error"]["type"], "None");
    assert_eq!(body["error"]["param"], "None");
    assert_eq!(exchange.headers["x-litellm-call-id"], "client-call");
    assert_eq!(test.hooks.calls().successes, 0);
}

fn modified() -> ProxyHookError {
    ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
        message: String::from("blocked text"),
        model: String::from("guarded-model"),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: Some(
            json!({"usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}),
        ),
    }))
}

const REJECTED_TEXT: &str = "litellm.BadRequestError: litellm.RejectedRequestError: rejected text";

fn rejected() -> ProxyHookError {
    ProxyHookError::RejectedRequest {
        message: String::from("rejected text"),
        model: String::from("routed"),
    }
}

// the completion handler's guardrail branches answer the block as a completion, not an error
#[rstest]
#[case::modified_answer(modified(), false, 200, Some("guarded-model"), 5)]
#[case::rejected_answer(rejected(), false, 200, None, 0)]
#[case::modified_stream(modified(), true, 200, Some("guarded-model"), 5)]
#[case::rejected_stream(rejected(), true, 400, None, 0)]
#[tokio::test]
async fn a_guardrail_block_answers_as_a_completion(
    #[case] block: ProxyHookError,
    #[case] stream: bool,
    #[case] status: u16,
    #[case] model: Option<&str>,
    #[case] total_tokens: u64,
) {
    // RejectedRequestError prefixes its message, and the branch answers e.message
    let said = if model.is_some() {
        "blocked text"
    } else {
        REJECTED_TEXT
    };
    let answer = if stream {
        reply("200 OK", &[("content-type", "text/event-stream")], STREAM)
    } else {
        reply("200 OK", &[("content-type", "application/json")], ANSWER)
    };
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks.set_during(Err(block));
    let body = format!(r#"{{"model":"routed","prompt":"hi","stream":{stream}}}"#);
    let exchange = exchanged(app, posted("/v1/completions", &body), upstream).await;
    assert_eq!(exchange.status.as_u16(), status, "{}", exchange.body);
    let answered = match exchange.body.strip_prefix("data: ") {
        Some(framed) => {
            assert!(framed.ends_with("data: [DONE]\n\n"), "{framed}");
            framed.lines().next().unwrap().to_owned()
        }
        None => exchange.body.clone(),
    };
    let completion: JsonValue = serde_json::from_str(&answered).unwrap();
    assert_eq!(completion["object"], "text_completion");
    assert!(completion["id"].as_str().unwrap().starts_with("chatcmpl-"));
    assert_eq!(completion["choices"][0]["text"], said, "{completion}");
    assert_eq!(completion["model"].as_str(), model);
    assert_eq!(completion["usage"]["total_tokens"], total_tokens);
    assert_eq!(test.hooks.calls().successes, 0);
}

#[tokio::test]
async fn a_post_call_block_answers_as_a_completion() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    test.hooks.set_success(Err(modified()));
    let request = posted("/v1/completions", r#"{"model":"routed","prompt":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let completion: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(completion["choices"][0]["text"], "blocked text");
    assert_eq!(completion["usage"]["total_tokens"], 5_u64);
    assert_eq!(test.hooks.calls().headers, 0);
}

#[test]
fn a_completion_step_http_failure_answers_str_of_the_exception() {
    let failure = PreCallFailure::Http {
        status: 403,
        detail: json!("denied"),
    };
    let raised = clause_step_exception(failure);
    assert_eq!(raised.message, "403: denied");
    assert_eq!(raised.error_type, "None");
    assert_eq!(raised.param.as_deref(), Some("None"));
    assert_eq!(raised.code, "403");
}

fn raised_conflict() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("taken"),
        error_type: String::from("conflict"),
        param: Some(String::from("model")),
        code: ExceptionCode::Status(409),
        headers: BTreeMap::from([(String::from("x-kept"), String::from("1"))]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[test]
fn a_completion_step_proxy_exception_goes_out_as_raised() {
    let failure = PreCallFailure::Proxy(Box::new(raised_conflict()));
    assert_eq!(clause_step_exception(failure), raised_conflict());
}

#[test]
fn a_completion_step_rate_limit_answers_429() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: json!("slow down"),
        headers: Some(BTreeMap::from([(String::from("retry-after"), json!("2"))])),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .unwrap();
    let step = PreCallFailure::RateLimited(Box::new(limited));
    let raised = clause_step_exception(step.clone());
    assert_eq!(raised.code, "429");
    // the failure hook is handed the same ProxyException the clause raises
    let handed = ProxyHookError::from(&LlmApiFailure::from(step));
    assert_eq!(handed, ProxyHookError::Proxy(Box::new(raised)));
}

// post_call_failure_hook is handed an HTTPException with its detail text and a ProxyException as raised
#[rstest]
#[case::http_text(
    PreCallFailure::Http { status: 403, detail: json!("denied") },
    ProxyHookError::Http { status: 403, detail: String::from("denied") }
)]
#[case::http_error_object(
    PreCallFailure::Http { status: 401, detail: json!({"error": "no key"}) },
    ProxyHookError::Http { status: 401, detail: String::from("no key") }
)]
#[case::proxy(
    PreCallFailure::Proxy(Box::new(raised_conflict())),
    ProxyHookError::Proxy(Box::new(raised_conflict()))
)]
fn a_completion_step_failure_reaches_the_failure_hook_as_its_exception(
    #[case] step: PreCallFailure,
    #[case] expected: ProxyHookError,
) {
    assert_eq!(ProxyHookError::from(&LlmApiFailure::from(step)), expected);
}

#[rstest]
#[case::http(ProxyHookError::Http { status: 422, detail: String::from("bad") }, "422", "422: bad")]
#[case::guardrail(
    ProxyHookError::GuardrailRaised {
        message: String::from("blocked"),
        guardrail_name: None,
        status: 403,
        blocked_content: true,
    },
    "403",
    "blocked"
)]
#[case::rejected(rejected(), "400", REJECTED_TEXT)]
#[case::other(ProxyHookError::Other(String::from("broken")), "500", "broken")]
fn completion_hook_errors_answer_the_except_clause(
    #[case] error: ProxyHookError,
    #[case] code: &str,
    #[case] message: &str,
) {
    let raised = hook_exception(error, RaisedAt::Clause);
    assert_eq!(raised.code, code);
    assert_eq!(raised.message, message);
    assert_eq!(raised.error_type, "None");
    assert_eq!(raised.param.as_deref(), Some("None"));
}

#[test]
fn a_raised_proxy_exception_keeps_its_fields_through_the_except_clause() {
    let raised = hook_exception(
        ProxyHookError::Proxy(Box::new(raised_conflict())),
        RaisedAt::Clause,
    );
    assert_eq!(raised, raised_conflict());
}

#[tokio::test]
async fn internal_failure_answers_500_with_its_message() {
    let response = internal_failure("the hooks could not start", "call-7", true);
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(response.headers()["x-litellm-call-id"], "call-7");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["message"], "the hooks could not start");
    assert_eq!(body["error"]["type"], "internal_server_error");
    assert_eq!(body["error"]["litellm_call_id"], "call-7");
}

#[tokio::test]
async fn failed_step_uses_recorded_id() {
    let error = PreCallError {
        failure: PreCallFailure::Proxy(Box::new(raised_conflict())),
        data: serde_json::from_value(json!({"litellm_call_id": "step-id"})).unwrap(),
    };
    let response = pre_call_failure(error, true);
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(response.headers()["x-litellm-call-id"], "step-id");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["litellm_call_id"], "step-id");
    assert_eq!(body["error"]["type"], "conflict");
    assert_eq!(body["error"]["param"], "model");
    assert_eq!(body["error"]["code"], "409");
}

#[rstest]
#[case::body("/completions", "asked")]
#[case::engine("/engines/asked/completions", "body-model")]
#[case::deployment("/openai/deployments/asked/completions", "body-model")]
#[tokio::test]
async fn text_routes_on_the_step_model(#[case] path: &str, #[case] model: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let extra = "litellm_settings:
  model_alias_map:
    asked: routed
";
    let (app, _state, _test) = routed_app(TEXT_MODEL, upstream.address, extra).await;
    let body = format!(r#"{{"model":"{model}","prompt":"hi"}}"#);
    let exchange = exchanged(app, posted(path, &body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let posted_body: JsonValue = serde_json::from_str(&exchange.sent).unwrap();
    assert_eq!(posted_body["model"], "gpt-3.5-turbo-instruct");
    let received: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(received["model"], model);
}

#[tokio::test]
async fn text_accepts_intake_options() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app(TEXT_MODEL, upstream.address, "").await;
    let mut request = posted(
        "/v1/completions?api-version=2024-10-21",
        r#"{"model":"routed","prompt":"hi","drop_params":true,"reasoning_effort":"low","extra_headers":{"x-demo":"kept"}}"#,
    );
    request
        .headers_mut()
        .insert("cache-control", "s-maxage=45".parse().unwrap());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    assert!(sent.head.to_lowercase().contains("x-demo: kept"));
    let fields: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert!(fields.get("ttl").is_none());
    assert!(fields.get("drop_params").is_none());
    assert!(fields.get("api_version").is_none());
    assert!(fields.get("reasoning_effort").is_none());
    assert_eq!(fields["prompt"], "hi");
}

const GLOBAL_DROP: &str = "litellm_settings: {drop_params: true}\n";
const DEPLOYMENT_DROP: &str = "      drop_params: true\n";

#[rstest]
#[case::global(GLOBAL_DROP, "")]
#[case::deployment(DEPLOYMENT_DROP, "")]
#[case::global_over_false(GLOBAL_DROP, r#","drop_params":false"#)]
#[case::inherit_on_null(DEPLOYMENT_DROP, r#","drop_params":null"#)]
#[tokio::test]
async fn text_uses_configured_drop(#[case] config: &str, #[case] flag: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app(TEXT_MODEL, upstream.address, config).await;
    let body = format!(r#"{{"model":"routed","prompt":"hi","reasoning_effort":"low"{flag}}}"#);
    let exchange = exchanged(app, posted("/v1/completions", &body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let sent: JsonValue = serde_json::from_str(&exchange.sent).unwrap();
    assert_eq!(sent["prompt"], "hi");
    assert!(sent.get("reasoning_effort").is_none());
    assert!(sent.get("drop_params").is_none());
}

#[rstest]
#[case::buffered(false, "application/json", CHAT_ANSWER)]
#[case::streamed(true, "text/event-stream", CHAT_STREAM)]
#[tokio::test]
async fn azure_text_uses_query_version(
    #[case] stream: bool,
    #[case] content_type: &str,
    #[case] body: &str,
) {
    let answer = reply("200 OK", &[("content-type", content_type)], body);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app(
        "azure/chat-up",
        upstream.address,
        "litellm_settings:\n  api_version: '2024-06-01'\n",
    )
    .await;
    let input = format!(
        r#"{{"model":"routed","prompt":"hi","stream":{stream},"extra_headers":{{"x-bridge":"forwarded"}}}}"#
    );
    let request = posted("/v1/completions?api-version=2024-10-21", &input);
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line
            .contains("/chat/completions?api-version=2024-10-21 "),
        "{}",
        sent.line
    );
    assert!(sent.head.to_lowercase().contains("x-bridge: forwarded"));
    let fields: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert!(fields.get("api_version").is_none());
    assert!(fields.get("extra_headers").is_none());
    assert_eq!(fields["stream"], stream);
}

#[rstest]
#[case::drop(true, StatusCode::OK)]
#[case::reject(false, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn bridge_honors_drop_params(#[case] drop_params: bool, #[case] expected: StatusCode) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        CHAT_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app("openai/gpt-4", upstream.address, "").await;
    let body = format!(
        r#"{{"model":"routed","prompt":"hi","drop_params":{drop_params},"response_format":{{"type":"json_object"}}}}"#
    );
    let exchange = exchanged(app, posted("/v1/completions", &body), upstream).await;
    assert_eq!(exchange.status, expected, "{}", exchange.body);
    if drop_params {
        let sent: JsonValue = serde_json::from_str(&exchange.sent).unwrap();
        assert_eq!(sent["messages"][0]["content"], "hi");
        assert!(sent.get("response_format").is_none());
        assert!(sent.get("drop_params").is_none());
    } else {
        assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    }
}

#[rstest]
#[case::explicit_false(
    DEPLOYMENT_DROP,
    r#"{"model":"routed","prompt":"hi","drop_params":false,"reasoning_effort":"low"}"#
)]
#[case::unset("", r#"{"model":"routed","prompt":"hi","reasoning_effort":"low"}"#)]
#[case::invalid_type(
    "",
    r#"{"model":"routed","prompt":"hi","drop_params":true,"max_tokens":"wrong"}"#
)]
#[case::invalid_flag(
    GLOBAL_DROP,
    r#"{"model":"routed","prompt":"hi","drop_params":"wrong"}"#
)]
#[tokio::test]
async fn text_validates_before_send(#[case] config: &str, #[case] body: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app(TEXT_MODEL, upstream.address, config).await;
    let exchange = exchanged(app, posted("/v1/completions", body), upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
}

#[test]
fn bridge_keeps_intake_fields() {
    let request: CompletionRequest = serde_json::from_str(
        r#"{"model":"routed","prompt":"hi","ttl":"45","drop_params":false,"api_version":"v1","extra_headers":{"x-client":"yes","Cookie":"credential-sentinel"},"private":"ignored"}"#,
    )
    .unwrap();
    let chat = chat_input(&request, "openai", None).unwrap();
    assert_eq!(chat.passthrough["ttl"], "45");
    assert_eq!(chat.passthrough["drop_params"], JsonValue::Bool(false));
    assert_eq!(chat.passthrough["api_version"], "v1");
    let protected = chat.text_headers.as_deref().unwrap();
    assert_eq!(protected.merged.len(), 2);
    assert_eq!(protected.merged["x-client"].0.expose_secret(), "yes");
    assert_eq!(
        protected.merged["Cookie"].0.expose_secret(),
        "credential-sentinel"
    );
    assert!(!chat.passthrough.contains_key("extra_headers"));
    assert!(!chat.passthrough.contains_key("headers"));
    let encoded = serde_json::to_string(&chat).unwrap().to_ascii_lowercase();
    assert!(!encoded.contains("headers"));
    assert!(!encoded.contains("x-client"));
    assert!(!encoded.contains("cookie"));
    assert!(!encoded.contains("credential-sentinel"));
    assert!(!chat.passthrough.contains_key("private"));
}

#[rstest]
#[case::global(
    false,
    "application/json",
    CHAT_ANSWER,
    "general_settings: {forward_client_headers_to_llm_api: true}\n"
)]
#[case::group(
    true,
    "text/event-stream",
    CHAT_STREAM,
    "litellm_settings:\n  model_group_settings:\n    forward_client_headers_to_llm_api: [routed]\n"
)]
#[tokio::test]
async fn private_text_headers(
    #[case] stream: bool,
    #[case] mime: &str,
    #[case] reply_body: &str,
    #[case] config: &str,
) {
    let upstream = serve(
        reply("200 OK", &[("content-type", mime)], reply_body),
        Duration::ZERO,
    )
    .unwrap();
    let (app, _state, _test) = hooked_app("openai/gpt-4", upstream.address, config).await;
    let input = r#"{"model":"routed","prompt":"hi","stream":STREAM,"session_id":"session-123","provider_affinity_header":"x-session","extra_headers":{"x-scope":"extra","X-Scope":"second","x-extra":"winner","Cookie":"credential-sentinel"},"provider_specific_header":[{"custom_llm_provider":"mistral, openai","extra_headers":{"x-scope":"first"}},{"custom_llm_provider":"openai","extra_headers":{"x-scope":"last"}},{"custom_llm_provider":"mistral","extra_headers":{"x-scope":"wrong"}}]}"#.replace("STREAM", &stream.to_string());
    let mut request = posted("/v1/completions", &input);
    let forwarded = [
        "x-trace",
        "x-stainless-lang",
        "anthropic-beta",
        "x-scope",
        "x-extra",
    ]
    .map(|name| {
        (
            HeaderName::from_static(name),
            HeaderValue::from_static("forwarded"),
        )
    });
    request.headers_mut().extend(forwarded);
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = upstream.finish().unwrap();
    check_private_request(&sent.head, &sent.body);
}

fn check_private_request(raw: &str, body: &str) {
    let head = raw.to_ascii_lowercase();
    assert!(head.contains("x-trace: forwarded"));
    assert!(head.contains("anthropic-beta: forwarded"));
    assert!(head.contains("x-extra: winner"));
    assert!(head.contains("x-session: session-123"));
    assert!(head.contains("cookie: credential-sentinel"));
    assert!(!head.contains("x-stainless-lang: forwarded"));
    let scopes: Vec<_> = head
        .lines()
        .filter_map(|line| line.strip_prefix("x-scope: "))
        .collect();
    assert_eq!(scopes, ["last", "second"]);
    let json = body.to_ascii_lowercase();
    assert!(!json.contains("cookie"));
    assert!(!json.contains("credential-sentinel"));
    assert!(!json.contains("extra_headers"));
    assert!(!json.contains("provider_specific_header"));
}

#[rstest]
#[case::configured("x-session", "configured")]
#[case::generated("x-other", "generated")]
#[tokio::test]
async fn azure_affinity_uses_configured_headers(#[case] affinity: &str, #[case] expected: &str) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        CHAT_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let config = "litellm_settings:\n  api_version: '2024-06-01'\n  headers: {X-Session: configured, x-tenant: global}\n";
    let (app, _state, _test) = hooked_app("azure/chat-up", upstream.address, config).await;
    let input = format!(
        r#"{{"model":"routed","prompt":"hi","session_id":"generated","provider_affinity_header":"{affinity}"}}"#
    );
    let response = app
        .oneshot(posted("/v1/completions", &input))
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let head = upstream.finish().unwrap().head.to_ascii_lowercase();
    assert!(head.contains("x-tenant: global"));
    assert!(head.contains("x-session: configured"));
    let values: Vec<_> = head
        .lines()
        .filter_map(|line| line.split_once(": "))
        .filter_map(|(name, value)| (name == affinity).then_some(value))
        .collect();
    assert_eq!(values, [expected]);
}

#[tokio::test]
async fn invalid_azure_text_header_name_is_a_client_error() {
    let (app, _state, _test) = hooked_app(
        "azure/chat-up",
        "127.0.0.1:1".parse().unwrap(),
        "litellm_settings:\n  api_version: '2024-06-01'\n",
    )
    .await;
    let body = r#"{"model":"routed","prompt":"hi","extra_headers":{"bad name":"blocked"}}"#;
    let response = app.oneshot(posted("/v1/completions", body)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    assert!(!str::from_utf8(&bytes).unwrap().contains("blocked"));
}
