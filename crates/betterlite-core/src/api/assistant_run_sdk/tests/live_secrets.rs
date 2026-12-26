use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{CaptureRuns, CapturedTarget, Fixture, azure_call, call, json, run_params};
use crate::api::assistant_run_sdk::call::{RunClient, RunClientClass};
use crate::api::assistant_run_sdk::error::AssistantRunError;
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const AZURE_NAMES: [&str; 5] = [
    "AZURE_API_BASE",
    "AZURE_API_VERSION",
    "AZURE_OPENAI_API_KEY",
    "AZURE_API_KEY",
    "AZURE_AD_TOKEN",
];

// the fixture with no litellm_settings key, so the key chain reaches the reader
fn reading(reader: &Arc<RecordingReader>, hosted: &[&str]) -> Fixture {
    let mut fixture = Fixture::new();
    fixture.settings.api_key = None;
    fixture.secrets = managed(reader, hosted, &[]);
    fixture
}

// the key and the facade token the azure target carried, as text
fn azure_secrets(target: CapturedTarget) -> (Option<String>, Option<String>) {
    match target {
        CapturedTarget::Azure {
            api_key,
            azure_ad_token,
            ..
        } => (
            api_key.map(|key| key.expose_secret().to_owned()),
            azure_ad_token.map(|token| token.expose_secret().to_owned()),
        ),
        CapturedTarget::OpenAi { .. } => panic!("the azure provider built an openai target"),
    }
}

#[tokio::test]
async fn live_the_azure_key_comes_from_the_reader_and_follows_a_rotation() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let fixture = reading(&reader, &["AZURE_API_KEY"]);
    let sdk = fixture.sdk(CaptureRuns::default());
    sdk.run_thread(azure_call(run_params())).await.unwrap();
    answer(&reader, "AZURE_API_KEY", "rotated-key");
    sdk.arun_thread(azure_call(run_params())).await.unwrap();
    let mut targets = sdk.operations.targets();
    let (first, _) = azure_secrets(targets.remove(0));
    let (second, _) = azure_secrets(targets.remove(0));
    assert_eq!(first.as_deref(), Some("vault-key"));
    assert_eq!(second.as_deref(), Some("rotated-key"));
    assert_eq!(reads(&reader), ["AZURE_API_KEY", "AZURE_API_KEY"]);
}

#[rstest]
#[case::null_reads_the_reader(Some(JsonValue::Null), Some("vault-token"), true)]
#[case::object_token_wins(
    Some(json(r#"{"azure_ad_token": "body-token"}"#)),
    Some("body-token"),
    false
)]
#[case::absent_reads_none(None, None, false)]
#[tokio::test]
async fn live_only_a_null_extra_body_reads_the_ad_token(
    #[case] extra_body: Option<JsonValue>,
    #[case] expected: Option<&str>,
    #[case] token_read: bool,
) {
    let reader = recording(&[("AZURE_AD_TOKEN", "vault-token")]);
    let fixture = reading(&reader, &AZURE_NAMES);
    let sdk = fixture.sdk(CaptureRuns::default());
    let mut params = run_params();
    params.extra_body = extra_body;
    sdk.run_thread(azure_call(params)).await.unwrap();
    let (_, token) = azure_secrets(sdk.operations.targets().remove(0));
    assert_eq!(token.as_deref(), expected);
    assert_eq!(
        reads(&reader).contains(&String::from("AZURE_AD_TOKEN")),
        token_read
    );
}

#[tokio::test]
async fn live_a_refused_extra_body_fails_before_any_read() {
    let reader = recording(&[]);
    let fixture = reading(&reader, &AZURE_NAMES);
    let sdk = fixture.sdk(CaptureRuns::default());
    let mut params = run_params();
    params.extra_body = Some(json("[]"));
    let refused = sdk.run_thread(azure_call(params)).await.err().unwrap();
    assert!(matches!(refused, AssistantRunError::InvalidExtraBody));
    assert_eq!(reads(&reader), Vec::<String>::new());
}

#[tokio::test]
async fn live_an_openai_run_reads_no_azure_name() {
    let reader = recording(&[]);
    let fixture = reading(&reader, &AZURE_NAMES);
    let sdk = fixture.sdk(CaptureRuns::default());
    sdk.run_thread(call("openai")).await.unwrap();
    assert_eq!(reads(&reader), Vec::<String>::new());
}

// the constructor arguments of a supplied client of the given class
fn supplied(class: RunClientClass) -> RunClient {
    RunClient {
        class,
        api_key: Some(SecretString::from("client-key")),
        base_url: Some(String::from("https://client.test/v1")),
        api_version: Some(String::from("2024-02-15-preview")),
        azure_ad_token: Some(SecretString::from("client-token")),
        timeout: None,
        max_retries: None,
        organization: None,
    }
}

// main.py's openai arm reads neither extra_body nor any Azure name, whatever client it is handed
#[rstest]
#[case::sync(RunClientClass::Azure)]
#[case::asynchronous(RunClientClass::AsyncAzure)]
#[tokio::test]
async fn live_a_supplied_azure_client_under_openai_reads_no_azure_name(
    #[case] class: RunClientClass,
) {
    let reader = recording(&[("AZURE_API_VERSION", "true")]);
    let fixture = reading(&reader, &AZURE_NAMES);
    let sdk = fixture.sdk(CaptureRuns::default());
    let mut input = call("openai");
    input.params.extra_body = Some(JsonValue::Null);
    input.client = Some(supplied(class));
    sdk.run_thread(input).await.unwrap();
    assert_eq!(reads(&reader), Vec::<String>::new());
    assert_eq!(
        azure_secrets(sdk.operations.targets().remove(0)),
        (None, None)
    );
}

// main.py's azure arm reads its names and the null extra_body's token before it looks at the client
#[rstest]
#[case::sync(RunClientClass::OpenAi)]
#[case::asynchronous(RunClientClass::AsyncOpenAi)]
#[tokio::test]
async fn live_a_supplied_openai_client_under_azure_still_reads_the_azure_names(
    #[case] class: RunClientClass,
) {
    let reader = recording(&[]);
    let fixture = reading(&reader, &AZURE_NAMES);
    let sdk = fixture.sdk(CaptureRuns::default());
    let mut params = run_params();
    params.extra_body = Some(JsonValue::Null);
    let mut input = azure_call(params);
    input.client = Some(supplied(class));
    sdk.run_thread(input).await.unwrap();
    assert_eq!(reads(&reader), AZURE_NAMES);
    assert!(matches!(
        sdk.operations.targets().remove(0),
        CapturedTarget::OpenAi { .. }
    ));
}
