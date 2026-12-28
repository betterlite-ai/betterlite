use axum::http::{Method, StatusCode};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;

use super::{CONTENT, FILE_PART, FILES, Fixture, ITEM, PURPOSE, request};
use crate::api::batch_create_route::tests::answer_of;
use crate::api::container_file_requests::RequestFailure;
use crate::api::container_file_requests::tests::support::{FakeProcessing, proxy_failure};

#[rstest]
#[case::list(Method::GET, FILES)]
#[case::retrieve(Method::GET, ITEM)]
#[case::delete(Method::DELETE, ITEM)]
#[case::upload(Method::POST, FILES)]
#[case::content(Method::GET, CONTENT)]
#[tokio::test]
async fn error_bodies(#[case] method: Method, #[case] path: &str) {
    let mut fixture = Fixture::new(FakeProcessing::default());
    Arc::get_mut(&mut fixture.access).unwrap().deny = true;
    let (status, body) = answer_of(fixture.send(request(method, path, FILE_PART)).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body.to_string(), r#"{"detail":"Forbidden"}"#);
    assert_eq!(fixture.access.events(), ["check:box:alice:openai"]);
    assert!(fixture.processing.processed().is_empty());
    assert!(fixture.processing.failures().is_empty());
}

#[tokio::test]
async fn forwarding_denial() {
    let mut fixture = Fixture::new(FakeProcessing::default());
    Arc::get_mut(&mut fixture.access).unwrap().refuse_forwarding = true;
    let (status, body) = answer_of(fixture.send(request(Method::GET, ITEM, "")).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "Forbidden");
    assert_eq!(fixture.access.events().len(), 2);
    assert!(fixture.processing.failures().is_empty());
}

#[rstest]
#[case::missing(format!("{PURPOSE}--parts--\r\n"), "Missing required 'file' field")]
#[case::malformed("data".to_owned(), "There was an error parsing the body")]
#[case::scalar_append(format!("{PURPOSE}{}",FILE_PART.replace("name=\"file\"", "name=\"purpose[]\"")), "the form field purpose already holds a scalar, so a purpose[] entry cannot append to it")]
#[case::destination(format!("{}{FILE_PART}", PURPOSE.replace("purpose", "api_base")), "api_base is reserved for server configuration")]
#[case::array_destination(format!("{}{FILE_PART}", PURPOSE.replace("purpose", "base_url[]")), "base_url is reserved for server configuration")]
#[tokio::test]
async fn form_before_access(#[case] input: String, #[case] detail: &str) {
    let mut fixture = Fixture::new(FakeProcessing::default());
    Arc::get_mut(&mut fixture.access).unwrap().deny = true;
    let (status, body) = answer_of(fixture.send(request(Method::POST, FILES, &input)).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], detail);
    assert!(body.get("error").is_none());
    assert!(fixture.access.events().is_empty());
    assert!(fixture.processing.failures().is_empty());
}

#[rstest]
#[case::json(Method::DELETE, ITEM)]
#[case::content(Method::GET, CONTENT)]
#[case::upload(Method::POST, FILES)]
#[tokio::test]
async fn mapped_once(#[case] method: Method, #[case] path: &str) {
    let fixture = Fixture::new(FakeProcessing::failing(proxy_failure()));
    let mapped = ProxyException::new(ProxyExceptionInit {
        message: "provider refused".to_owned(),
        error_type: "bad_request_error".to_owned(),
        code: ExceptionCode::Status(400),
        param: Some("file".to_owned()),
        headers: BTreeMap::from([("x-litellm-call-id".to_owned(), "failed".to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    *fixture.processing.mapped.lock().unwrap() = Some(mapped);
    let response = fixture.send(request(method, path, FILE_PART)).await;
    assert_eq!(response.headers()["x-litellm-call-id"], "failed");
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "bad_request_error");
    assert_eq!(body["error"]["message"], "provider refused");
    assert_eq!(body["error"]["param"], "file");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(
        fixture.processing.failures(),
        [RequestFailure::Process(proxy_failure())]
    );
}
