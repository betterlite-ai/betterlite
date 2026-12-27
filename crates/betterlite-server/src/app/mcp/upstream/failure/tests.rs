#![cfg(test)]

use betterlite_mcp::client::cleanup::http_client::ResponseHead;
use betterlite_mcp::client::http_transport::capture::{CaptureRecord, Exchange};
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_mcp::mcp::debug::preview::describe_upstream_http_failure;
use betterlite_server_mcp::mcp::debug::preview::upstream::UpstreamFailure as _;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use http::{HeaderMap, HeaderValue, Method};
use rstest::rstest;
use url::Url;

use super::Diagnostic;

fn refused() -> McpHttpError {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer orchid"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let exchange = Exchange {
        method: Method::POST,
        url: Url::parse("https://user:pass@example.org/private?key=hidden#frag").unwrap(),
        request_headers: headers,
        request_body: Bytes::from_static(br#"{"message":"orchid"}"#),
        status: 403,
        response_headers: HeaderMap::new(),
    };
    let mut response = HeaderMap::new();
    response.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    McpHttpError::Status(Box::new(ResponseHead {
        status: 403,
        headers: response,
        capture: Some(CaptureRecord {
            exchange,
            preview: "masked refusal".to_owned(),
        }),
    }))
}

#[rstest]
#[case::http(Diagnostic::from(&refused()))]
#[case::sdk(Diagnostic::from(&SdkError::from(refused())))]
fn describes_refused_post(#[case] diagnostic: Diagnostic) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    assert_eq!(
        diagnostic.response().unwrap().headers[WWW_AUTHENTICATE],
        "Bearer"
    );
    assert!(diagnostic.cause().is_none());
    assert_eq!(
        describe_upstream_http_failure(&diagnostic, &redactor).unwrap(),
        r#"POST https://example.org/ -> HTTP 403 | request headers: content-type=application/json | request body: {"message":"REDACTED"} | response body: masked refusal"#
    );
}

#[test]
fn status_without_capture() {
    let head = ResponseHead {
        status: 502,
        headers: HeaderMap::new(),
        capture: None,
    };
    let diagnostic = Diagnostic::from(&McpHttpError::Status(Box::new(head)));
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    assert_eq!(
        describe_upstream_http_failure(&diagnostic, &redactor).unwrap(),
        "HTTP 502 | request unavailable"
    );
}

#[rstest]
#[case::http(Diagnostic::from(&McpHttpError::BodyTooLarge {limit: 5}))]
#[case::sdk(Diagnostic::from(&SdkError::SessionClosed))]
#[case::invalid_status(Diagnostic::from(&McpHttpError::Status(Box::new(ResponseHead {
    status: 17, headers: HeaderMap::new(), capture: None
}))))]
fn response_absent(#[case] diagnostic: Diagnostic) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    assert!(diagnostic.response().is_none());
    assert!(diagnostic.cause().is_none());
    assert!(describe_upstream_http_failure(&diagnostic, &redactor).is_none());
}
