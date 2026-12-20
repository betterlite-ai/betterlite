use axum::http::StatusCode;
use rstest::rstest;

use super::support::{Harness, assert_detail, request_with, send};

const SDK_PATH: &str = "/comprehendmedical";
const TARGET_NAME: &str = "X-Amz-Target";
const MISSING_TARGET: &str =
    "Expected an X-Amz-Target header of the form ComprehendMedical_20181030.<Operation>";

fn harness() -> Harness {
    Harness::with(&[("AWS_REGION", "us-east-1")], "{}", None)
}

#[rstest]
#[case("X-Amz-Target")]
#[case("x-amz-target")]
#[case("X-AMZ-TARGET")]
#[tokio::test]
async fn comprehend_sdk_reads_the_target_header_case_insensitively(#[case] name: &str) {
    let harness = harness();
    let response = send(
        &harness.app,
        request_with(
            "POST",
            SDK_PATH,
            "{}",
            &[(name, "ComprehendMedical_20181030.DetectPHI")],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "{name} is read");
    assert_eq!(harness.routes.seen()[0].endpoint, "DetectPHI");
}

#[tokio::test]
async fn comprehend_sdk_without_the_header_answers_400() {
    let harness = harness();
    let response = send(&harness.app, request_with("POST", SDK_PATH, "{}", &[])).await;
    assert_detail(response, StatusCode::BAD_REQUEST, MISSING_TARGET).await;
    assert!(harness.routes.seen().is_empty());
}

#[tokio::test]
async fn comprehend_sdk_answers_400_for_another_prefix() {
    let harness = harness();
    let target = [(TARGET_NAME, "ComprehendMedical_20181031.DetectPHI")];
    let response = send(&harness.app, request_with("POST", SDK_PATH, "{}", &target)).await;
    assert_detail(response, StatusCode::BAD_REQUEST, MISSING_TARGET).await;
}

#[tokio::test]
async fn comprehend_sdk_answers_400_for_an_empty_operation() {
    let harness = harness();
    let target = [(TARGET_NAME, "ComprehendMedical_20181030.")];
    let response = send(&harness.app, request_with("POST", SDK_PATH, "{}", &target)).await;
    assert_detail(response, StatusCode::BAD_REQUEST, MISSING_TARGET).await;
}

#[tokio::test]
async fn comprehend_sdk_answers_400_without_a_dot() {
    let harness = harness();
    let target = [(TARGET_NAME, "ComprehendMedical_20181030")];
    let response = send(&harness.app, request_with("POST", SDK_PATH, "{}", &target)).await;
    assert_detail(response, StatusCode::BAD_REQUEST, MISSING_TARGET).await;
}

#[tokio::test]
async fn comprehend_sdk_keeps_the_dots_after_the_first() {
    let harness = harness();
    let target = [(TARGET_NAME, "ComprehendMedical_20181030.A.B")];
    let response = send(&harness.app, request_with("POST", SDK_PATH, "{}", &target)).await;
    assert_detail(
        response,
        StatusCode::BAD_REQUEST,
        "Unsupported Comprehend Medical operation: A.B. Supported operations: DetectEntitiesV2, DetectPHI, InferICD10CM, InferRxNorm, InferSNOMEDCT",
    )
    .await;
}

#[tokio::test]
async fn comprehend_sdk_forwards_the_operation_to_the_signing_route() {
    let harness = harness();
    let target = [(TARGET_NAME, "ComprehendMedical_20181030.DetectEntitiesV2")];
    let response = send(&harness.app, request_with("POST", SDK_PATH, "{}", &target)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    assert_eq!(seen[0].endpoint, "DetectEntitiesV2");
    assert_eq!(
        seen[0].target,
        "https://comprehendmedical.us-east-1.amazonaws.com/"
    );
    assert_eq!(
        seen[0].headers.get("x-amz-target").map(String::as_str),
        Some("ComprehendMedical_20181030.DetectEntitiesV2")
    );
}
