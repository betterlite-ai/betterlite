#![cfg(test)]

use betterlite_http::proxy::UpstreamResponse;
use http::{HeaderMap, HeaderValue};
use rstest::rstest;

use self::support::{Fixture, answer, token_reply};
use super::error::WorkloadIdentityError;
use super::exchange::token_from_response;

mod support;

mod cases;
mod corpus;
mod decoding;
mod failures;
mod flight;
mod flows;
mod registry;
mod resolution;
mod secrets;

#[rstest]
#[case::grant(400, "invalid_grant")]
#[case::client(401, "invalid_client")]
#[case::scope(403, "invalid_scope")]
#[tokio::test]
async fn oauth_exchange_fields(#[case] status: u16, #[case] name: &str) {
    let body = format!(
        r#"{{"error":"{name}","error_description":"denied","type":"oauth","param":"subject_token","code":"revoked"}}"#
    );
    let fixture = Fixture::new(vec![answer(status, &body), token_reply("unused", "3600")]);
    let config = fixture.config("oauth", "subject");
    let WorkloadIdentityError::OAuth {
        status: actual,
        error,
        message,
    } = fixture.bearer(&config).await.unwrap_err()
    else {
        panic!("expected an OAuth failure");
    };
    assert_eq!(actual, status);
    assert_eq!(message, "denied");
    assert_eq!(error.name.as_deref(), Some(name));
    assert_eq!(error.error_type.as_deref(), Some("oauth"));
    assert_eq!(error.param.as_deref(), Some("subject_token"));
    assert_eq!(error.code.as_deref(), Some("revoked"));
    assert_eq!(
        serde_json::to_string(&error).unwrap(),
        format!(r#""{name}""#)
    );
    assert_eq!(fixture.script.sent(), 1);
}

#[tokio::test]
async fn expired_token_needs_retry() {
    let fixture = Fixture::new(vec![
        token_reply("expired", "0"),
        token_reply("new", "3600"),
    ]);
    let config = fixture.config("expired", "subject");
    assert!(matches!(
        fixture.bearer(&config).await,
        Err(WorkloadIdentityError::TokenUnusable)
    ));
    assert_eq!(fixture.script.sent(), 1);
    assert_eq!(fixture.token(&config).await, "new");
    assert_eq!(fixture.script.sent(), 2);
}

#[test]
fn oauth_response_metadata() {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static("exchange-id"));
    let response = UpstreamResponse {
        status: 401,
        headers,
        body: br#"{"type":"","param":null,"code":"code-only"}"#.to_vec(),
    };
    let WorkloadIdentityError::OAuth { error, message, .. } =
        token_from_response(&response).unwrap_err()
    else {
        panic!("expected an OAuth failure");
    };
    assert_eq!(error.request_id.as_deref(), Some("exchange-id"));
    assert_eq!(error.name, None);
    assert_eq!(error.error_type.as_deref(), Some(""));
    assert_eq!(error.param, None);
    assert_eq!(error.code.as_deref(), Some("code-only"));
    assert_eq!(message, "OAuth authentication error.");
}
