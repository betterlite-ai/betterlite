use std::collections::BTreeMap;

use axum::http::StatusCode;
use rstest::rstest;

use betterlite_error::proxy_exception::ProxyException;

use super::support::{Harness, body_json, request, request_with, send};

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

#[tokio::test]
async fn route_table_a_pass_through_exception_answers_the_proxy_exception() {
    let harness = harness();
    harness.routes.fail_with(ProxyException {
        message: String::from("slow down"),
        error_type: String::from("rate_limit_error"),
        param: Some(String::from("model")),
        code: String::from("429"),
        openai_code: Some(String::from("429")),
        headers: BTreeMap::from([(String::from("x-litellm-call-id"), String::from("call-1"))]),
        provider_specific_fields: BTreeMap::new(),
    });
    let response = send(&harness.app, request("POST", AGENT_ENDPOINT, "{}")).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response
            .headers()
            .get("x-litellm-call-id")
            .and_then(|value| value.to_str().ok()),
        Some("call-1")
    );
    let body = body_json(response).await;
    let error = body.get("error").unwrap();
    assert_eq!(
        error.get("message").and_then(|value| value.as_str()),
        Some("slow down")
    );
    assert_eq!(
        error.get("type").and_then(|value| value.as_str()),
        Some("rate_limit_error")
    );
    assert_eq!(
        error.get("param").and_then(|value| value.as_str()),
        Some("model")
    );
    assert_eq!(
        error.get("code").and_then(|value| value.as_str()),
        Some("429")
    );
}
