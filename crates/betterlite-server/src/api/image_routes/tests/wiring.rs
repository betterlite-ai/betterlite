use std::collections::BTreeMap;

use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use tokio_util::task::TaskTracker;

use crate::pre_call::failure::{PreCallError, PreCallFailure};

use super::super::error::pre_call_failure;
use super::super::success::{ImageHooks as _, PassthroughHooks, now_seconds};
use super::super::{ImageOperation, operation};

#[test]
fn operation_names_only_a_real_model() {
    assert_eq!(
        operation("/openai/deployments/openai/dall-e-2/images/generations"),
        Some(ImageOperation::Generation(Some(String::from(
            "openai/dall-e-2"
        ))))
    );
    assert_eq!(
        operation("/openai/deployments//images/generations"),
        None,
        "an empty model names no deployment"
    );
    assert_eq!(
        operation("/v1/images/generations"),
        Some(ImageOperation::Generation(None)),
        "an alias path names no deployment model"
    );
    assert_eq!(
        operation("/openai/deployments/dall-e-2/images/edits"),
        Some(ImageOperation::Edit(Some(String::from("dall-e-2"))))
    );
    assert_eq!(
        operation("/v1/images/edits"),
        Some(ImageOperation::Edit(None))
    );
    assert_eq!(
        operation("/openai/deployments/dall-e-2/chat/completions"),
        None
    );
    assert_eq!(operation("/v1/images/variations"), None);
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
        .post_success(&JsonMap::new(), body.clone(), None)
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
            param: None,
            code,
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        }))),
    }
}
