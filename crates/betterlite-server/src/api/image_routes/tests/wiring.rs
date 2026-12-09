use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio_util::task::TaskTracker;

use crate::pre_call::failure::{PreCallError, PreCallFailure};

use super::super::error::pre_call_failure;
use super::super::success::{ImageHooks, PassthroughHooks, now_seconds};
use super::*;

#[test]
fn deployment_model_names_only_a_real_model() {
    let model = super::super::deployment_model;
    assert_eq!(
        model("openai/dall-e-2", "/images/generations"),
        Some(String::from("openai/dall-e-2"))
    );
    assert_eq!(
        model("", "/images/generations"),
        None,
        "an empty model names no deployment"
    );
    assert_eq!(model("/images/generations", "/images/generations"), None);
    assert_eq!(
        model("dall-e-2", "/images/edits"),
        Some(String::from("dall-e-2"))
    );
    assert_eq!(model("dall-e-2", "/images/generations"), None);
}

#[test]
fn now_seconds_is_the_wall_clock() {
    let now = now_seconds();
    assert!(now > 1_700_000_000, "now_seconds returned {now}");
}

#[tokio::test]
async fn passthrough_hooks_schedule_success_and_keep_the_body() {
    let tracker = TaskTracker::new();
    PassthroughHooks.success_status("call", Some(&tracker));
    assert_eq!(tracker.len(), 1);
    let body = Json::Bool(true);
    let kept = PassthroughHooks
        .post_success(&JsonMap::new(), body.clone())
        .await
        .expect("the passthrough hook keeps the body");
    assert_eq!(kept, body);
}

#[test]
fn proxy_failures_keep_their_carried_type() {
    let carried = pre_call_failure(&proxy_error("custom_error", ExceptionCode::Status(400)));
    assert_eq!(carried.status, 400);
    assert_eq!(carried.error_type.as_deref(), Some("custom_error"));
    assert_eq!(carried.code.as_deref(), Some("400"));
    let named_none = pre_call_failure(&proxy_error("None", ExceptionCode::Status(400)));
    assert_eq!(
        named_none.error_type.as_deref(),
        Some("invalid_request_error")
    );
    let untyped = pre_call_failure(&proxy_error("", ExceptionCode::Absent));
    assert_eq!(untyped.status, 500);
    assert_eq!(untyped.error_type.as_deref(), Some("internal_server_error"));
    assert_eq!(untyped.code.as_deref(), Some("500"));
}

fn proxy_error(error_type: &str, code: ExceptionCode) -> PreCallError {
    PreCallError {
        data: JsonMap::new(),
        failure: PreCallFailure::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
            message: String::from("refused"),
            error_type: error_type.to_owned(),
            code,
            ..Default::default()
        }))),
    }
}
