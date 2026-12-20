use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;

use super::{COLLECTION, CREATE, Fixture, ITEM, finish, provider, read, request};
use crate::api::vector_file_routes::tests::support::{proxy_failure, rate_limited_failure};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::pre_call::failure::PreCallFailure;

mod headers;

#[tokio::test]
async fn invalid_query_precedes_body() {
    let app = Fixture::refusing();
    let incoming = request(Method::GET, "/v1/evals?limit=x", r#"{"limit":1}"#);
    let response = app.send(incoming, StatusCode::UNPROCESSABLE_ENTITY).await;
    let body = read(response).await;
    assert_eq!(body["detail"][0]["type"], "int_parsing");
    assert_eq!(body["detail"][0]["loc"][1], "limit");
    assert!(app.probe.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn missing_identity_stops_early() {
    let app = Fixture::refusing();
    let unsigned = Request::post(COLLECTION).body(Body::from("{")).unwrap();
    let body = read(app.send(unsigned, StatusCode::UNAUTHORIZED).await).await;
    assert_eq!(body["error"]["type"], "auth_error");
    assert!(app.probe.seen.lock().unwrap().is_empty());
}

fn assert_failure(body: &JsonValue, status: StatusCode, kind: &str) {
    assert_eq!(body["error"]["type"], kind);
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(body["error"]["code"], status.as_str());
}

#[rstest]
#[case::create(Method::POST, COLLECTION)]
#[case::list(Method::GET, COLLECTION)]
#[case::get(Method::GET, ITEM)]
#[tokio::test]
async fn replaces_admission_errors(#[case] method: Method, #[case] uri: &str) {
    let app = Fixture::refusing();
    app.hooks.set_failure(Some(HttpException {
        status: 429,
        detail: "retry later".to_owned(),
    }));
    app.hooks.set_headers(BTreeMap::from([
        ("retry-after".to_owned(), "8".to_owned()),
        ("Set-Cookie".to_owned(), "drop".to_owned()),
    ]));
    let response = app
        .send(request(method, uri, ""), StatusCode::TOO_MANY_REQUESTS)
        .await;
    assert_eq!(response.headers()["retry-after"], "8");
    assert!(!response.headers().contains_key("set-cookie"));
    let body = read(response).await;
    assert_failure(&body, StatusCode::TOO_MANY_REQUESTS, "rate_limit_error");
    assert_eq!(body["error"]["message"], "retry later");
    let calls = app.hooks.calls();
    assert_eq!(calls.failures, 1);
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.successes, 0);
    assert!(calls.during.is_empty());
}

#[rstest]
#[case::admission(true)]
#[case::during(false)]
#[tokio::test]
async fn proxy_failure_keeps_fields(#[case] admission: bool) {
    let mut failure = proxy_failure("over budget", "budget_error", 402);
    failure.param = Some("account".to_owned());
    failure
        .headers
        .insert("x-budget".to_owned(), "none".to_owned());
    failure
        .headers
        .insert("cookie".to_owned(), "private".to_owned());
    let app = if admission {
        Fixture::build(Some(PreCallFailure::Proxy(failure)), None)
    } else {
        let fixture = Fixture::build(None, None);
        fixture
            .hooks
            .set_during(Err(ProxyHookError::Proxy(failure)));
        fixture
    };
    let response = app
        .send(request(Method::GET, ITEM, ""), StatusCode::PAYMENT_REQUIRED)
        .await;
    assert_eq!(response.headers()["x-budget"], "none");
    assert!(!response.headers().contains_key("cookie"));
    let body = read(response).await;
    assert_eq!(body["error"]["type"], "budget_error");
    assert_eq!(body["error"]["code"], "402");
    assert_eq!(body["error"]["param"], "account");
    assert_eq!(app.hooks.calls().failures, 1);
}

#[tokio::test]
async fn rate_limit_retains_detail() {
    let mut limited = rate_limited_failure("try later");
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_static("30"));
    limited.headers = Some(headers);
    let app = Fixture::build(Some(PreCallFailure::RateLimited(limited)), None);
    let response = app
        .send(
            request(Method::GET, ITEM, ""),
            StatusCode::TOO_MANY_REQUESTS,
        )
        .await;
    assert_eq!(response.headers()["retry-after"], "30");
    let body = read(response).await;
    assert_failure(&body, StatusCode::TOO_MANY_REQUESTS, "rate_limit_error");
    assert_eq!(body["error"]["message"], "try later");
}

#[tokio::test]
async fn failed_lookup_uses_handler() {
    let app = Fixture::build(None, None);
    let response = app
        .send(request(Method::GET, ITEM, ""), StatusCode::BAD_REQUEST)
        .await;
    assert_eq!(response.headers()["x-litellm-call-id"], "eval-call");
    let body = read(response).await;
    assert_failure(&body, StatusCode::BAD_REQUEST, "invalid_request_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("/evals/{eval_id}"));
    assert!(message.contains("resolved"));
    assert_eq!(body["error"]["provider_specific_fields"]["error"], message);
    assert_eq!(app.hooks.calls().failures, 1);
}

#[tokio::test]
async fn sdk_error_calls_failure_hook() {
    let (app, server) = provider("404 Not Found", r#"{"error":{"message":"missing"}}"#);
    let response = app
        .send(
            request(Method::POST, COLLECTION, CREATE),
            StatusCode::NOT_FOUND,
        )
        .await;
    assert_eq!(response.headers()["x-litellm-call-id"], "eval-call");
    assert_eq!(
        response.headers()["llm_provider-x-request-id"],
        "ev-upstream"
    );
    assert_eq!(response.headers()["llm_provider-retry-after"], "7");
    assert!(!response.headers().contains_key("retry-after"));
    assert!(!response.headers().contains_key("llm_provider-set-cookie"));
    assert_failure(
        &read(response).await,
        StatusCode::NOT_FOUND,
        "invalid_request_error",
    );
    assert_eq!(finish(server).await.line, "POST /account/v1/evals HTTP/1.1");
    assert_eq!(app.hooks.calls().failures, 1);
}

#[rstest]
#[case::base(r#"{"api_base":"http://untrusted.invalid"}"#)]
#[case::host(r#"{"extra_headers":{"Host":"untrusted.invalid"}}"#)]
#[tokio::test]
async fn destination_is_server_owned(#[case] payload: &str) {
    let app = Fixture::refusing();
    app.send(
        request(Method::GET, COLLECTION, payload),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(app.probe.seen.lock().unwrap().is_empty());
}

#[rstest]
#[case::missing(Method::POST, COLLECTION, "", "data_source_config")]
#[case::malformed(
    Method::POST,
    COLLECTION,
    r#"{"data_source_config":{},"testing_criteria":[]}"#,
    "data_source_config"
)]
#[case::limit(Method::GET, COLLECTION, r#"{"limit":"ten"}"#, "limit")]
#[case::timeout(Method::GET, ITEM, r#"{"timeout":-1}"#, "timeout")]
#[case::provider(
    Method::GET,
    ITEM,
    r#"{"custom_llm_provider":1}"#,
    "custom_llm_provider"
)]
#[case::criteria_missing(
    Method::POST,
    COLLECTION,
    r#"{"data_source_config":{"type":"logs"}}"#,
    "testing_criteria"
)]
#[case::nested_grader(
    Method::POST,
    COLLECTION,
    r#"{"data_source_config":{"type":"logs"},"testing_criteria":[{"type":"custom"}]}"#,
    "testing_criteria"
)]
#[case::list_order(Method::GET, COLLECTION, r#"{"order":"sideways"}"#, "order")]
#[case::get_headers(
    Method::GET,
    ITEM,
    r#"{"extra_headers":{"x-test":7}}"#,
    "extra_headers"
)]
#[tokio::test]
async fn invalid_arguments(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] payload: &str,
    #[case] field: &str,
) {
    let app = Fixture::build(None, Some("http://127.0.0.1:1".to_owned()));
    let response = app
        .send(request(method, uri, payload), StatusCode::BAD_REQUEST)
        .await;
    let body = read(response).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], field);
    assert_eq!(app.hooks.calls().failures, 1);
}

#[rstest]
#[case::http(ProxyHookError::Http {
    status: 409,
    detail: "already running".to_owned(),
})]
#[case::guardrail(ProxyHookError::GuardrailRaised {
    status: 409,
    message: "already running".to_owned(),
    guardrail_name: None,
    blocked_content: false,
})]
#[tokio::test]
async fn during_hook_can_abort(#[case] error: ProxyHookError) {
    let app = Fixture::build(None, None);
    app.hooks.set_during(Err(error));
    let response = app
        .send(request(Method::GET, ITEM, ""), StatusCode::CONFLICT)
        .await;
    let body = read(response).await;
    assert_eq!(body["error"]["code"], "409");
    assert_eq!(body["error"]["message"], "already running");
    assert_eq!(app.hooks.calls().failures, 1);
}
