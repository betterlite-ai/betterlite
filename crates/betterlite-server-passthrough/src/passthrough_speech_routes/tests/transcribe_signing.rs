use axum::body::Bytes;
use axum::http::StatusCode;
use betterlite_server_base::auth_context::testing::master_caller;
use rust_decimal::Decimal;

use super::support::{
    AWS_ENV, MEDIA_SETTINGS, OWNER, Options, SIGNATURE, START_BODY, harness, harness_over,
    header_pairs, json, member, request, send,
};
use crate::passthrough_openai_routes::tests::testing::credentials;

const TAGGED: &str = r#"{"TranscriptionJobName":"job-1","Media":{"MediaFileUri":"s3://media-bucket/a.wav"},"LanguageCode":"en-US","Tags":[{"Key":"litellm-owner","Value":"key:hashed-key"}]}"#;

fn signing_headers(operation: &str) -> Vec<(String, String)> {
    vec![
        (
            "Content-Type".to_owned(),
            "application/x-amz-json-1.1".to_owned(),
        ),
        ("X-Amz-Target".to_owned(), format!("Transcribe.{operation}")),
    ]
}

#[tokio::test]
async fn a_start_job_signs_and_relays_the_tagged_body() {
    let harness = harness(AWS_ENV);
    let uri = "/transcribe/StartTranscriptionJob";
    let answer = send(&harness, request("POST", uri, START_BODY, member())).await;
    let signing = harness.signer.calls();
    let relayed = harness.relay.calls();
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(signing[0].region, "us-west-2");
    assert_eq!(
        signing[0].url,
        "https://transcribe.us-west-2.amazonaws.com/"
    );
    assert_eq!(signing[0].headers, signing_headers("StartTranscriptionJob"));
    assert_eq!(json(&signing[0].body), json(TAGGED));
    assert_eq!(relayed[0].custom_body, Some(json(TAGGED)));
    let signed_bytes = Bytes::from(format!("signed:{}", signing[0].body));
    assert_eq!(relayed[0].raw_body, signed_bytes);
    assert_eq!(relayed[0].endpoint, "StartTranscriptionJob");
    assert_eq!(
        relayed[0].target,
        "https://transcribe.us-west-2.amazonaws.com/?signed"
    );
    assert_eq!(
        header_pairs(&relayed[0].headers),
        [
            ("authorization", SIGNATURE),
            ("x-amz-date", "20261224T000000Z")
        ]
    );
    assert_eq!(relayed[0].provider.as_deref(), Some("transcribe"));
    assert!(!relayed[0].streaming);
}

#[tokio::test]
async fn another_operation_signs_the_body_as_sent() {
    let harness = harness(&[("AWS_REGION_NAME", "cn-north-1")]);
    let body = r#"{"Status": "COMPLETED", "MaxResults": 5}"#;
    let uri = "/transcribe/ListTranscriptionJobs";
    let answer = send(&harness, request("POST", uri, body, master_caller())).await;
    let signing = harness.signer.calls();
    let relayed = harness.relay.calls();
    assert_eq!(answer.status, StatusCode::CREATED);
    assert_eq!(
        signing[0].url,
        "https://transcribe.cn-north-1.amazonaws.com.cn/"
    );
    assert_eq!(signing[0].headers, signing_headers("ListTranscriptionJobs"));
    assert_eq!(signing[0].body, r#"{"MaxResults":5,"Status":"COMPLETED"}"#);
    assert_eq!(relayed[0].custom_body, Some(json(body)));
    assert_eq!(relayed[0].endpoint, "ListTranscriptionJobs");
}

#[tokio::test]
async fn a_signing_failure_sends_nothing() {
    let options = Options {
        rate: Some(Decimal::ONE),
        settings: MEDIA_SETTINGS,
        owner: Some(OWNER),
        signer_fails: true,
    };
    let harness = harness_over(credentials(AWS_ENV), options);
    let uri = "/transcribe/ListTranscriptionJobs";
    let answer = send(&harness, request("POST", uri, "{}", master_caller())).await;
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.signer.calls().len(), 1);
    assert!(harness.relay.calls().is_empty());
}
