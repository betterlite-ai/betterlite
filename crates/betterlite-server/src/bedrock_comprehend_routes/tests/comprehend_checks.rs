use axum::http::StatusCode;
use rstest::rstest;

use super::support::{
    Harness, assert_detail, json, request, request_with, send, state_custom, state_raw,
};

const OPERATION: &str = "/comprehendmedical/DetectEntitiesV2";
const SUPPORTED: &str = "DetectEntitiesV2, DetectPHI, InferICD10CM, InferRxNorm, InferSNOMEDCT";
const MISSING_REGION: &str = "AWS region not found. Set AWS_REGION_NAME in the proxy environment.";
const STREAM_MEMBER: &str = "'stream' is not a Comprehend Medical request member";

fn supported_harness(environment: &[(&str, &str)]) -> Harness {
    Harness::with(environment, "{}", None)
}

fn unsupported(operation: &str) -> String {
    format!(
        "Unsupported Comprehend Medical operation: {operation}. Supported operations: {SUPPORTED}"
    )
}

#[tokio::test]
async fn comprehend_checks_unsupported_operation_lists_the_sorted_names() {
    let harness = Harness::new();
    let response = send(
        &harness.app,
        request("POST", "/comprehendmedical/DeleteEntities", "{}"),
    )
    .await;
    assert_detail(
        response,
        StatusCode::BAD_REQUEST,
        &unsupported("DeleteEntities"),
    )
    .await;
    assert!(harness.routes.seen().is_empty());
}

#[tokio::test]
async fn comprehend_checks_the_operation_match_is_case_sensitive() {
    let harness = Harness::new();
    let response = send(
        &harness.app,
        request("POST", "/comprehendmedical/detectentitiesv2", "{}"),
    )
    .await;
    assert_detail(
        response,
        StatusCode::BAD_REQUEST,
        &unsupported("detectentitiesv2"),
    )
    .await;
}

#[tokio::test]
async fn comprehend_checks_a_missing_region_answers_400() {
    let harness = Harness::new();
    let response = send(&harness.app, request("POST", OPERATION, "{}")).await;
    assert_detail(response, StatusCode::BAD_REQUEST, MISSING_REGION).await;
    assert!(harness.credentials.regions().is_empty());
    assert!(harness.routes.seen().is_empty());
}

#[tokio::test]
async fn comprehend_checks_the_region_falls_back_to_aws_region() {
    let harness = supported_harness(&[("AWS_REGION", "us-east-1")]);
    let response = send(&harness.app, request("POST", OPERATION, "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        harness.routes.seen()[0].target,
        "https://comprehendmedical.us-east-1.amazonaws.com/"
    );
    assert_eq!(
        harness.credentials.regions(),
        vec![Some(String::from("us-east-1"))]
    );
}

#[tokio::test]
async fn comprehend_checks_the_region_falls_back_to_aws_default_region() {
    let harness = supported_harness(&[("AWS_DEFAULT_REGION", "eu-west-3")]);
    let response = send(&harness.app, request("POST", OPERATION, "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        harness.routes.seen()[0].target,
        "https://comprehendmedical.eu-west-3.amazonaws.com/"
    );
}

#[tokio::test]
async fn comprehend_checks_aws_region_name_comes_first() {
    let harness = supported_harness(&[
        ("AWS_DEFAULT_REGION", "eu-west-3"),
        ("AWS_REGION", "us-east-1"),
        ("AWS_REGION_NAME", "ap-south-1"),
    ]);
    let response = send(&harness.app, request("POST", OPERATION, "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        harness.routes.seen()[0].target,
        "https://comprehendmedical.ap-south-1.amazonaws.com/"
    );
}

#[tokio::test]
async fn comprehend_checks_an_empty_region_name_is_skipped() {
    let harness = supported_harness(&[("AWS_REGION_NAME", ""), ("AWS_REGION", "us-east-1")]);
    let response = send(&harness.app, request("POST", OPERATION, "{}")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        harness.routes.seen()[0].target,
        "https://comprehendmedical.us-east-1.amazonaws.com/"
    );
}

#[tokio::test]
async fn comprehend_checks_an_invalid_json_body_answers_its_own_message() {
    let harness = supported_harness(&[("AWS_REGION", "us-east-1")]);
    let response = send(&harness.app, request("POST", OPERATION, "{")).await;
    assert_detail(
        response,
        StatusCode::BAD_REQUEST,
        "the request body is not valid JSON",
    )
    .await;
    assert!(harness.routes.seen().is_empty());
}

#[tokio::test]
async fn comprehend_checks_a_non_object_body_answers_the_lite_message() {
    let harness = supported_harness(&[("AWS_REGION", "us-east-1")]);
    let response = send(&harness.app, request("POST", OPERATION, "[1,2]")).await;
    assert_detail(
        response,
        StatusCode::BAD_REQUEST,
        "Request body must be a JSON object",
    )
    .await;
    assert!(harness.routes.seen().is_empty());
}

#[rstest]
#[case(r#"{"stream":false}"#)]
#[case(r#"{"stream":null}"#)]
#[case(r#"{"stream":1}"#)]
#[tokio::test]
async fn comprehend_checks_a_stream_key_is_rejected_whatever_its_value(#[case] body: &str) {
    let harness = supported_harness(&[("AWS_REGION", "us-east-1")]);
    let response = send(&harness.app, request("POST", OPERATION, body)).await;
    assert_detail(response, StatusCode::BAD_REQUEST, STREAM_MEMBER).await;
    assert!(harness.routes.seen().is_empty());
    assert!(harness.credentials.regions().is_empty());
}

// B1100 reads the body by content type, so the request's own content type must reach it
#[tokio::test]
async fn comprehend_checks_the_body_read_receives_the_content_type() {
    let harness = supported_harness(&[("AWS_REGION", "us-east-1")]);
    let response = send(
        &harness.app,
        request_with(
            "POST",
            OPERATION,
            r#"{"a":1}"#,
            &[("content-type", "multipart/form-data; boundary=zzz")],
        ),
    )
    .await;
    assert_detail(
        response,
        StatusCode::BAD_REQUEST,
        "the multipart form body was not decoded",
    )
    .await;
    assert!(harness.routes.seen().is_empty());
}

#[tokio::test]
async fn comprehend_checks_the_operation_runs_before_the_region() {
    let harness = Harness::new();
    let response = send(
        &harness.app,
        request("POST", "/comprehendmedical/Nope", "{}"),
    )
    .await;
    assert_detail(response, StatusCode::BAD_REQUEST, &unsupported("Nope")).await;
}

#[tokio::test]
async fn comprehend_checks_the_region_runs_before_the_body() {
    let harness = Harness::new();
    let response = send(&harness.app, request("POST", OPERATION, "{")).await;
    assert_detail(response, StatusCode::BAD_REQUEST, MISSING_REGION).await;
}

#[tokio::test]
async fn comprehend_checks_an_empty_body_is_an_empty_object() {
    let harness = supported_harness(&[("AWS_REGION", "us-east-1")]);
    let response = send(&harness.app, request("POST", OPERATION, "")).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    let state = seen[0].state.as_ref().unwrap();
    assert_eq!(state_raw(state), b"{}".to_vec());
    assert_eq!(state_custom(state), json("{}"));
}
