use std::collections::BTreeMap;

use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_router::router_core::no_deployment::NoDeployment;
use rstest::rstest;

use super::super::render::routed_failure;
use crate::app::inference::router_routing::failure::class_failure;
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

// the router's RouterRateLimitError for a cooled group: its type stays, and the missing param attribute reads "None"
#[rstest]
#[case::cooled(vec![String::from("guard-one")], "all_deployments_in_cooldown")]
#[case::limited(Vec::new(), "rate_limit_error")]
fn router_failure_for_a_cooled_group_has_the_string_none_param(
    #[case] cooldown_list: Vec<String>,
    #[case] error_type: &str,
) {
    let exhausted = NoDeployment::new(
        String::from("guard"),
        5.0_f64,
        false,
        cooldown_list,
        vec![String::from("guard-one")],
    );
    let class = ErrorClass::Unclassified(Box::new(ErrorContext {
        message: exhausted.message.clone(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: Some(exhausted.error_type.wire_name().to_owned()),
        body_param: None,
        body_code: None,
    }));
    let failure = routed_failure(&class_failure(&class));
    assert_eq!(failure.status, 429);
    assert_eq!(failure.code.as_deref(), Some("429"));
    assert_eq!(failure.message, exhausted.message);
    assert_eq!(failure.error_type.as_deref(), Some(error_type));
    assert_eq!(failure.param.as_deref(), Some("None"));
}
