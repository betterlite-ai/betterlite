use std::collections::BTreeMap;

use axum::http::StatusCode;
use betterlite_error::proxy_exception::ProxyException;

use super::super::core::relay_result;
use super::super::deps::RelayError;
use super::super::error::VertexRouteError;
use super::support::{Fakes, body_text, call, call_authed, error_envelope, request};

const URI: &str = "/vertex_ai/v1/projects/url-project/locations/us-central1/publishers/google/models/m:generateContent";

fn exception(message: &str) -> ProxyException {
    ProxyException {
        message: message.to_owned(),
        error_type: "rate_limit_error".to_owned(),
        param: Some("model".to_owned()),
        code: "429".to_owned(),
        openai_code: Some("429".to_owned()),
        headers: BTreeMap::from([("x-request-id".to_owned(), "rid-1".to_owned())]),
        provider_specific_fields: BTreeMap::new(),
    }
}

fn no_credentials(project: &str, location: &str, error: &str) -> String {
    format!(
        "No credentials found on proxy for project_name={project} + location={location}, check `/model/info` for allowed project + region combinations with `use_in_pass_through: true`. Headers were passed through directly but request failed with error: {error}"
    )
}

#[tokio::test]
async fn a_passed_through_error_carries_the_no_credentials_text() {
    let fakes = Fakes::new();
    fakes
        .relay
        .fail(RelayError::Proxy(Box::new(exception("upstream failed"))));
    let response = call_authed(&fakes, request("POST", URI)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers().get("x-request-id").unwrap(), "rid-1");
    let error = error_envelope(&body_text(response).await).error;
    assert_eq!(
        error.message,
        no_credentials("url-project", "us-central1", "upstream failed")
    );
    assert_eq!(error.error_type, "rate_limit_error");
    assert_eq!(error.param.as_deref(), Some("model"));
    assert_eq!(error.code.as_deref(), Some("429"));
}

#[test]
fn without_passed_through_headers_the_message_is_kept() {
    let original = exception("upstream failed");
    let result = relay_result(
        Err(RelayError::Proxy(Box::new(original.clone()))),
        false,
        Some("p"),
        Some("l"),
    );
    let Err(VertexRouteError::Relay(error)) = result else {
        panic!("the relay's proxy error is returned");
    };
    let RelayError::Proxy(failure) = *error else {
        panic!("the relay's proxy error is returned");
    };
    assert_eq!(*failure, original);
}

#[tokio::test]
async fn a_missing_project_prints_as_none() {
    let fakes = Fakes::new();
    fakes
        .relay
        .fail(RelayError::Proxy(Box::new(exception("upstream failed"))));
    let uri = "/vertex_ai/discovery/v1/locations/us-central1/operations";
    let response = call(fakes.deps(), request("POST", uri)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let error = error_envelope(&body_text(response).await).error;
    assert_eq!(
        error.message,
        no_credentials("None", "us-central1", "upstream failed")
    );
}

#[tokio::test]
async fn another_relay_failure_is_the_internal_server_error() {
    let fakes = Fakes::new();
    fakes
        .relay
        .fail(RelayError::Other("upstream exploded".to_owned()));
    let response = call_authed(&fakes, request("POST", URI)).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = error_envelope(&body_text(response).await).error;
    assert_eq!(error.message, "Internal server error");
    assert_eq!(error.error_type, "internal_server_error");
}

#[tokio::test]
async fn an_auth_error_is_not_rewritten() {
    let fakes = Fakes::new();
    fakes.key.reject("Authentication Error");
    fakes
        .relay
        .fail(RelayError::Proxy(Box::new(exception("upstream failed"))));
    let response = call_authed(&fakes, request("POST", URI)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let error = error_envelope(&body_text(response).await).error;
    assert_eq!(error.message, "Authentication Error");
    assert!(fakes.relay.seen().is_empty());
}
