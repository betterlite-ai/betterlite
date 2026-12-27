use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{Extension, FromRequestParts as _};
use axum::http::StatusCode;
use betterlite_core::api::request_destination::RequestData;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use futures_util::FutureExt as _;
use rstest::rstest;
use tower::ServiceExt as _;

use super::super::{Call, Failure, ModerationState};
use super::{ErrorReply, PROVIDER_500, answer, request, routes};
use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::api::request_setup::RoutePreparation;
use crate::app::inference::handler_hooks::tests::limiter_refusal;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::management_effects::wrapper::default_management_auth;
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
    let (_app, state, test) = hooked_app(MODEL, upstream.address, extra)
        .boxed_local()
        .await;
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
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG)
        .boxed_local()
        .await;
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
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG)
        .boxed_local()
        .await;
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
#[case::proxy(409, "rate_limit_error", true)]
#[case::proxy_429(429, "conflict", true)]
#[case::builtin_limiter(429, "throttling_error", false)]
#[tokio::test]
async fn handler_hooks_distinguish_proxy_errors_from_the_limiter(
    #[case] status: u16,
    #[case] kind: &str,
    #[case] keeps_headers: bool,
) {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG)
        .boxed_local()
        .await;
    let raised = ProxyException::new(ProxyExceptionInit {
        message: String::from("refused"),
        code: ExceptionCode::Status(i64::from(status)),
        error_type: kind.to_owned(),
        headers: BTreeMap::from([(String::from("retry-after"), String::from("1"))]),
        param: None,
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let original = ProxyHookError::from(raised);
    test.hooks.set_pre_call(Err(original.clone()));
    let exchange = exchanged(app, request(PATH, BODY), upstream).await;
    assert_eq!(exchange.status.as_u16(), status);
    assert_eq!(exchange.headers.contains_key("retry-after"), keeps_headers);
    assert_eq!(exchange.headers["x-litellm-call-id"], "caller-id");
    let error = serde_json::from_str::<ErrorReply>(&exchange.body)
        .unwrap()
        .error;
    assert_eq!(error.kind.as_deref(), Some(kind));
    assert_eq!(error.code, status.to_string());
    assert_eq!(error.param, None);
    assert_eq!(test.hooks.handed_failures()[0].error, original);
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
}

#[rstest]
#[case::dynamic("null")]
#[case::unknown_descriptor(r#"{"retry-after":"1","x-litellm-priority":"default"}"#)]
#[case::v3(r#"{"rate_limit_type":"requests","reset_at":"soon","retry-after":"1"}"#)]
#[tokio::test]
async fn handler_hooks_wrap_moderation_limits_with_only_the_call_id(#[case] headers: &str) {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG)
        .boxed_local()
        .await;
    let original = limiter_refusal(headers);
    test.hooks.set_pre_call(Err(original.clone()));
    let exchange = exchanged(app, request(PATH, BODY), upstream).await;
    assert_eq!(exchange.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(exchange.headers["x-litellm-call-id"], "caller-id");
    assert!(!exchange.headers.contains_key("retry-after"));
    assert!(!exchange.headers.contains_key("x-litellm-priority"));
    assert!(!exchange.headers.contains_key("rate_limit_type"));
    assert!(!exchange.headers.contains_key("reset_at"));
    let error = serde_json::from_str::<ErrorReply>(&exchange.body)
        .unwrap()
        .error;
    assert_eq!(error.kind.as_deref(), Some("throttling_error"));
    assert_eq!(error.code, "429");
    assert_eq!(error.param, None);
    assert_eq!(error.message, "limited");
    assert!(exchange.sent.is_empty());
    assert_eq!(test.hooks.calls().failures, 1);
    assert_eq!(test.hooks.handed_failures()[0].error, original);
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
    let (_app, state, test) = hooked_app(MODEL, upstream.address, CONFIG)
        .boxed_local()
        .await;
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
    let (app, state, test) = hooked_app(MODEL, upstream.address, CONFIG)
        .boxed_local()
        .await;
    let response = app.oneshot(request(PATH, BODY)).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(upstream.finish().unwrap().len(), 3);
    assert_eq!(test.hooks.calls().failures, 1);
    drain_tasks(&state).await;
    assert!(test.statuses.statuses().is_empty());
}

struct RefusedPreparation {
    received: Arc<Mutex<Option<Vec<u8>>>>,
}

impl RoutePreparation for RefusedPreparation {
    fn prepare(&self, _caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, IntakeFailure> {
        *self.received.lock().unwrap_or_else(PoisonError::into_inner) = Some(body.to_vec());
        Err(IntakeFailure {
            status: StatusCode::FORBIDDEN,
            error_type: "permission_error",
            param: Some(String::from("model")),
            message: String::from("preparation refused"),
        })
    }
}

#[rstest]
#[case::unparsed("{", r#"{"litellm_call_id":"trusted"}"#, false)]
#[case::unprepared(
    BODY,
    r#"{"litellm_call_id":"trusted","model":"routed","input":"original"}"#,
    true
)]
#[tokio::test]
async fn handler_hooks_keep_the_last_data_on_early_failure(
    #[case] body: &str,
    #[case] expected: &str,
    #[case] reached_preparation: bool,
) {
    let upstream = serve(reply("200 OK", &HEADERS, &answer("0.5")), Duration::ZERO).unwrap();
    let (_app, state, test) = hooked_app(MODEL, upstream.address, CONFIG)
        .boxed_local()
        .await;
    let mut route = ModerationState::from(&state);
    let received = Arc::new(Mutex::new(None));
    route.preparation = Arc::new(RefusedPreparation {
        received: Arc::clone(&received),
    });
    let key = default_management_auth(None).unwrap();
    let (mut parts, _body) = request(PATH, body).into_parts();
    let caller = IntakeCaller::from_request_parts(&mut parts, &())
        .await
        .unwrap();
    let mut call = Call {
        id: "trusted",
        key: &key,
        started: Instant::now(),
        data: serde_json::from_str(r#"{"litellm_call_id":"trusted"}"#).unwrap(),
    };
    let result = call.prepare(&route, &caller, body.as_bytes()).await;
    assert!(matches!(result, Err(Failure::Call(_))));
    assert_eq!(
        call.data,
        serde_json::from_str::<JsonMap>(expected).unwrap()
    );
    let attached = received
        .lock()
        .unwrap()
        .as_ref()
        .map(|bytes| serde_json::from_slice::<JsonMap>(bytes).unwrap());
    assert_eq!(attached.as_ref(), reached_preparation.then_some(&call.data));
    assert_eq!(test.hooks.calls().pre_calls, 0);
    drain_tasks(&state).await;
}
