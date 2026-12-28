use axum::http::{HeaderName, HeaderValue, StatusCode};
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;

use super::support::{AWS_ENV, harness, refusal, request, send};

const MALFORMED: &str = "Expected an X-Amz-Target header of the form Transcribe.<Operation>";

#[rstest]
#[case::canonical("X-Amz-Target")]
#[case::upper("X-AMZ-TARGET")]
#[tokio::test]
async fn the_target_header_names_the_operation(#[case] name: &str) {
    let harness = harness(AWS_ENV);
    let mut call = request("POST", "/transcribe", "{}", master_caller());
    let header = HeaderName::from_bytes(name.as_bytes()).expect("the header name parses");
    let value = HeaderValue::from_static("Transcribe.ListTranscriptionJobs");
    call.headers_mut().insert(header, value);
    let answer = send(&harness, call).await;
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(harness.relay.calls()[0].endpoint, "ListTranscriptionJobs");
}

#[rstest]
#[case::missing(None)]
#[case::wrong_prefix(Some("Comprehend.ListTranscriptionJobs"))]
#[case::prefix_case(Some("transcribe.ListTranscriptionJobs"))]
#[case::empty_operation(Some("Transcribe."))]
#[case::no_dot(Some("TranscribeListTranscriptionJobs"))]
#[tokio::test]
async fn a_malformed_target_is_refused(#[case] target: Option<&'static str>) {
    let harness = harness(AWS_ENV);
    let mut call = request("POST", "/transcribe", "{}", master_caller());
    if let Some(text) = target {
        call.headers_mut()
            .insert("x-amz-target", HeaderValue::from_static(text));
    }
    let answer = send(&harness, call).await;
    assert_eq!(answer.refusal(), refusal(400, MALFORMED));
    assert!(harness.bodies.reads().is_empty());
}

#[tokio::test]
async fn the_split_is_at_the_first_dot() {
    let harness = harness(AWS_ENV);
    let mut call = request("POST", "/transcribe", "{}", master_caller());
    let value = HeaderValue::from_static("Transcribe.ListTranscriptionJobs.Extra");
    call.headers_mut().insert("x-amz-target", value);
    let answer = send(&harness, call).await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST);
    assert!(answer.detail.is_some_and(|detail| {
        detail.starts_with("Unsupported Amazon Transcribe operation: ListTranscriptionJobs.Extra. ")
    }));
}
