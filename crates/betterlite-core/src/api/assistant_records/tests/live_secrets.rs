#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::resource_sdk_settings;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{Fixture, azure_call, bare_settings, input, openai_settings, raw, redactor};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const AZURE: &str = r#"{"provider": "azure", "api_base": "https://azure.test", "api_version": "2024-02-15-preview"}"#;
const AZURE_NAMES: [&str; 5] = [
    "AZURE_API_BASE",
    "AZURE_API_VERSION",
    "AZURE_OPENAI_API_KEY",
    "AZURE_API_KEY",
    "AZURE_AD_TOKEN",
];

fn managed_fixture(
    settings: resource_sdk_settings::Settings,
    reader: &Arc<RecordingReader>,
    hosted: &[&str],
) -> Fixture {
    let mut fixture = Fixture::new(settings);
    fixture.secrets = Some(managed(reader, hosted, &[]));
    fixture
}

#[tokio::test]
async fn live_the_azure_key_comes_from_the_reader_and_follows_a_rotation() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let fixture = managed_fixture(bare_settings(), &reader, &["AZURE_API_KEY"]);
    let redactor = redactor();
    let resolution = fixture.resolution();
    let service = fixture.service(&resolution, &redactor);
    let request = input(raw(AZURE));
    let first = service.create_assistants(&request).await.expect("answered");
    assert_eq!(
        azure_call(&first)
            .api_key
            .as_ref()
            .map(SecretString::expose_secret),
        Some("vault-key")
    );
    answer(&reader, "AZURE_API_KEY", "rotated-key");
    service.create_assistants(&request).await.expect("answered");
    let seen = fixture.transport.seen();
    assert_eq!(seen[0].headers["api-key"], "vault-key");
    assert_eq!(seen[1].headers["api-key"], "rotated-key");
    assert_eq!(reads(&reader), ["AZURE_API_KEY", "AZURE_API_KEY"]);
}

#[rstest]
#[case::null_reads_the_reader(r#"{"extra_body": null}"#, Some("vault-token"), true)]
#[case::object_token_wins(
    r#"{"extra_body": {"azure_ad_token": "body-token"}}"#,
    Some("body-token"),
    false
)]
#[case::absent_reads_none("{}", None, false)]
#[tokio::test]
async fn live_only_a_null_extra_body_reads_the_ad_token(
    #[case] extra: &str,
    #[case] expected: Option<&str>,
    #[case] token_read: bool,
) {
    let reader = recording(&[("AZURE_AD_TOKEN", "vault-token")]);
    let fixture = managed_fixture(bare_settings(), &reader, &AZURE_NAMES);
    let redactor = redactor();
    let resolution = fixture.resolution();
    let service = fixture.service(&resolution, &redactor);
    let mut request = input(raw(AZURE));
    request.extra_body = input(raw(extra)).extra_body;
    request.api_key = Some(SecretString::from("call-key"));
    let result = service
        .acreate_assistants(&request)
        .await
        .expect("answered");
    assert_eq!(
        azure_call(&result)
            .azure_ad_token
            .as_ref()
            .map(SecretString::expose_secret),
        expected
    );
    assert_eq!(
        reads(&reader).contains(&String::from("AZURE_AD_TOKEN")),
        token_read
    );
}

#[tokio::test]
async fn live_an_openai_create_reads_no_azure_name() {
    let reader = recording(&[]);
    let fixture = managed_fixture(openai_settings("sk-test"), &reader, &AZURE_NAMES);
    let redactor = redactor();
    let resolution = fixture.resolution();
    let service = fixture.service(&resolution, &redactor);
    service
        .create_assistants(&input(raw("{}")))
        .await
        .expect("answered");
    assert_eq!(reads(&reader), Vec::<String>::new());
}
