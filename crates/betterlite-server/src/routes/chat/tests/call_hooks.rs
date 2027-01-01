use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use futures_util::future::BoxFuture;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt as _;

use crate::guardrails::callback_caps::traits::{ProxyCallback, ProxyCallbackSource};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;

use super::ANSWER;
use super::upstream::provider;
use crate::guardrails::callback_caps::errors::{ModifiedResponseError, ProxyHookError};
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, json, posted};

pub(super) const STREAM: &str = concat!(
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"good"},"finish_reason":null}]}"#,
    "\n\n",
    r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"content":"bye"},"finish_reason":"stop"}]}"#,
    "\n\n",
    "data: [DONE]\n\n"
);

const ASKED: &str = r#"{"model":"routed","messages":[{"role":"user","content":"hi"}]}"#;
pub(super) const ASKED_STREAM: &str =
    r#"{"model":"routed","messages":[{"role":"user","content":"hi"}],"stream":true}"#;

fn hook_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("x-hook"), String::from("checked")),
        (String::from("x-litellm-call-id"), String::from("hooked-id")),
    ])
}

#[tokio::test]
async fn chat_answer_is_the_post_call_body_with_the_hook_headers() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"id": "hooked", "object": "chat.completion"})));
    test.hooks.set_headers(hook_headers());
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body, json!({"id": "hooked", "object": "chat.completion"}));
    assert_eq!(exchange.headers["x-hook"], "checked");
    // the headers hook's answer goes over the route's own call id header
    assert_eq!(exchange.headers["x-litellm-call-id"], "hooked-id");
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Acompletion)]
    );
    assert_eq!(calls.successes, 1);
    assert!(
        exchange.sent.contains(r#""content":"hi""#),
        "{}",
        exchange.sent
    );
}

#[tokio::test]
async fn chat_stream_sends_the_hook_headers_before_the_body() {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks.set_headers(hook_headers());
    let request = posted("/v1/chat/completions", ASKED_STREAM);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(exchange.headers["x-hook"], "checked");
    assert_eq!(exchange.headers["x-litellm-call-id"], "hooked-id");
    assert!(
        exchange.body.contains(r#""content":"good""#),
        "{}",
        exchange.body
    );
    assert!(
        exchange.body.ends_with("data: [DONE]\n\n"),
        "{}",
        exchange.body
    );
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Acompletion)]
    );
    assert_eq!(calls.headers, 1);
}

// Every callback lookup after the provider answers must see the same decision.
struct Moderation {
    answered: CancellationToken,
}

impl ProxyCallbackSource for Moderation {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        Box::pin(async {
            self.answered.cancelled().await;
            Vec::new()
        })
    }
}

#[tokio::test]
async fn a_during_call_refusal_answers_after_the_model_call() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", address, "").await;
    let refusal = ProxyHookError::Http {
        status: 403,
        detail: String::from("moderation refused the request"),
    };
    test.hooks.set_during(Err(refusal));
    let moderation = Arc::new(Moderation {
        answered: CancellationToken::new(),
    });
    add_proxy_callbacks(&test.logging, Arc::<Moderation>::clone(&moderation));
    // a loaded CI runner can take seconds before the gateway reaches the provider
    let wait = Duration::from_secs(30);
    let request = app.oneshot(posted("/v1/chat/completions", ASKED));
    let upstream = async {
        let sent = provider(listener, (200, ANSWER), Duration::ZERO, wait).await;
        assert!(sent.contains(r#""content":"hi""#), "{sent}");
        moderation.answered.cancel();
    };
    let (response, ()) = tokio::join!(timeout(wait, request), upstream);
    let refused = response.unwrap().unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(refused.into_body(), usize::MAX).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["message"], "moderation refused the request");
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

fn rejected() -> ProxyHookError {
    ProxyHookError::RejectedRequest {
        message: String::from("no"),
        model: String::from("routed"),
    }
}

const REJECTED_TEXT: &str = "litellm.BadRequestError: litellm.RejectedRequestError: no";

// chat_completion's guardrail branches answer a block as a chat completion, not an error
#[rstest]
#[case::modified(modified(), "content_filter", Some("guarded-model"), "blocked text", 5)]
#[case::rejected(rejected(), "stop", None, REJECTED_TEXT, 0)]
#[tokio::test]
async fn a_chat_guardrail_block_answers_as_a_chat_completion(
    #[case] block: ProxyHookError,
    #[case] finish_reason: &str,
    #[case] model: Option<&str>,
    #[case] text: &str,
    #[case] total_tokens: u64,
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks.set_during(Err(block));
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert!(
        body["id"].as_str().unwrap().starts_with("chatcmpl-"),
        "{body}"
    );
    assert_eq!(body["model"].as_str(), model);
    assert_eq!(body["system_fingerprint"], JsonValue::Null);
    let choice = &body["choices"][0];
    assert_eq!(choice["finish_reason"], finish_reason);
    assert_eq!(choice["index"], 0_u64);
    assert_eq!(choice["message"]["content"], text);
    assert_eq!(choice["message"]["role"], "assistant");
    assert_eq!(body["usage"]["total_tokens"], total_tokens);
    // a zero usage is litellm.Usage(), which dumps its token details as null
    assert_eq!(
        body["usage"].get("prompt_tokens_details").is_some(),
        total_tokens == 0_u64
    );
    assert_eq!(test.hooks.calls().successes, 0);
}

// the stream branches send the text, an empty delta that finishes with stop, and [DONE]
#[rstest]
#[case::modified(modified(), 200, "guarded-model", "blocked text")]
#[case::rejected(rejected(), 400, "routed", REJECTED_TEXT)]
#[tokio::test]
async fn a_chat_guardrail_block_streams_the_text_then_stop(
    #[case] block: ProxyHookError,
    #[case] status: u16,
    #[case] model: &str,
    #[case] text: &str,
) {
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], STREAM);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks.set_during(Err(block));
    let request = posted("/v1/chat/completions", ASKED_STREAM);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status.as_u16(), status, "{}", exchange.body);
    assert_eq!(
        exchange.headers["content-type"],
        "text/event-stream; charset=utf-8"
    );
    let frames: Vec<&str> = exchange.body.split_terminator("\n\n").collect();
    assert_eq!(frames.len(), 3, "{}", exchange.body);
    assert_eq!(frames[2], "data: [DONE]");
    let chunks: Vec<JsonValue> = frames[..2]
        .iter()
        .map(|frame| serde_json::from_str(frame.strip_prefix("data: ").unwrap()).unwrap())
        .collect();
    assert_eq!(chunks[0]["id"], chunks[1]["id"]);
    assert_eq!(chunks[0]["object"], "chat.completion.chunk");
    assert_eq!(chunks[1]["object"], "chat.completion.chunk");
    assert_eq!(chunks[0]["model"], model);
    assert_eq!(chunks[1]["model"], model);
    let first = &chunks[0]["choices"][0];
    assert_eq!(first["index"], 0_u64);
    assert_eq!(first["delta"]["content"], text);
    assert_eq!(first["delta"]["role"], "assistant");
    assert_eq!(first.get("finish_reason"), None);
    assert_eq!(
        chunks[1]["choices"][0],
        json!({"finish_reason": "stop", "index": 0, "delta": {}})
    );
    assert_eq!(test.hooks.calls().headers, 0);
}

#[tokio::test]
async fn a_chat_post_call_block_answers_as_a_chat_completion() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks.set_success(Err(modified()));
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "blocked text");
    assert_eq!(body["choices"][0]["finish_reason"], "content_filter");
    assert_eq!(body["usage"]["total_tokens"], 5_u64);
}

#[tokio::test]
async fn a_chat_hook_error_that_is_no_block_answers_through_the_handler() {
    let answer = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = hooked_app("openai/gpt-4o-mini", upstream.address, "").await;
    test.hooks
        .set_success(Err(ProxyHookError::Other(String::from("broken"))));
    let exchange = exchanged(app, posted("/v1/chat/completions", ASKED), upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{}",
        exchange.body
    );
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert!(exchange.headers.contains_key("x-litellm-model-id"));
    assert_eq!(body["error"]["message"], "broken");
    assert_eq!(body["error"]["type"], "internal_server_error");
}
