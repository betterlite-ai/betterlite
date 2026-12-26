#![cfg(test)]

use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use rstest::rstest;

use super::{
    AZURE_JOB, ConfiguredSettings, Fake, FineTuningRead, FineTuningReadError, PAGE, RecordedTarget,
    azure, input,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, reads, recording};

#[rstest]
#[case::list(
    r#"{"list":{"provider":"azure","extra_body":{"azure_ad_token":"ignored"}}}"#,
    PAGE
)]
#[case::retrieve(r#"{"retrieve":{"provider":"azure","fine_tuning_job_id":"ft_a","extra_body":{"azure_ad_token":"ignored"}}}"#, AZURE_JOB)]
#[tokio::test]
async fn live_azure_read(#[case] source: &str, #[case] response: &str) {
    let reader = recording(&[
        ("AZURE_API_BASE", "https://managed.test"),
        ("AZURE_API_VERSION", "2024-06-01"),
        ("AZURE_API_KEY", "managed"),
    ]);
    let service = FineTuningRead {
        dispatch: Fake::answering(response.as_bytes()),
        settings: ConfiguredSettings::default(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    service.run(&input(source)).await.unwrap();
    let target = azure(&service.dispatch.calls());
    assert_eq!(target.api_base.as_deref(), Some("https://managed.test"));
    assert_eq!(target.api_version.as_deref(), Some("2024-06-01"));
    assert_eq!(target.api_key.as_deref(), Some("managed"));
    assert_eq!(target.organization, None);
    assert_eq!(
        reads(&reader),
        [
            "AZURE_API_BASE",
            "AZURE_API_VERSION",
            "AZURE_OPENAI_API_KEY",
            "AZURE_API_KEY"
        ]
    );
}

#[tokio::test]
async fn live_azure_read_rotation() {
    let reader = recording(&[("AZURE_OPENAI_API_KEY", "original")]);
    let service = FineTuningRead {
        dispatch: Fake::answering(PAGE.as_bytes()),
        settings: ConfiguredSettings::default(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let request = input(
        r#"{"alist":{"provider":"azure","api_base":"https://call.test","api_version":"2024-06-01"}}"#,
    );
    service.run(&request).await.unwrap();
    answer(&reader, "AZURE_OPENAI_API_KEY", "updated");
    service.run(&request).await.unwrap();
    let calls = service.dispatch.calls();
    let [RecordedTarget::Azure(first), RecordedTarget::Azure(second)] = calls.as_slice() else {
        panic!("expected two calls");
    };
    assert_eq!(first.api_key.as_deref(), Some("original"));
    assert_eq!(second.api_key.as_deref(), Some("updated"));
    assert_eq!(
        reads(&reader),
        ["AZURE_OPENAI_API_KEY", "AZURE_OPENAI_API_KEY"]
    );
}

#[tokio::test]
async fn live_only_after_valid_timeout() {
    let reader = recording(&[]);
    let service = FineTuningRead {
        dispatch: Fake::answering(PAGE.as_bytes()),
        settings: ConfiguredSettings::default(),
        secrets: live_with_reader(Arc::clone(&reader), None, Arc::default()),
    };
    let invalid = input(r#"{"list":{"provider":"azure","timeout":"bad"}}"#);
    let error = service.run(&invalid).await.unwrap_err();
    assert!(matches!(error, FineTuningReadError::Timeout(_)));
    let unsupported = input(r#"{"list":{"provider":"vertex_ai"}}"#);
    let other = service.run(&unsupported).await.unwrap_err();
    assert!(matches!(other, FineTuningReadError::UnsupportedList { .. }));
    assert!(service.dispatch.calls().is_empty());
    service.run(&input(r#"{"list":{}}"#)).await.unwrap();
    assert!(reads(&reader).is_empty());
}
