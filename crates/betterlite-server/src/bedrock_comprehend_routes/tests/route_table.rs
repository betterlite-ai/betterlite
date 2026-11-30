use axum::http::StatusCode;
use rstest::rstest;

use super::support::{Harness, request, request_with, send};

const AGENT_ENDPOINT: &str = "/bedrock/agents/x";
const COMPREHEND_OPERATION: &str = "/comprehendmedical/DetectEntitiesV2";
const COMPREHEND_SDK: &str = "/comprehendmedical";
const SDK_TARGET: &str = "ComprehendMedical_20181030.DetectEntitiesV2";

fn harness() -> Harness {
    Harness::with(&[("AWS_REGION_NAME", "us-west-2")], "{}", None)
}

#[rstest]
#[case("GET")]
#[case("POST")]
#[case("PUT")]
#[case("DELETE")]
#[case("PATCH")]
#[tokio::test]
async fn route_table_bedrock_serves_all_five_methods(#[case] method: &str) {
    let harness = harness();
    let response = send(&harness.app, request(method, AGENT_ENDPOINT, "{}")).await;
    assert_eq!(response.status(), StatusCode::OK, "{method} is served");
    assert_eq!(harness.routes.seen().len(), 1);
}

// Starlette adds HEAD to every GET route, and axum serves HEAD through the GET endpoint
#[tokio::test]
async fn route_table_bedrock_serves_head_through_the_get_route() {
    let harness = harness();
    let response = send(&harness.app, request("HEAD", AGENT_ENDPOINT, "")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(harness.routes.seen().len(), 1);
}

// Starlette's path convertor matches an empty endpoint; the axum wildcard needs one character
#[rstest]
#[case("/bedrock")]
#[case("/bedrock/")]
#[tokio::test]
async fn route_table_bedrock_needs_an_endpoint_after_the_slash(#[case] uri: &str) {
    let harness = harness();
    let response = send(&harness.app, request("POST", uri, "{}")).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(harness.routes.seen().is_empty());
}

#[tokio::test]
async fn route_table_comprehend_operation_serves_post() {
    let harness = harness();
    let response = send(&harness.app, request("POST", COMPREHEND_OPERATION, "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[rstest]
#[case("GET")]
#[case("PUT")]
#[case("DELETE")]
#[case("PATCH")]
#[tokio::test]
async fn route_table_comprehend_operation_refuses_other_methods(#[case] method: &str) {
    let harness = harness();
    let response = send(&harness.app, request(method, COMPREHEND_OPERATION, "{}")).await;
    assert_eq!(
        response.status(),
        StatusCode::METHOD_NOT_ALLOWED,
        "{method} is refused"
    );
}

#[tokio::test]
async fn route_table_comprehend_sdk_serves_post() {
    let harness = harness();
    let target = [("x-amz-target", SDK_TARGET)];
    let response = send(
        &harness.app,
        request_with("POST", COMPREHEND_SDK, "{}", &target),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[rstest]
#[case("GET")]
#[case("PUT")]
#[case("DELETE")]
#[case("PATCH")]
#[tokio::test]
async fn route_table_comprehend_sdk_refuses_other_methods(#[case] method: &str) {
    let harness = harness();
    let target = [("x-amz-target", SDK_TARGET)];
    let response = send(
        &harness.app,
        request_with(method, COMPREHEND_SDK, "{}", &target),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::METHOD_NOT_ALLOWED,
        "{method} is refused"
    );
}

#[tokio::test]
async fn route_table_comprehend_paths_do_not_reach_the_bedrock_processor() {
    let harness = harness();
    let response = send(
        &harness.app,
        request_with(
            "POST",
            COMPREHEND_SDK,
            "{}",
            &[("x-amz-target", SDK_TARGET)],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(harness.processor.calls().is_empty());
    assert_eq!(
        harness.routes.seen()[0].provider.as_deref(),
        Some("comprehendmedical")
    );
}
