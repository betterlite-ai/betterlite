use std::sync::Arc;

use axum::http::{Method, StatusCode};
use betterlite_core::api::container_ownership::errors::ContainerOwnershipError;

use super::support::{Call, FakeOwners, Fakes, reply};
use super::{CONTAINER, json};
use crate::api::container_file_requests::RequestFailure;
use crate::api::container_file_requests::tests::support::{
    FakeAccess, FakeProcessing, caller, proxy_failure,
};
use crate::api::container_routes::error::OwnerError;

#[tokio::test]
async fn a_processing_failure_is_the_mapped_exception() {
    let fakes = Fakes::new(FakeProcessing::failing(proxy_failure()));
    let call = Call::new(Method::POST, "/v1/containers", r#"{"name":"box"}"#);
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "mapped failure");
    assert_eq!(body["error"]["type"], "internal_server_error");
    let failures = fakes.processing.failures();
    assert_eq!(failures, vec![RequestFailure::Process(proxy_failure())]);
    assert!(fakes.owners.recorded().is_empty());
}

#[tokio::test]
async fn a_denial_is_a_plain_detail() {
    let mut access = FakeAccess::granting();
    access.deny = true;
    let mut fakes = Fakes::new(FakeProcessing::default());
    fakes.access = Arc::new(access);
    let (status, body) = fakes
        .send(
            Call::new(Method::DELETE, "/containers/cntr_1", ""),
            Some(caller("mallory")),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, json(r#"{"detail":"Forbidden"}"#));
    assert!(body.get("error").is_none());
}

#[tokio::test]
async fn an_untrackable_container_is_a_plain_500_detail() {
    let mut fakes = Fakes::new(FakeProcessing::replying(reply(CONTAINER)));
    let error = OwnerError::Ownership(ContainerOwnershipError::ConflictingPurpose);
    fakes.owners = Arc::new(FakeOwners::failing(error));
    let call = Call::new(Method::POST, "/containers", "{}");
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, json(r#"{"detail":"Unable to track container"}"#));
    assert!(fakes.processing.failures().is_empty());
}

#[tokio::test]
async fn invalid_body_never_processes() {
    let fakes = Fakes::new(FakeProcessing::default());
    let call = Call::new(Method::POST, "/containers", "{");
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "request_body");
    assert_eq!(body["error"]["code"], "400");
    assert!(fakes.processing.processed().is_empty());
    assert!(fakes.processing.failures().is_empty());
    assert!(fakes.owners.recorded().is_empty());
}

#[tokio::test]
async fn second_page_failure_maps_once() {
    let pages = vec![Ok(reply(r#"{"data":[]}"#)), Err(proxy_failure())];
    let fakes = Fakes::new(FakeProcessing::queued(pages));
    let call = Call::new(Method::GET, "/containers", "");
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["message"], "mapped failure");
    assert_eq!(fakes.processing.processed().len(), 2);
    assert_eq!(
        fakes.processing.failures(),
        vec![RequestFailure::Process(proxy_failure())]
    );
}

#[tokio::test]
async fn cannot_forge_ownership() {
    let fakes = Fakes::new(FakeProcessing::default());
    let call = Call::new(
        Method::POST,
        "/containers",
        r#"{"name":"box","mock_response":{"id":"cntr_victim"}}"#,
    );
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"],
        "mock_response is reserved for server configuration"
    );
    assert!(fakes.processing.processed().is_empty());
    assert!(fakes.owners.recorded().is_empty());
}

#[tokio::test]
async fn provider_must_be_text() {
    let fakes = Fakes::new(FakeProcessing::default());
    let call = Call::new(
        Method::POST,
        "/containers",
        r#"{"name":"box","custom_llm_provider":42}"#,
    );
    let (status, body) = fakes.send(call, Some(caller("alice"))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "custom_llm_provider must be a string");
    assert!(fakes.processing.processed().is_empty());
}
