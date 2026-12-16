use betterlite_router::cooldown_decisions::failure::FailureClass;
use rstest::rstest;

use super::super::routing::attempt::error_class;

#[rstest]
#[case::context_window_exceeded("ContextWindowExceededError", FailureClass::ContextWindowExceeded)]
#[case::content_policy_violation(
    "ContentPolicyViolationError",
    FailureClass::ContentPolicyViolation
)]
#[case::timeout("Timeout", FailureClass::Timeout)]
#[case::timeout_error("TimeoutError", FailureClass::Timeout)]
#[case::rate_limit("RateLimitError", FailureClass::RateLimit)]
#[case::rate_limit_snake("rate_limit_error", FailureClass::RateLimit)]
#[case::authentication("AuthenticationError", FailureClass::Authentication)]
#[case::authentication_snake("authentication_error", FailureClass::Authentication)]
#[case::bad_request("BadRequestError", FailureClass::BadRequest)]
#[case::invalid_request("invalid_request_error", FailureClass::BadRequest)]
#[case::not_found("NotFoundError", FailureClass::NotFound)]
#[case::permission_denied("PermissionDeniedError", FailureClass::PermissionDenied)]
#[case::permission_denied_snake("permission_error", FailureClass::PermissionDenied)]
#[case::service_unavailable("ServiceUnavailableError", FailureClass::ServiceUnavailable)]
#[case::internal_server("InternalServerError", FailureClass::InternalServer)]
#[case::internal_server_snake("internal_server_error", FailureClass::InternalServer)]
#[case::unsupported_params("UnsupportedParamsError", FailureClass::UnsupportedParams)]
#[case::mid_stream_fallback("MidStreamFallbackError", FailureClass::MidStreamFallback)]
#[case::unrecognized("UnrecognizedError", FailureClass::Unclassified)]
fn skills_routing_maps_provider_error_types_to_failure_classes(
    #[case] name: &str,
    #[case] expected: FailureClass,
) {
    assert_eq!(error_class(Some(name), None), expected, "{name}");
}

#[rstest]
#[case::unclassified(None, FailureClass::Unclassified)]
#[case::bad_request(Some(400), FailureClass::BadRequest)]
#[case::authentication(Some(401), FailureClass::Authentication)]
#[case::permission_denied(Some(403), FailureClass::PermissionDenied)]
#[case::not_found(Some(404), FailureClass::NotFound)]
#[case::request_timeout(Some(408), FailureClass::Timeout)]
#[case::unprocessable(Some(422), FailureClass::UnprocessableEntity)]
#[case::rate_limit(Some(429), FailureClass::RateLimit)]
#[case::internal_server(Some(500), FailureClass::InternalServer)]
#[case::internal_server_boundary(Some(501), FailureClass::InternalServer)]
#[case::bad_gateway(Some(502), FailureClass::BadGateway)]
#[case::service_unavailable(Some(503), FailureClass::ServiceUnavailable)]
#[case::gateway_timeout(Some(504), FailureClass::Timeout)]
#[case::internal_server_max(Some(u16::MAX), FailureClass::InternalServer)]
fn skills_routing_maps_http_statuses_to_failure_classes(
    #[case] status: Option<u16>,
    #[case] expected: FailureClass,
) {
    assert_eq!(error_class(None, status), expected, "{status:?}");
}

#[test]
fn skills_routing_falls_back_to_status_for_an_unknown_error_name() {
    assert_eq!(
        error_class(Some("UnrecognizedError"), Some(429_u16)),
        FailureClass::RateLimit
    );
}
