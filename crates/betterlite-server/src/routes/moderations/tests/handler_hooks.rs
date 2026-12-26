use std::time::Duration;

use axum::extract::Extension;
use axum::http::StatusCode;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{ErrorReply, PROVIDER_500, answer, request, routes};
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, hooked_app};

const PATH: &str = "/v1/moderations";
const MODEL: &str = "openai/omni-moderation-latest";
const CONFIG: &str = "general_settings: {master_key: oracle-master}\n";
const BODY: &str = r#"{"model":"routed","input":"original"}"#;
const HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

#[tokio::test]
async fn handler_hooks_see_the_key_and_default_and_return_key_headers() {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let extra = "general_settings: {moderation_model: routed}\n";
    let (_app, state, test) = hooked_app(MODEL, upstream.address, extra).await;
    let caller = caller_through_key_stage(
        r#"{"api_key":"sk-virtual","spend":3.25,"allowed_model_region":"eu"}"#,
    );
    let app = routes(&state).layer(Extension(caller));
    let body = r#"{"model":"overridden","input":"hello"}"#;
    let exchange = exchanged(app, request(PATH, body), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let seen = test.hooks.pre_call_data();
    assert_eq!(seen.len(), 1);
    let data = seen[0].as_ref().unwrap();
    assert_eq!(data["litellm_call_id"], "caller-id");
    assert_eq!(data["model"], "routed");
    assert_eq!(data["input"], "hello");
    assert_eq!(
        data["metadata"]["user_api_key_hash"],
        hash_token("sk-virtual")
    );
    assert_eq!(data["proxy_server_request"]["method"], "POST");
    assert_eq!(exchange.headers["x-litellm-key-spend"], "3.25");
    assert_eq!(exchange.headers["x-litellm-model-region"], "eu");
    drain_tasks(&state).await;
}

#[tokio::test]
async fn handler_hooks_dispatch_masked_input_and_record_only_success() {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG).await;
    let edited = r#"{"model":"routed","input":["masked"],"metadata":{"applied_guardrails":["mask"]},"litellm_call_id":"edited"}"#;
    test.hooks
        .set_pre_call(Ok(Some(serde_json::from_str(edited).unwrap())));
    let exchange = exchanged(app, request(PATH, BODY), upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert_eq!(
        exchange.sent,
        r#"{"input":["masked"],"model":"omni-moderation-latest"}"#
    );
    assert_eq!(exchange.headers["x-litellm-applied-guardrails"], "mask");
    assert_eq!(exchange.headers["x-litellm-call-id"], "caller-id");
    drain_tasks(&state).await;
    assert_eq!(
        test.statuses.statuses(),
        [(String::from("caller-id"), RequestStatus::Success)]
    );
    let calls = test.hooks.calls();
    assert_eq!(calls.pre_calls, 1);
    assert_eq!(calls.successes, 0);
    assert_eq!(calls.headers, 0);
    assert_eq!(calls.failures, 0);
}

#[tokio::test]
async fn handler_hooks_rejection_keeps_the_error_and_skips_dispatch() {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG).await;
    let rejected = ProxyHookError::Http {
        status: 403,
        detail: String::from("blocked"),
    };
    test.hooks.set_pre_call(Err(rejected.clone()));
    test.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: String::from("replacement"),
    }));
    let exchange = exchanged(app, request(PATH, BODY), upstream).await;
    assert_eq!(exchange.status, StatusCode::FORBIDDEN, "{}", exchange.body);
    let error = serde_json::from_str::<ErrorReply>(&exchange.body)
        .unwrap()
        .error;
    assert_eq!(error.message, "403: blocked");
    assert_eq!(error.kind.as_deref(), Some("None"));
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.code, "403");
    assert_eq!(exchange.headers["x-litellm-call-id"], "caller-id");
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().failures, 1);
    assert_eq!(test.hooks.handed_failures()[0].error, rejected);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}

#[rstest]
#[case::proxy(409, "conflict", true)]
#[case::limiter(429, "throttling_error", false)]
#[tokio::test]
async fn handler_hooks_distinguish_proxy_errors_from_the_limiter(
    #[case] status: u16,
    #[case] kind: &str,
    #[case] keeps_headers: bool,
) {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG).await;
    let raised = ProxyException::new(ProxyExceptionInit {
        message: String::from("refused"),
        code: ExceptionCode::Status(i64::from(status)),
        error_type: String::from("conflict"),
        headers: [(String::from("rate_limit_type"), String::from("requests"))]
            .into_iter()
            .collect(),
        ..ProxyExceptionInit::default()
    });
    test.hooks.set_pre_call(Err(ProxyHookError::from(raised)));
    let exchange = exchanged(app, request(PATH, BODY), upstream).await;
    assert_eq!(exchange.status.as_u16(), status);
    assert_eq!(
        exchange.headers.contains_key("rate_limit_type"),
        keeps_headers
    );
    assert_eq!(exchange.headers["x-litellm-call-id"], "caller-id");
    let error = serde_json::from_str::<ErrorReply>(&exchange.body)
        .unwrap()
        .error;
    assert_eq!(error.kind.as_deref(), Some(kind));
    assert_eq!(error.code, status.to_string());
    assert_eq!(error.param, None);
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
}

#[rstest]
#[case::parse("{", 0, "valid moderation request")]
#[case::unsupported(r#"{"model":"routed","input":"a","metadata":{}}"#, 0, "metadata")]
#[case::missing_model(r#"{"input":"a"}"#, 0, "model")]
#[case::hooked_model(BODY, 1, "missing-deployment")]
#[tokio::test]
async fn handler_hooks_fail_once_at_each_stage(
    #[case] body: &str,
    #[case] pre_calls: usize,
    #[case] message: &str,
) {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let (_app, state, test) = hooked_app(MODEL, upstream.address, CONFIG).await;
    let edited = r#"{"model":"missing-deployment","input":"masked"}"#;
    test.hooks
        .set_pre_call(Ok(Some(serde_json::from_str(edited).unwrap())));
    let exchange = exchanged(routes(&state), request(PATH, body), upstream).await;
    assert_eq!(
        exchange.status,
        StatusCode::BAD_REQUEST,
        "{}",
        exchange.body
    );
    assert!(exchange.body.contains(message), "{}", exchange.body);
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().pre_calls, pre_calls);
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}

#[tokio::test]
async fn handler_hooks_upstream_500_reports_one_failure_after_retries() {
    let failure = reply("500 Internal Server Error", &HEADERS, PROVIDER_500);
    let upstream = serve_each(vec![failure; 3]).unwrap();
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG).await;
    let response = app.oneshot(request(PATH, BODY)).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(upstream.finish().unwrap().len(), 3);
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}
