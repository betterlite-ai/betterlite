#![cfg(test)]

use std::sync::Arc;

use betterlite_prompts::arguments::json::Json;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use indexmap::IndexMap;
use rstest::rstest;

use super::{
    DELETED, PAGE, Sdk, azure_values, delete_azure, empty_settings, exposed, facade, harness,
    list_openai,
};
use crate::api::assistant_read_delete::AssistantReadDelete;
use crate::api::assistant_read_delete::request::AssistantWrapper;
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const AZURE_NAMES: [&str; 5] = [
    "AZURE_API_BASE",
    "AZURE_API_VERSION",
    "AZURE_OPENAI_API_KEY",
    "AZURE_API_KEY",
    "AZURE_AD_TOKEN",
];

fn reading(
    dispatch: Sdk,
    reader: &Arc<RecordingReader>,
    hosted: &[&str],
) -> AssistantReadDelete<Sdk> {
    let mut service = facade(dispatch, empty_settings());
    service.secrets = managed(reader, hosted, &[]);
    service
}

#[tokio::test]
async fn live_the_azure_key_comes_from_the_reader_and_follows_a_rotation() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let (recorder, dispatch) = harness(200, DELETED);
    let service = reading(dispatch, &reader, &["AZURE_API_KEY"]);
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.params.api_key = None;
    let first = service.run(&input).await.unwrap();
    assert_eq!(
        exposed(azure_values(&first).api_key.as_ref()),
        Some("vault-key")
    );
    answer(&reader, "AZURE_API_KEY", "rotated-key");
    recorder
        .replies
        .lock()
        .unwrap()
        .push_back((200, DELETED.to_owned()));
    service.run(&input).await.unwrap();
    let requests = recorder.requests();
    assert_eq!(requests[0].api_key.as_deref(), Some("vault-key"));
    assert_eq!(requests[1].api_key.as_deref(), Some("rotated-key"));
    assert_eq!(reads(&reader), ["AZURE_API_KEY", "AZURE_API_KEY"]);
}

#[rstest]
#[case::null_reads_the_reader(Some(None), Some("vault-token"), true)]
#[case::object_token_wins(
    Some(Some(IndexMap::from([(
        String::from("azure_ad_token"),
        Json::Text(String::from("body-token")),
    )]))),
    Some("body-token"),
    false
)]
#[case::absent_reads_none(None, None, false)]
#[tokio::test]
async fn live_only_a_null_extra_body_reads_the_ad_token(
    #[case] extra_body: Option<Option<IndexMap<String, Json>>>,
    #[case] expected: Option<&str>,
    #[case] token_read: bool,
) {
    let reader = recording(&[("AZURE_AD_TOKEN", "vault-token")]);
    let (_, dispatch) = harness(200, DELETED);
    let service = reading(dispatch, &reader, &AZURE_NAMES);
    let mut input = delete_azure(AssistantWrapper::Sync);
    input.extra_body = extra_body;
    let result = service.run(&input).await.unwrap();
    assert_eq!(
        exposed(azure_values(&result).azure_ad_token.as_ref()),
        expected
    );
    assert_eq!(
        reads(&reader).contains(&String::from("AZURE_AD_TOKEN")),
        token_read
    );
}

#[tokio::test]
async fn live_an_openai_list_reads_no_azure_name() {
    let reader = recording(&[]);
    let (_, dispatch) = harness(200, PAGE);
    let service = reading(dispatch, &reader, &AZURE_NAMES);
    service
        .run(&list_openai(AssistantWrapper::Sync))
        .await
        .unwrap();
    assert_eq!(reads(&reader), Vec::<String>::new());
}
