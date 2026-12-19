use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_error::envelope::WireField;
use rstest::rstest;

use crate::api::rerank_routes::failure::{decimal_status, wire_text};

use super::{
    BODY, PATH, Reject, error_body, error_param_is_null, error_text, exchange, harness, header,
    request, response,
};

async fn reject_with(reject: Reject, call_id: Option<&str>) -> (StatusCode, Vec<u8>, Vec<String>) {
    let fixture = harness(Ok(response(BTreeMap::new())), Some(reject));
    let (status, headers, bytes) = exchange(fixture.state, request(PATH, BODY, call_id)).await;
    assert_eq!(header(&headers, "x-litellm-call-id").as_deref(), call_id);
    (status, bytes, fixture.recorder.events())
}

#[rstest]
#[case::bad_request(400_u16, "invalid_request_error")]
#[case::unauthenticated(401, "authentication_error")]
#[case::forbidden(403, "permission_error")]
#[case::rate_limited(429, "rate_limit_error")]
#[tokio::test]
async fn http_exception_statuses_map_to_their_openai_types(
    #[case] status: u16,
    #[case] kind: &str,
) {
    let reject = Reject::Http(status, String::from("blocked"));
    let (answered, bytes, events) = reject_with(reject, Some("request-id")).await;
    assert_eq!(answered, status);
    let error = error_body(&bytes);
    assert_eq!(error_text(&error, "type"), kind, "status {status}");
    assert!(error_param_is_null(&error));
    assert_eq!(error_text(&error, "code"), status.to_string());
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("failure:"))
            .count(),
        1
    );
    assert!(!events.iter().any(|event| event.starts_with("status:")));
}

#[tokio::test]
async fn a_generic_exception_answers_500_internal_server_error() {
    let reject = Reject::Other(String::from("sentinel"));
    let (status, bytes, events) = reject_with(reject, Some("request-id")).await;
    assert_eq!(status, 500);
    let error = error_body(&bytes);
    assert_eq!(error_text(&error, "type"), "internal_server_error");
    assert_eq!(error_text(&error, "message"), "sentinel");
    assert_eq!(error_text(&error, "code"), "500");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("failure:"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_supplied_proxy_type_and_param_survive() {
    let reject = Reject::Proxy {
        error_type: String::from("provider_error"),
        param: Some(String::from("query")),
        code: 400,
    };
    let (status, bytes, _events) = reject_with(reject, Some("request-id")).await;
    assert_eq!(status, 400);
    let error = error_body(&bytes);
    assert_eq!(error_text(&error, "type"), "provider_error");
    assert_eq!(error_text(&error, "param"), "query");
    assert_eq!(error_text(&error, "message"), "sentinel");
}

#[tokio::test]
async fn literal_none_type_and_param_are_normalized() {
    let reject = Reject::Proxy {
        error_type: String::from("None"),
        param: Some(String::from("None")),
        code: 400,
    };
    let (status, bytes, _events) = reject_with(reject, Some("request-id")).await;
    assert_eq!(status, 400);
    let error = error_body(&bytes);
    assert_eq!(error_text(&error, "type"), "invalid_request_error");
    assert!(error_param_is_null(&error));
}

#[tokio::test]
async fn a_proxy_exception_code_of_409_keeps_its_status() {
    let reject = Reject::Proxy {
        error_type: String::from("None"),
        param: None,
        code: 409,
    };
    let (status, bytes, _events) = reject_with(reject, Some("request-id")).await;
    assert_eq!(status, 409);
    assert_eq!(error_text(&error_body(&bytes), "code"), "409");
}

#[test]
fn the_wire_text_reads_only_text_fields() {
    assert_eq!(
        wire_text(WireField::Text(String::from("invalid_request_error"))),
        Some(String::from("invalid_request_error"))
    );
    assert_eq!(wire_text(WireField::Null), None);
    assert_eq!(wire_text(WireField::MISSING), None);
}

#[test]
fn the_decimal_status_reads_only_digit_strings() {
    assert_eq!(decimal_status("409"), Some(409));
    assert_eq!(decimal_status("+409"), None);
    assert_eq!(decimal_status(""), None);
    assert_eq!(decimal_status("4a"), None);
}

#[tokio::test]
async fn a_generated_call_id_is_reused_by_failure_logging_and_the_response() {
    let reject = Reject::Http(400, String::from("blocked"));
    let fixture = harness(Ok(response(BTreeMap::new())), Some(reject));
    let (status, headers, _bytes) = exchange(fixture.state, request(PATH, BODY, None)).await;
    assert_eq!(status, 400);
    let generated = header(&headers, "x-litellm-call-id").expect("the request id header");
    assert!(!generated.is_empty());
    let events = fixture.recorder.events();
    assert!(
        events.contains(&format!("failure-call-id:{generated}")),
        "{events:?}"
    );
}
