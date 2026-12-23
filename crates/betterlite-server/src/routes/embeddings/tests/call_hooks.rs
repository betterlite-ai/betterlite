use std::collections::BTreeMap;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use rstest::rstest;
use serde_json::json;

use super::EMBEDDING_ANSWER;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallFailure;
use crate::routes::chat::call_hooks::failure::clause_hook_exception;
use crate::routes::chat::call_hooks::tests::{exchanged, hooked_app, posted};
use crate::routes::embeddings::stepped::embedding_step_exception;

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
fn an_embedding_step_http_failure_answers_str_of_the_exception() {
    let failure = PreCallFailure::Http {
        status: 403,
        detail: json!("denied"),
    };
    let raised = embedding_step_exception(failure);
    assert_eq!(raised.message, "403: denied");
    assert_eq!(raised.error_type, "None");
    assert_eq!(raised.param.as_deref(), Some("None"));
    assert_eq!(raised.code, "403");
}

#[test]
fn an_embedding_step_proxy_exception_goes_out_as_raised() {
    let failure = PreCallFailure::Proxy(Box::new(raised_conflict()));
    let raised = embedding_step_exception(failure);
    assert_eq!(raised, raised_conflict());
}

#[test]
fn an_embedding_step_rate_limit_answers_429_under_the_call_id_header_alone() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: json!("slow down"),
        headers: Some(BTreeMap::from([(String::from("retry-after"), json!("2"))])),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .unwrap();
    let raised = embedding_step_exception(PreCallFailure::RateLimited(Box::new(limited)));
    assert_eq!(raised.code, "429");
    assert!(raised.headers.is_empty(), "{:?}", raised.headers);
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
#[case::other(ProxyHookError::Other(String::from("broken")), "500", "broken")]
fn embedding_hook_errors_answer_the_except_clause(
    #[case] error: ProxyHookError,
    #[case] code: &str,
    #[case] message: &str,
) {
    let raised = clause_hook_exception(error);
    assert_eq!(raised.code, code);
    assert_eq!(raised.message, message);
    assert_eq!(raised.error_type, "None");
    assert_eq!(raised.param.as_deref(), Some("None"));
}

#[test]
fn a_raised_proxy_exception_keeps_its_fields_through_the_except_clause() {
    let raised = clause_hook_exception(ProxyHookError::Proxy(Box::new(raised_conflict())));
    assert_eq!(raised, raised_conflict());
}

#[tokio::test]
async fn an_embedding_during_call_refusal_answers_the_except_clause() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let model = "openai/text-embedding-3-small";
    let (app, _state, test) = hooked_app(model, upstream.address, "").await;
    test.hooks.set_during(Err(ProxyHookError::Http {
        status: 403,
        detail: String::from("moderation refused"),
    }));
    let request = posted("/v1/embeddings", r#"{"model":"routed","input":"hi"}"#);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    let body: JsonValue = serde_json::from_str(&exchange.body).unwrap();
    assert_eq!(body["error"]["message"], "403: moderation refused");
    assert_eq!(body["error"]["type"], "None");
    assert_eq!(exchange.headers["x-litellm-call-id"], "client-call");
    assert_eq!(test.hooks.calls().successes, 0);
}

#[tokio::test]
async fn embedding_answer_is_the_post_call_body_with_the_hook_headers() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        EMBEDDING_ANSWER,
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let model = "openai/text-embedding-3-small";
    let (app, _state, test) = hooked_app(model, upstream.address, "").await;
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
        json!({"object": "list", "data": [], "model": "hooked"})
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
