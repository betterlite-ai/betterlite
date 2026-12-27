use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::{CallError, plain_error};
use chrono::DateTime;
use rstest::rstest;

use crate::cooldown_decisions::failure::{
    ErrorStatus, FailureClass, FailureFacts, Seconds, TimeoutFacts,
};
use crate::cooldown_policy::failed_call::{CallWindow, FailedCall, caller_timeout};
use crate::cooldown_policy::service::CooldownSource;
use crate::router_observations::tests::logged::{logging_state, object};

use super::support::{Fixture, attempt, deployment, harness, policy};

// 2015-10-21T07:27:30Z, thirty seconds before the retry-after date the cases send
const NOW_MILLIS: i64 = 1_445_412_450_000;

const STAMPED: &str = r#"{"metadata": {"model_group": "gpt"}, "model_info": {"id": "dep-1"}}"#;

fn exception(text: &str) -> ExceptionFacts {
    serde_json::from_str(text).unwrap()
}

fn failed(params: &str, facts: &str) -> Option<FailedCall> {
    let state = logging_state(object(params));
    FailedCall::from_logging(&state, &exception(facts), NOW_MILLIS)
}

fn stamped(facts: &str) -> FailedCall {
    failed(STAMPED, facts).unwrap()
}

fn class_of(facts: &str) -> FailureClass {
    stamped(facts).failure.class
}

#[test]
fn a_stamped_failure_reads_the_deployment_group_status_and_text() {
    let call = failed(
        STAMPED,
        r#"{"class_name": "RateLimitError", "message": "slow down", "status_code": 429}"#,
    )
    .unwrap();
    assert_eq!(
        call,
        FailedCall {
            deployment_id: "dep-1".to_owned(),
            failure: FailureFacts {
                class: FailureClass::RateLimit,
                status: ErrorStatus::Code(429),
                advisor_orchestration: false,
                background_response_cost_poll: false,
                wrapped_exception: None,
                caller_timeout: Some(TimeoutFacts {
                    client_side_timeout: false,
                    timeout_seconds: None,
                    elapsed_seconds: None,
                }),
            },
            exception: "slow down".to_owned(),
            header_retry_after: None,
            requested_model_group: Some("gpt".to_owned()),
        }
    );
}

// a proxy-only failure carries no picked deployment, so it cools nothing
#[rstest]
#[case::no_model_info(r#"{"metadata": {"model_group": "gpt"}}"#)]
#[case::model_info_not_a_mapping(r#"{"model_info": "dep-1"}"#)]
#[case::model_info_without_id(r#"{"model_info": {"mode": "chat"}}"#)]
#[case::caller_metadata_names_an_id(r#"{"metadata": {"model_info": {"id": "forged"}}}"#)]
fn a_failure_without_a_stamped_deployment_cools_nothing(#[case] params: &str) {
    assert_eq!(
        failed(
            params,
            r#"{"class_name": "RateLimitError", "status_code": 429}"#
        ),
        None
    );
}

#[test]
fn litellm_params_that_are_not_a_mapping_cool_nothing() {
    let mut state = logging_state(object(STAMPED));
    state
        .model_call_details
        .insert("litellm_params".to_owned(), Json::Text("dep-1".to_owned()));
    let facts = exception(r#"{"class_name": "RateLimitError", "status_code": 429}"#);
    assert_eq!(FailedCall::from_logging(&state, &facts, NOW_MILLIS), None);
}

#[test]
fn a_missing_status_reads_as_empty_text_and_a_missing_message_as_empty() {
    let call = failed(STAMPED, r#"{"class_name": "APIError"}"#).unwrap();
    assert_eq!(
        (call.failure.status, call.exception),
        (ErrorStatus::Text(String::new()), String::new())
    );
}

// get_litellm_metadata_from_kwargs answers litellm_metadata before metadata
#[rstest]
#[case::litellm_metadata_first(
    r#"{"metadata": {"model_group": "caller"}, "litellm_metadata": {"model_group": "routed"}, "model_info": {"id": "dep-1"}}"#,
    Some("routed")
)]
#[case::metadata_alone(STAMPED, Some("gpt"))]
#[case::no_group(r#"{"model_info": {"id": "dep-1"}}"#, None)]
fn the_requested_group_follows_the_litellm_metadata(
    #[case] params: &str,
    #[case] expected: Option<&str>,
) {
    let call = failed(params, r#"{"class_name": "RateLimitError"}"#).unwrap();
    assert_eq!(call.requested_model_group.as_deref(), expected);
}

// ContentPolicyViolationError is a BadRequestError in LiteLLM, and each class still keeps its own family
#[rstest]
#[case::typed_content_policy(
    r#"{"class_name": "x", "class": "ContentPolicyViolationError"}"#,
    FailureClass::ContentPolicyViolation
)]
#[case::typed_bad_request(r#"{"class": "BadRequestError"}"#, FailureClass::BadRequest)]
#[case::typed_context_window(
    r#"{"class": "ContextWindowExceededError"}"#,
    FailureClass::ContextWindowExceeded
)]
#[case::typed_rate_limit(r#"{"class": "RateLimitError"}"#, FailureClass::RateLimit)]
#[case::typed_auth(r#"{"class": "AuthenticationError"}"#, FailureClass::Authentication)]
#[case::typed_permission(
    r#"{"class": "PermissionDeniedError"}"#,
    FailureClass::PermissionDenied
)]
#[case::typed_budget(r#"{"class": "BudgetExceededError"}"#, FailureClass::BudgetExceeded)]
#[case::typed_guardrail(
    r#"{"class": "GuardrailRaisedException"}"#,
    FailureClass::GuardrailRaised
)]
#[case::typed_unsupported(
    r#"{"class": "UnsupportedParamsError"}"#,
    FailureClass::UnsupportedParams
)]
#[case::typed_not_found(r#"{"class": "NotFoundError"}"#, FailureClass::NotFound)]
#[case::typed_timeout(r#"{"class": "Timeout"}"#, FailureClass::Timeout)]
#[case::typed_mid_stream(
    r#"{"class": "MidStreamFallbackError"}"#,
    FailureClass::MidStreamFallback
)]
#[case::typed_connection(r#"{"class": "APIConnectionError"}"#, FailureClass::ApiConnection)]
#[case::typed_unavailable(
    r#"{"class": "ServiceUnavailableError"}"#,
    FailureClass::ServiceUnavailable
)]
#[case::typed_internal(r#"{"class": "InternalServerError"}"#, FailureClass::InternalServer)]
#[case::typed_bad_gateway(r#"{"class": "BadGatewayError"}"#, FailureClass::BadGateway)]
#[case::typed_unprocessable(
    r#"{"class": "UnprocessableEntityError"}"#,
    FailureClass::UnprocessableEntity
)]
#[case::typed_blocked_pii(r#"{"class": "BlockedPiiEntityError"}"#, FailureClass::Unclassified)]
#[case::typed_python_error(r#"{"class": "KeyError"}"#, FailureClass::Unclassified)]
#[case::typed_other_reads_the_name(
    r#"{"class_name": "APIError", "class": "Other"}"#,
    FailureClass::Api
)]
#[case::named_rate_limit(r#"{"class_name": "RateLimitError"}"#, FailureClass::RateLimit)]
#[case::named_image_fetch(r#"{"class_name": "ImageFetchError"}"#, FailureClass::BadRequest)]
#[case::named_unknown_provider(
    r#"{"class_name": "LiteLLMUnknownProvider"}"#,
    FailureClass::BadRequest
)]
#[case::named_rejected(r#"{"class_name": "RejectedRequestError"}"#, FailureClass::BadRequest)]
#[case::named_vector_search(
    r#"{"class_name": "VectorStoreSearchError"}"#,
    FailureClass::BadRequest
)]
#[case::named_content_policy(
    r#"{"class_name": "ContentPolicyViolationError"}"#,
    FailureClass::ContentPolicyViolation
)]
#[case::named_context_window(
    r#"{"class_name": "ContextWindowExceededError"}"#,
    FailureClass::ContextWindowExceeded
)]
#[case::named_auth(
    r#"{"class_name": "AuthenticationError"}"#,
    FailureClass::Authentication
)]
#[case::named_not_found(r#"{"class_name": "NotFoundError"}"#, FailureClass::NotFound)]
#[case::named_bad_request(r#"{"class_name": "BadRequestError"}"#, FailureClass::BadRequest)]
#[case::named_unprocessable(
    r#"{"class_name": "UnprocessableEntityError"}"#,
    FailureClass::UnprocessableEntity
)]
#[case::named_timeout(r#"{"class_name": "Timeout"}"#, FailureClass::Timeout)]
#[case::named_permission(
    r#"{"class_name": "PermissionDeniedError"}"#,
    FailureClass::PermissionDenied
)]
#[case::named_unavailable(
    r#"{"class_name": "ServiceUnavailableError"}"#,
    FailureClass::ServiceUnavailable
)]
#[case::named_bad_gateway(r#"{"class_name": "BadGatewayError"}"#, FailureClass::BadGateway)]
#[case::named_internal(
    r#"{"class_name": "InternalServerError"}"#,
    FailureClass::InternalServer
)]
#[case::named_api(r#"{"class_name": "APIError"}"#, FailureClass::Api)]
#[case::named_connection(r#"{"class_name": "APIConnectionError"}"#, FailureClass::ApiConnection)]
#[case::named_response_validation(
    r#"{"class_name": "APIResponseValidationError"}"#,
    FailureClass::ApiResponseValidation
)]
#[case::named_schema_validation(
    r#"{"class_name": "JSONSchemaValidationError"}"#,
    FailureClass::JsonSchemaValidation
)]
#[case::named_unsupported(
    r#"{"class_name": "UnsupportedParamsError"}"#,
    FailureClass::UnsupportedParams
)]
#[case::named_budget(
    r#"{"class_name": "BudgetExceededError"}"#,
    FailureClass::BudgetExceeded
)]
#[case::named_guardrail(
    r#"{"class_name": "GuardrailRaisedException"}"#,
    FailureClass::GuardrailRaised
)]
#[case::named_mid_stream(
    r#"{"class_name": "MidStreamFallbackError"}"#,
    FailureClass::MidStreamFallback
)]
#[case::named_openai_bad_request(
    r#"{"class_name": "InvalidRequestError"}"#,
    FailureClass::Unclassified
)]
#[case::named_plain_exception(r#"{"class_name": "ValueError"}"#, FailureClass::Unclassified)]
fn the_class_follows_the_litellm_hierarchy(#[case] facts: &str, #[case] expected: FailureClass) {
    assert_eq!(class_of(facts), expected);
}

// _get_response_headers: headers first, then the response's headers, then litellm_response_headers
#[rstest]
#[case::headers_first(
    r#"{"headers": {"retry-after": "10"}, "response_headers": {"retry-after": "20"}, "litellm_response_headers": {"retry-after": "40"}}"#,
    Some(Seconds(10.0_f64))
)]
#[case::response_headers_second(
    r#"{"response_headers": {"retry-after": "20"}, "litellm_response_headers": {"retry-after": "40"}}"#,
    Some(Seconds(20.0_f64))
)]
#[case::litellm_headers_last(
    r#"{"litellm_response_headers": {"retry-after": "40"}}"#,
    Some(Seconds(40.0_f64))
)]
#[case::an_empty_source_is_passed_over(
    r#"{"headers": {}, "response_headers": {"retry-after": "20"}}"#,
    Some(Seconds(20.0_f64))
)]
#[case::only_empty_sources(r#"{"headers": {}, "litellm_response_headers": {}}"#, None)]
#[case::a_set_source_without_the_header_stops_the_search(
    r#"{"headers": {"x-request-id": "abc"}, "response_headers": {"retry-after": "20"}}"#,
    Some(Seconds(-1.0_f64))
)]
#[case::no_headers(r#"{"class_name": "RateLimitError"}"#, None)]
#[case::name_is_case_insensitive(r#"{"headers": {"Retry-After": "30"}}"#, Some(Seconds(30.0_f64)))]
#[case::a_date(
    r#"{"headers": {"retry-after": "Wed, 21 Oct 2015 07:28:00 GMT"}}"#,
    Some(Seconds(30.0_f64))
)]
#[case::a_past_date_falls_through(
    r#"{"headers": {"retry-after": "Wed, 21 Oct 2015 07:27:00 GMT"}}"#,
    Some(Seconds(-1.0_f64))
)]
#[case::not_a_number_or_date(r#"{"headers": {"retry-after": "soon"}}"#, Some(Seconds(-1.0_f64)))]
#[case::zero_seconds(r#"{"headers": {"retry-after": "0"}}"#, Some(Seconds(0.0_f64)))]
fn the_header_cooldown_follows_the_source_order(
    #[case] facts: &str,
    #[case] expected: Option<Seconds>,
) {
    assert_eq!(stamped(facts).header_retry_after, expected);
}

#[rstest]
#[case::wrapped(
    r#"{"message": "litellm.APIConnectionError: refused"}"#,
    Some(FailureClass::ApiConnection)
)]
#[case::plain(r#"{"message": "litellm.RateLimitError: slow down"}"#, None)]
#[case::no_message(r#"{"class_name": "RateLimitError"}"#, None)]
fn a_wrapped_connection_error_is_read_from_the_text(
    #[case] facts: &str,
    #[case] expected: Option<FailureClass>,
) {
    assert_eq!(
        failed(STAMPED, facts).unwrap().failure.wrapped_exception,
        expected
    );
}

// is_background_response_cost_poll_not_found checks both metadata buckets for the internal origin
#[rstest]
#[case::metadata(
    r#"{"metadata": {"internal_call_origin": "background_response_cost_poll"}, "model_info": {"id": "dep-1"}}"#,
    true
)]
#[case::litellm_metadata(
    r#"{"litellm_metadata": {"internal_call_origin": "background_response_cost_poll"}, "model_info": {"id": "dep-1"}}"#,
    true
)]
#[case::another_origin(
    r#"{"metadata": {"internal_call_origin": "health_check"}, "model_info": {"id": "dep-1"}}"#,
    false
)]
#[case::no_origin(STAMPED, false)]
fn the_cost_poll_origin_is_read_from_either_bucket(#[case] params: &str, #[case] expected: bool) {
    let call = failed(
        params,
        r#"{"class_name": "NotFoundError", "status_code": 404}"#,
    )
    .unwrap();
    assert_eq!(call.failure.background_response_cost_poll, expected);
}

#[test]
fn the_caller_timeout_reads_the_api_call_start_and_the_end() {
    let mut state = logging_state(object(
        r#"{"model_info": {"id": "dep-1"}, "client_side_timeout": true, "timeout": 5}"#,
    ));
    state.model_call_details.insert(
        "api_call_start_time".to_owned(),
        Json::Text("2026-01-01T00:00:04+00:00".to_owned()),
    );
    state.model_call_details.insert(
        "end_time".to_owned(),
        Json::Text("2026-01-01T00:00:10+00:00".to_owned()),
    );
    let facts = exception(r#"{"class_name": "Timeout", "status_code": 408}"#);
    let call = FailedCall::from_logging(&state, &facts, NOW_MILLIS).unwrap();
    assert_eq!(
        call.failure.caller_timeout,
        Some(TimeoutFacts {
            client_side_timeout: true,
            timeout_seconds: Some(Seconds(5.0_f64)),
            elapsed_seconds: Some(Seconds(6.0_f64)),
        })
    );
}

#[test]
fn the_caller_timeout_falls_back_to_the_call_start() {
    let mut state = logging_state(object(r#"{"model_info": {"id": "dep-1"}}"#));
    state.model_call_details.insert(
        "end_time".to_owned(),
        Json::Text("2026-01-01T00:00:03+00:00".to_owned()),
    );
    let facts = exception(r#"{"class_name": "Timeout", "status_code": 408}"#);
    let call = FailedCall::from_logging(&state, &facts, NOW_MILLIS).unwrap();
    let elapsed = call
        .failure
        .caller_timeout
        .and_then(|timeout| timeout.elapsed_seconds);
    assert_eq!(elapsed, Some(Seconds(3.0_f64)));
}

#[rstest]
#[case::client_timeout_set(
    r#"{"client_side_timeout": true, "timeout": 2}"#,
    true,
    Some(Seconds(2.0_f64))
)]
#[case::client_timeout_false(
    r#"{"client_side_timeout": false, "timeout": 2}"#,
    false,
    Some(Seconds(2.0_f64))
)]
#[case::timeout_not_a_number(r#"{"client_side_timeout": true, "timeout": "2"}"#, true, None)]
#[case::nothing_set("{}", false, None)]
fn caller_timeout_reads_the_params_and_the_window(
    #[case] params: &str,
    #[case] client_side_timeout: bool,
    #[case] timeout_seconds: Option<Seconds>,
) {
    let window = CallWindow {
        started: Some(DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00").unwrap()),
        ended: None,
    };
    assert_eq!(
        caller_timeout(&object(params), window),
        TimeoutFacts {
            client_side_timeout,
            timeout_seconds,
            elapsed_seconds: None,
        }
    );
}

#[test]
fn from_attempt_reads_the_failure_and_the_call_window() {
    let params = object(
        r#"{
        "metadata": {"model_group":"caller", "model_info":{"id":"spoof"}},
        "litellm_metadata": {"model_group":"routed", "internal_call_origin":"background_response_cost_poll"},
        "model_info":{"id":"dep-2"}, "timeout":2, "client_side_timeout":true
    }"#,
    );
    let error = ErrorClass::NotFound(Box::new(ResponseDetails::for_provider(
        "wrapped APIConnectionError".to_owned(),
        None,
        "openai",
    )));
    let start = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let end = DateTime::parse_from_rfc3339("2026-01-01T00:00:03Z").unwrap();
    let call = FailedCall::from_attempt(&params, &error, start, end).unwrap();
    assert_eq!(call.deployment_id, "dep-2");
    assert_eq!(call.requested_model_group.as_deref(), Some("routed"));
    assert_eq!(call.exception, "wrapped APIConnectionError");
    assert_eq!(call.header_retry_after, None);
    assert_eq!(
        call.failure,
        FailureFacts {
            class: FailureClass::NotFound,
            status: ErrorStatus::Code(404),
            advisor_orchestration: false,
            background_response_cost_poll: true,
            wrapped_exception: Some(FailureClass::ApiConnection),
            caller_timeout: Some(TimeoutFacts {
                client_side_timeout: true,
                timeout_seconds: Some(Seconds(2.0_f64)),
                elapsed_seconds: Some(Seconds(3.0_f64)),
            }),
        }
    );
}

#[test]
fn from_attempt_needs_the_stamped_id_and_defaults_missing_facts() {
    let error = ErrorClass::BadRequest(Box::new(ResponseDetails::for_provider(
        "invalid request".to_owned(),
        None,
        "openai",
    )));
    let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let forged = object(r#"{"metadata":{"model_info":{"id":"dep-1"}}}"#);
    assert_eq!(FailedCall::from_attempt(&forged, &error, now, now), None);
    let params = object(r#"{"model_info":{"id":"dep-1"}}"#);
    let call = FailedCall::from_attempt(&params, &error, now, now).unwrap();
    assert_eq!(call.requested_model_group, None);
    assert_eq!(call.failure.class, FailureClass::BadRequest);
    assert_eq!(call.failure.status, ErrorStatus::Code(400));
    assert_eq!(call.failure.wrapped_exception, None);
    assert!(!call.failure.background_response_cost_poll);
    assert_eq!(
        call.failure.caller_timeout,
        Some(TimeoutFacts {
            client_side_timeout: false,
            timeout_seconds: None,
            elapsed_seconds: Some(Seconds(0.0_f64)),
        })
    );
}

#[tokio::test]
async fn from_attempt_plain_exception_has_no_status_and_never_cools() {
    let error = CallError::from(plain_error("missing credentials"));
    let now = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let call = FailedCall::from_attempt(&object(STAMPED), &error.class, now, now).unwrap();
    assert_eq!(call.failure.class, FailureClass::Unclassified);
    assert_eq!(call.failure.status, ErrorStatus::Text(String::new()));
    let fixture = Fixture::new(vec![deployment("gpt", "dep-1")]);
    let router = harness(fixture, policy(0));
    let failed = attempt(&call.deployment_id, &call.failure);
    let cooled = router
        .cooling(CooldownSource::Callback(&failed))
        .await
        .unwrap();
    assert!(!cooled);
    assert_eq!(router.counters.failures_for_minute("dep-1"), 1);
    assert!(router.events.recorded().is_empty());
}
