use std::collections::BTreeMap;

use rstest::rstest;

use super::super::render::routed_failure;
use crate::messages_call::{CallFailure, MessagesCallError};

fn call_error(status: Option<u16>, message: &str) -> MessagesCallError {
    MessagesCallError::Call(Box::new(CallFailure {
        status,
        message: message.to_owned(),
        error_type: Some(String::from("invalid_request_error")),
        param: Some(String::from("input")),
        headers: BTreeMap::new(),
        timeout: None,
        cooldown: None,
        provider_headers: None,
    }))
}

#[rstest]
#[case::provider_status(Some(400), "Invalid input", 400)]
#[case::no_status(None, "upstream closed", 500)]
#[case::cooled_group(Some(503), "No deployments available for selected model", 429)]
#[case::unhealthy_group(Some(500), "No healthy deployment available for guard", 429)]
#[case::tag_routing(
    Some(400),
    "Not allowed to access model due to tags configuration",
    401
)]
fn router_failure_takes_the_proxy_exception_code(
    #[case] status: Option<u16>,
    #[case] message: &str,
    #[case] expected: u16,
) {
    let failure = routed_failure(&call_error(status, message));
    assert_eq!(failure.status, expected);
    assert_eq!(failure.code, Some(expected.to_string()));
    assert_eq!(failure.message, message);
    assert_eq!(failure.error_type.as_deref(), Some("invalid_request_error"));
    assert_eq!(failure.param.as_deref(), Some("input"));
}

#[rstest]
#[case::missing_model(MessagesCallError::MissingModel, 400)]
#[case::user_config(MessagesCallError::UserConfig, 400)]
fn router_failure_outside_a_call_has_no_type_or_param(
    #[case] error: MessagesCallError,
    #[case] expected: u16,
) {
    let failure = routed_failure(&error);
    assert_eq!(failure.status, expected);
    assert_eq!(failure.code, Some(expected.to_string()));
    assert_eq!(failure.message, error.to_string());
    assert_eq!(failure.error_type.as_deref(), Some("None"));
    assert_eq!(failure.param.as_deref(), Some("None"));
}

// litellm.PermissionDeniedError carries type and param as None, which the envelope writes as null
#[test]
fn router_failure_for_a_blocked_model_has_null_type_and_param() {
    let failure = routed_failure(&MessagesCallError::Blocked);
    assert_eq!(failure.status, 403);
    assert_eq!(failure.code.as_deref(), Some("403"));
    assert_eq!(
        failure.message,
        "litellm.PermissionDeniedError: Model is blocked"
    );
    assert_eq!(failure.error_type, None);
    assert_eq!(failure.param, None);
}
