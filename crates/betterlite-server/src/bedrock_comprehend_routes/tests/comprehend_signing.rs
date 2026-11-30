use axum::http::StatusCode;

use super::support::{
    Harness, compact, json, request_with, send, signed_directly, signed_headers, state_custom,
    state_raw,
};

const BASE_URL: &str = "https://comprehendmedical.us-west-2.amazonaws.com/";
const BODY: &str = r#"{"Text":"hello"}"#;
const TARGET: &str = "ComprehendMedical_20181030.DetectPHI";
const SIGNED_AT_US_WEST: [(&str, &str); 2] = [
    ("Content-Type", "application/x-amz-json-1.1"),
    ("X-Amz-Target", TARGET),
];

fn harness(environment: &[(&str, &str)]) -> Harness {
    Harness::with(environment, "{}", None)
}

#[tokio::test]
async fn comprehend_signing_matches_the_direct_signature() {
    let harness = harness(&[("AWS_REGION", "us-west-2")]);
    let response = send(
        &harness.app,
        request_with(
            "POST",
            "/comprehendmedical/DetectPHI",
            BODY,
            &[("x-caller", "keep")],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let expected = signed_directly(
        "comprehendmedical",
        Some("us-west-2"),
        BASE_URL,
        &compact(BODY),
        &SIGNED_AT_US_WEST,
    );
    let seen = harness.routes.seen();
    assert_eq!(seen[0].headers, signed_headers(&expected));
    assert_eq!(seen[0].endpoint, "DetectPHI");
    assert_eq!(seen[0].target, BASE_URL);
    assert_eq!(seen[0].provider.as_deref(), Some("comprehendmedical"));
    assert_eq!(seen[0].streaming, Some(false));
    assert_eq!(
        harness.credentials.regions(),
        vec![Some(String::from("us-west-2"))]
    );
}

#[tokio::test]
async fn comprehend_signing_forwards_only_the_signed_headers() {
    let harness = harness(&[("AWS_REGION", "us-west-2")]);
    let response = send(
        &harness.app,
        request_with(
            "POST",
            "/comprehendmedical/DetectPHI",
            BODY,
            &[
                ("x-caller", "keep"),
                ("authorization", "Bearer caller"),
                ("x-amz-date", "old"),
                ("host", "caller.example"),
            ],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = &harness.routes.seen()[0].headers;
    assert_eq!(
        headers.get("x-amz-target").map(String::as_str),
        Some(TARGET)
    );
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("application/x-amz-json-1.1")
    );
    assert!(headers.contains_key("x-amz-security-token"));
    assert!(!headers.contains_key("x-caller"));
    assert_ne!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer caller")
    );
    assert_ne!(headers.get("x-amz-date").map(String::as_str), Some("old"));
}

#[tokio::test]
async fn comprehend_signing_keeps_the_signed_bytes_and_the_parsed_object() {
    let spaced = "{ \"Text\" : \"hello\" }";
    let harness = harness(&[("AWS_REGION", "us-west-2")]);
    let response = send(
        &harness.app,
        request_with("POST", "/comprehendmedical/DetectPHI", spaced, &[]),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let serialized = compact(spaced);
    let expected = signed_directly(
        "comprehendmedical",
        Some("us-west-2"),
        BASE_URL,
        &serialized,
        &SIGNED_AT_US_WEST,
    );
    let seen = harness.routes.seen();
    let state = seen[0].state.as_ref().unwrap();
    assert_eq!(state_raw(state), serialized.into_bytes());
    assert_eq!(state_raw(state), expected.body);
    assert_eq!(state_custom(state), json(spaced));
}

#[tokio::test]
async fn comprehend_signing_uses_the_partition_dns_suffix() {
    let harness = harness(&[("AWS_REGION", "cn-north-1")]);
    let response = send(
        &harness.app,
        request_with("POST", "/comprehendmedical/DetectPHI", BODY, &[]),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        harness.routes.seen()[0].target,
        "https://comprehendmedical.cn-north-1.amazonaws.com.cn/"
    );
}
