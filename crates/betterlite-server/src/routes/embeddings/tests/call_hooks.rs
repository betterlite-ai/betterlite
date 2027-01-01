use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;

use rstest::rstest;
use tower::ServiceExt as _;

use super::EMBEDDING_ANSWER;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::tests::{assert_generated_id, exchanged, json, posted};
use crate::routes::embeddings::tests::router_logging_calls::routed_app;

const EMBEDDING_MODEL: &str = "openai/text-embedding-3-small";

// the embeddings handler raises through _handle_llm_api_exception, so a step failure keeps the ProxyException's fields
#[tokio::test]
async fn an_embedding_step_failure_answers_through_the_handler() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    let request = posted("/v1/embeddings", r#"{"model":7,"input":"hi"}"#);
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
    assert_generated_id(&exchange.headers);
    assert!(exchange.sent.is_empty(), "{}", exchange.sent);
    assert!(test.hooks.calls().during.is_empty());
}

// an HTTPException from a hook answers its detail, the type its status stands for and a null param
#[tokio::test]
async fn an_embedding_during_call_refusal_answers_through_the_handler() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    test.hooks.set_during(Err(ProxyHookError::Http {
        status: 403,
        detail: String::from("moderation refused"),
    }));
    let request = posted("/v1/embeddings", r#"{"model":"routed","input":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "moderation refused");
    assert_eq!(body["error"]["type"], "permission_error");
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(exchange.headers["x-litellm-call-id"], "client-call");
    assert_eq!(test.hooks.calls().successes, 0);
}

#[tokio::test]
async fn an_embedding_post_call_refusal_answers_through_the_handler() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    test.hooks.set_success(Err(ProxyHookError::RejectedRequest {
        message: String::from("no"),
        model: String::from("routed"),
    }));
    let request = posted("/v1/embeddings", r#"{"model":"routed","input":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(
        body["error"]["message"],
        "litellm.BadRequestError: litellm.RejectedRequestError: no"
    );
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], JsonValue::Null);
}

#[tokio::test]
async fn embedding_answer_is_the_post_call_body_with_the_hook_headers() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, test) = routed_app(EMBEDDING_MODEL, upstream.address, "").await;
    test.hooks
        .set_success(Ok(json!({"object": "list", "data": [], "model": "hooked"})));
    test.hooks.set_headers(BTreeMap::from([(
        String::from("x-hook"),
        String::from("checked"),
    )]));
    let request = posted("/v1/embeddings", r#"{"model":"routed","input":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(
        body,
        json!({"object": "list", "data": [], "model": "routed"})
    );
    assert_eq!(exchange.headers["x-hook"], "checked");
    let calls = test.hooks.calls();
    assert_eq!(
        calls.during,
        vec![HookCallType::Known(CallType::Aembedding)]
    );
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    assert!(exchange.sent.contains(r#""hi""#), "{}", exchange.sent);
}

#[rstest]
#[case::body("/embeddings", "asked")]
#[case::engine("/engines/asked/embeddings", "body-model")]
#[case::deployment("/openai/deployments/asked/embeddings", "body-model")]
#[tokio::test]
async fn embed_routes_on_the_step_model(#[case] path: &str, #[case] model: &str) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let extra = "litellm_settings:
  model_alias_map:
    asked: routed
";
    let (app, _state, _test) = routed_app(EMBEDDING_MODEL, upstream.address, extra).await;
    let body = format!(r#"{{"model":"{model}","input":"hi","metadata":{{}}}}"#);
    let exchange = exchanged(app, posted(path, &body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let posted_body: JsonValue = serde_json::from_str(&exchange.sent).unwrap();
    assert_eq!(posted_body["model"], "text-embedding-3-small");
    assert!(posted_body.get("metadata").is_none());
    let received: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(received["model"], model);
}

#[rstest]
#[case::versioned("/v1/embeddings?api-version=2024-10-21")]
#[case::deployment("/openai/deployments/org/model/embeddings?api-version=2024-10-21")]
#[tokio::test]
async fn azure_uses_query_api_version(#[case] path: &str) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app(
        "azure/embed-up",
        upstream.address,
        "      api_version: '2024-06-01'\nlitellm_settings:\n  model_alias_map: {org/model: routed}\n",
    )
    .await;
    let request = posted(path, r#"{"model":"routed","input":"hello"}"#);
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    assert!(
        sent.line.contains("/embeddings?api-version=2024-10-21 "),
        "{}",
        sent.line
    );
    assert!(!sent.body.contains("api_version"), "{}", sent.body);
}
