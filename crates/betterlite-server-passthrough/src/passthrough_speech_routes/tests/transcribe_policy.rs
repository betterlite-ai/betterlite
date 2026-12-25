use axum::http::StatusCode;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use rust_decimal::Decimal;

use super::support::{
    AWS_ENV, MEDIA_SETTINGS, OWNER, Options, START_BODY, harness, harness_over, member, refusal,
    request, send,
};
use crate::passthrough_openai_routes::tests::testing::credentials;

const OTHER_BUCKET: &str =
    r#"{"TranscriptionJobName":"job-1","Media":{"MediaFileUri":"s3://other-bucket/a.wav"}}"#;
const ROLE: &str = r#"{"TranscriptionJobName":"job-1","Media":{"MediaFileUri":"s3://media-bucket/a.wav"},"DataAccessRoleArn":"arn:aws:iam::1:role/r"}"#;
const OWNER_TAG: &str = r#"{"TranscriptionJobName":"job-1","Media":{"MediaFileUri":"s3://media-bucket/a.wav"},"Tags":[{"Key":"litellm-owner","Value":"team:x"}]}"#;
const JOB: &str = r#"{"TranscriptionJobName":"job-1"}"#;
const NOT_OWNED: &str = "No transcription job was started through this proxy by the calling key";

const fn options(settings: &'static str, owner: Option<&'static str>) -> Options {
    Options {
        rate: Some(Decimal::ONE),
        settings,
        owner,
        signer_fails: false,
    }
}

#[tokio::test]
async fn an_account_wide_operation_is_admin_only() {
    let harness = harness(AWS_ENV);
    let uri = "/transcribe/ListTranscriptionJobs";
    let refused = send(&harness, request("POST", uri, "{}", member())).await;
    let allowed = send(&harness, request("POST", uri, "{}", master_caller())).await;
    let detail = "ListTranscriptionJobs can access every Transcribe resource in the AWS account; only a proxy admin may call it";
    assert_eq!(refused.refusal(), refusal(403, detail));
    assert_eq!(allowed.status, StatusCode::CREATED);
    assert_eq!(harness.signer.calls().len(), 1);
}

#[rstest]
#[case::outside_bucket(
    MEDIA_SETTINGS,
    OTHER_BUCKET,
    403,
    "Media.MediaFileUri must name a bucket in general_settings.transcribe_media_buckets"
)]
#[case::no_buckets(
    "{}",
    START_BODY,
    403,
    "general_settings.transcribe_media_buckets must list permitted S3 buckets"
)]
#[case::role(
    MEDIA_SETTINGS,
    ROLE,
    403,
    "DataAccessRoleArn and JobExecutionSettings may only be set by a proxy admin"
)]
#[case::owner_tag(
    MEDIA_SETTINGS,
    OWNER_TAG,
    400,
    "The litellm-owner tag is assigned by the proxy"
)]
#[tokio::test]
async fn a_start_job_meets_the_bucket_and_owner_rules(
    #[case] settings: &'static str,
    #[case] body: &str,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let harness = harness_over(credentials(AWS_ENV), options(settings, Some(OWNER)));
    let uri = "/transcribe/StartTranscriptionJob";
    let answer = send(&harness, request("POST", uri, body, member())).await;
    assert_eq!(answer.refusal(), refusal(status, detail));
    assert!(harness.signer.calls().is_empty());
}

#[tokio::test]
async fn an_admin_skips_the_bucket_rules() {
    let harness = harness_over(credentials(AWS_ENV), options("{}", Some(OWNER)));
    let uri = "/transcribe/StartTranscriptionJob";
    let answer = send(
        &harness,
        request("POST", uri, OTHER_BUCKET, master_caller()),
    )
    .await;
    assert_eq!(answer.status, StatusCode::CREATED);
}

#[rstest]
#[case::get_owned("GetTranscriptionJob", Some(OWNER), JOB, 201, "")]
#[case::delete_owned("DeleteTranscriptionJob", Some(OWNER), JOB, 201, "")]
#[case::get_foreign("GetTranscriptionJob", Some("key:other"), JOB, 404, NOT_OWNED)]
#[case::delete_untagged("DeleteTranscriptionJob", None, JOB, 404, NOT_OWNED)]
#[tokio::test]
async fn a_job_is_reached_only_by_its_owner(
    #[case] operation: &str,
    #[case] owner: Option<&'static str>,
    #[case] body: &str,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let harness = harness_over(credentials(AWS_ENV), options(MEDIA_SETTINGS, owner));
    let uri = format!("/transcribe/{operation}");
    let answer = send(&harness, request("POST", &uri, body, member())).await;
    assert_eq!(answer.refusal(), refusal(status, detail));
    assert_eq!(
        harness.lookups.asked(),
        [("us-west-2".to_owned(), "job-1".to_owned())]
    );
}

#[rstest]
#[case::missing("{}")]
#[case::number(r#"{"TranscriptionJobName": 5}"#)]
#[tokio::test]
async fn a_job_name_must_be_a_string(#[case] body: &str) {
    let harness = harness(AWS_ENV);
    let uri = "/transcribe/GetTranscriptionJob";
    let refused = send(&harness, request("POST", uri, body, member())).await;
    let admin = send(&harness, request("POST", uri, body, master_caller())).await;
    let detail = "TranscriptionJobName must be a string";
    assert_eq!(refused.refusal(), refusal(400, detail));
    assert_eq!(admin.status, StatusCode::CREATED);
    assert!(harness.lookups.asked().is_empty());
}
