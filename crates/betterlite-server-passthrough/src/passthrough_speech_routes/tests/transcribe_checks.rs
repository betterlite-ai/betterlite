use axum::http::StatusCode;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_transcribe::operations::transcribe_operations;
use rstest::rstest;
use rust_decimal::Decimal;

use super::support::{
    AWS_ENV, MEDIA_SETTINGS, OWNER, Options, START_BODY, harness, harness_over, member, refusal,
    request, send,
};
use crate::passthrough_openai_routes::tests::testing::{
    credentials, credentials_with_secrets, environment_map, manager_secrets,
};

const LISTING: &str = "/transcribe/ListTranscriptionJobs";
const STREAM_MEMBER: &str = "'stream' is not an Amazon Transcribe request member";
const AAC_BODY: &str =
    r#"{"TranscriptionJobName":"job-1","Media":{"MediaFileUri":"s3://media-bucket/a.aac"}}"#;

#[rstest]
#[case::unknown("Nope")]
#[case::other_case("starttranscriptionjob")]
#[tokio::test]
async fn an_unknown_operation_is_refused_first(#[case] operation: &str) {
    let harness = harness(&[]);
    let uri = format!("/transcribe/{operation}");
    let answer = send(&harness, request("POST", &uri, "not json", master_caller())).await;
    let names: Vec<&str> = transcribe_operations().into_iter().collect();
    let detail = format!(
        "Unsupported Amazon Transcribe operation: {operation}. Supported operations: {}",
        names.join(", ")
    );
    assert_eq!(answer.refusal(), refusal(400, &detail));
    assert!(harness.bodies.reads().is_empty());
}

#[tokio::test]
async fn a_missing_region_is_refused_before_the_body() {
    let harness = harness(&[("AWS_REGION_NAME", ""), ("AWS_REGION", "")]);
    let answer = send(
        &harness,
        request("POST", LISTING, "not json", master_caller()),
    )
    .await;
    let detail = "AWS region not found. Set AWS_REGION_NAME in the proxy environment.";
    assert_eq!(answer.refusal(), refusal(400, detail));
    assert!(harness.bodies.reads().is_empty());
}

#[rstest]
#[case::name_first(&[("AWS_REGION_NAME", "us-west-2"), ("AWS_REGION", "eu-west-1"), ("AWS_DEFAULT_REGION", "ap-south-1")], "us-west-2")]
#[case::empty_name(&[("AWS_REGION_NAME", ""), ("AWS_REGION", "eu-west-1"), ("AWS_DEFAULT_REGION", "ap-south-1")], "eu-west-1")]
#[case::default_last(&[("AWS_DEFAULT_REGION", "ap-south-1")], "ap-south-1")]
#[tokio::test]
async fn the_region_is_the_first_set_name(
    #[case] environment: &[(&str, &str)],
    #[case] region: &str,
) {
    let harness = harness(environment);
    let answer = send(&harness, request("POST", LISTING, "{}", master_caller())).await;
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(harness.signer.calls()[0].region, region);
}

#[tokio::test]
async fn every_region_name_is_read_in_order() {
    let (secrets, manager) = manager_secrets(environment_map(&[]), &[("AWS_REGION", "eu-west-1")]);
    let harness = harness_over(credentials_with_secrets(secrets), Options::default());
    let answer = send(&harness, request("POST", LISTING, "{}", master_caller())).await;
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(
        manager.reads(),
        ["AWS_REGION_NAME", "AWS_REGION", "AWS_DEFAULT_REGION"]
    );
    assert_eq!(harness.signer.calls()[0].region, "eu-west-1");
}

#[rstest]
#[case::invalid(
    "{not json",
    "Request body must be valid JSON: the request body is not valid JSON"
)]
#[case::array("[1, 2]", "Request body must be a JSON object")]
#[case::stream_false(r#"{"stream": false}"#, STREAM_MEMBER)]
#[case::stream_null(r#"{"stream": null}"#, STREAM_MEMBER)]
#[tokio::test]
async fn the_body_is_an_object_without_stream(#[case] body: &str, #[case] detail: &str) {
    let harness = harness(AWS_ENV);
    let answer = send(&harness, request("POST", LISTING, body, master_caller())).await;
    assert_eq!(answer.refusal(), refusal(400, detail));
    assert_eq!(harness.bodies.reads(), ["json"]);
    assert!(harness.signer.calls().is_empty());
}

#[rstest]
#[case::unpriced_operation(
    "StartCallAnalyticsJob",
    Some(Decimal::ONE),
    START_BODY,
    "StartCallAnalyticsJob has no supported audio rate; only StartTranscriptionJob is priced"
)]
#[case::no_rate(
    "StartTranscriptionJob",
    None,
    START_BODY,
    "transcribe/StartTranscriptionJob has no input_cost_per_second, so this job cannot be budgeted"
)]
#[case::wrong_format(
    "StartTranscriptionJob",
    Some(Decimal::ONE),
    AAC_BODY,
    "Media format must be measurable as one of flac, mp3, ogg, wav"
)]
#[tokio::test]
async fn an_unpriceable_job_is_refused_before_the_admin_check(
    #[case] operation: &str,
    #[case] rate: Option<Decimal>,
    #[case] body: &str,
    #[case] detail: &str,
) {
    let options = Options {
        rate,
        settings: MEDIA_SETTINGS,
        owner: Some(OWNER),
        signer_fails: false,
    };
    let harness = harness_over(credentials(AWS_ENV), options);
    let uri = format!("/transcribe/{operation}");
    let answer = send(&harness, request("POST", &uri, body, member())).await;
    assert_eq!(answer.refusal(), refusal(400, detail));
}
