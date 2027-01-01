#![cfg(test)]

mod error_bodies;
mod json_access;
mod route_aliases;

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Method, Request, StatusCode};
use axum::response::Response;
use betterlite_core::api::request_form::convert::FileTuple;
use betterlite_core::api::request_form::values::FormValue;
use betterlite_openai::api::container_contracts::catalog::{
    ContainerEndpoint, container_endpoints,
};
use betterlite_prompts::arguments::json::{Json, Object};
use rstest::rstest;
use tower::ServiceExt as _;

use super::{ContainerFileRoutes, HandlerKind, handler_kind as select_handler, router};
use crate::api::batch_create_route::tests::answer_of;
use crate::api::container_file_requests::tests::support::{
    FakeAccess, FakeProcessing, bytes_reply, caller, container_requests, json_reply,
};
use crate::api::container_file_requests::{
    ContainerFormValue, ContainerProcessingBody, ContainerRequestData,
};

const FILES: &str = "/containers/box/files";
const ITEM: &str = "/containers/box/files/doc";
const CONTENT: &str = "/containers/box/files/doc/content";
const FILE_PART: &str = "--parts\r\nContent-Disposition: form-data; name=\"file\"; filename=\"data.txt\"\r\nContent-Type: text/plain\r\n\r\nabc\r\n--parts--\r\n";
const PURPOSE: &str =
    "--parts\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nassistants\r\n";

struct Fixture {
    access: Arc<FakeAccess>,
    processing: Arc<FakeProcessing>,
    catalog: Vec<ContainerEndpoint>,
}

impl Fixture {
    fn new(processing: FakeProcessing) -> Self {
        Self {
            access: Arc::new(FakeAccess::granting()),
            processing: Arc::new(processing),
            catalog: container_endpoints().unwrap(),
        }
    }

    async fn send(&self, request: Request<Body>) -> Response {
        let routes = ContainerFileRoutes {
            catalog: self.catalog.clone(),
            requests: container_requests(Arc::clone(&self.access), Arc::clone(&self.processing)),
        };
        router(routes).unwrap().oneshot(request).await.unwrap()
    }
}

fn request(method: Method, path: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "multipart/form-data; boundary=parts")
        .extension(caller("alice"))
        .body(Body::from(body.to_owned()))
        .unwrap()
}

#[rstest]
#[case::list(Method::GET, FILES)]
#[case::upload(Method::POST, FILES)]
#[case::retrieve(Method::GET, ITEM)]
#[case::delete(Method::DELETE, ITEM)]
#[case::content(Method::GET, CONTENT)]
#[tokio::test]
async fn auth_failures(
    #[case] method: Method,
    #[case] path: &str,
    #[values("", "/v1")] prefix: &str,
) {
    let fixture = Fixture::new(FakeProcessing::default());
    let mut call = request(method, &format!("{prefix}{path}"), "malformed");
    call.extensions_mut().clear();
    let (status, body) = answer_of(fixture.send(call).await).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "401");
    assert!(fixture.access.events().is_empty());
    assert!(fixture.processing.processed().is_empty());
}

#[test]
fn handler_kind() {
    let entries = container_endpoints().unwrap();
    let kinds: Vec<_> = entries.iter().map(select_handler).collect();
    assert_eq!(
        kinds,
        [
            HandlerKind::ContainerId,
            HandlerKind::Multipart,
            HandlerKind::ContainerFile,
            HandlerKind::ContainerFile,
            HandlerKind::Binary,
        ]
    );
    let mut invented = entries[4].clone();
    invented.is_multipart = true;
    assert_eq!(select_handler(&invented), HandlerKind::Binary);
    invented.path_params.reverse();
    assert_eq!(select_handler(&invented), HandlerKind::Multipart);
    invented.is_multipart = false;
    assert_eq!(select_handler(&invented), HandlerKind::NoParams);
    invented.path_params = vec!["container_id".to_owned()];
    assert_eq!(select_handler(&invented), HandlerKind::ContainerId);
    invented.path_params.clear();
    assert_eq!(select_handler(&invented), HandlerKind::NoParams);
}

#[rstest]
#[case::list(Method::GET, "/containers/box/files?limit=3&order=desc&limit=001&after=a%2Bb+c&unknown=x&model=bad",
r#"{"query_params":{"limit":"001","order":"desc","after":"a+b c","unknown":"x","model":"bad"},"after":"a+b c","limit":"001","order":"desc","container_id":"cntr-upstream","custom_llm_provider":"openai"}"#)]
#[case::empty(Method::GET, "/v1/containers/box/files?after=&limit=0",
r#"{"query_params":{"after":"","limit":"0"},"after":"","limit":"0","container_id":"cntr-upstream","custom_llm_provider":"openai"}"#)]
#[case::retrieve(Method::GET, "/containers/box/files/doc?limit=7&file_id=fake",
r#"{"query_params":{"limit":"7","file_id":"fake"},"container_id":"cntr-upstream","file_id":"doc","custom_llm_provider":"openai"}"#)]
#[case::delete(Method::DELETE, ITEM,
r#"{"query_params":{},"container_id":"cntr-upstream","file_id":"doc","custom_llm_provider":"openai"}"#)]
#[tokio::test]
async fn json_data(#[case] method: Method, #[case] path: &str, #[case] expected: &str) {
    let mut result = json_reply();
    let answer = Object::from([("has_more".to_owned(), Json::Bool(true))]);
    result.body = ContainerProcessingBody::Json(answer);
    let fixture = Fixture::new(FakeProcessing::replying(result));
    let response = fixture.send(request(method, path, "ignored")).await;
    assert_eq!(response.headers()["x-litellm-call-id"], "call-1");
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["has_more"], true);
    let calls = fixture.processing.processed();
    assert_eq!(
        calls[0].data,
        ContainerRequestData::Json(serde_json::from_str(expected).unwrap())
    );
}

#[rstest]
#[case::csv("data.csv", "text/csv; charset=utf-8")]
#[case::text("log.TXT", "text/plain; charset=utf-8")]
#[case::image("image.png", "image/png")]
#[case::json("data.json", "application/json")]
#[case::unknown("doc", "application/octet-stream")]
#[tokio::test]
async fn binary_response(
    #[case] file: &str,
    #[case] media: &str,
    #[values(false, true)] supplied: bool,
) {
    let bytes = b"\x00\xff\x01";
    let mut result = bytes_reply(bytes);
    let custom = "text/custom";
    if supplied {
        result
            .headers
            .insert(CONTENT_TYPE, HeaderValue::from_static(custom));
    }
    result
        .headers
        .insert("x-result", HeaderValue::from_static("custom"));
    let fixture = Fixture::new(FakeProcessing::replying(result));
    let path = format!("{FILES}/{file}/content");
    let response = fixture.send(request(Method::GET, &path, "")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[CONTENT_TYPE],
        if supplied { custom } else { media }
    );
    assert_eq!(response.headers()["x-litellm-call-id"], "call-1");
    assert_eq!(response.headers()["x-result"], "custom");
    assert_eq!(
        to_bytes(response.into_body(), 100).await.unwrap().as_ref(),
        bytes
    );
    let calls = fixture.processing.processed();
    let ContainerRequestData::Json(data) = &calls[0].data else {
        panic!("expected JSON");
    };
    assert_eq!(data["file_id"].as_str(), Some(file));
}

#[tokio::test]
async fn upload_response() {
    let mut result = json_reply();
    result.body =
        ContainerProcessingBody::Json(serde_json::from_str(r#"{"id":"cfile_1"}"#).unwrap());
    let fixture = Fixture::new(FakeProcessing::replying(result));
    let form = format!(
        "{PURPOSE}--parts\r\nContent-Disposition: form-data; name=\"container_id\"\r\n\r\nfake\r\n--parts\r\nContent-Disposition: form-data; name=\"custom_llm_provider\"\r\n\r\nfake\r\n{FILE_PART}"
    );
    let response = fixture.send(request(Method::POST, FILES, &form)).await;
    assert_eq!(response.headers()["x-litellm-call-id"], "call-1");
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], "cfile_1");
    let calls = fixture.processing.processed();
    assert_eq!(calls[0].route_type, "aupload_container_file");
    assert_eq!(fixture.access.events()[0], "check:box:alice:openai");
    let ContainerRequestData::Form(data) = &calls[0].data else {
        panic!("expected form");
    };
    let text = |value: &str| ContainerFormValue::Field(FormValue::Text(value.to_owned()));
    assert_eq!(data["container_id"], text("cntr-upstream"));
    assert_eq!(data["custom_llm_provider"], text("openai"));
    assert_eq!(data["purpose"], text("assistants"));
    let expected = FileTuple {
        filename: "data.txt".to_owned(),
        content: b"abc".to_vec(),
        content_type: Some("text/plain".to_owned()),
    };
    assert_eq!(data["file"], ContainerFormValue::Single(expected));
}
