use std::collections::BTreeMap;

use betterlite_prompts::arguments::json::Json;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::connection::{MessageParams, PrepareInput, Route, prepare};
use super::super::service::Operation;
use super::{Fixture, MESSAGE_REPLY, call, data, empty_settings, params, request, runtime};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const AZURE_NAMES: [&str; 5] = [
    "AZURE_API_BASE",
    "AZURE_API_VERSION",
    "AZURE_OPENAI_API_KEY",
    "AZURE_API_KEY",
    "AZURE_AD_TOKEN",
];

#[test]
fn live_the_azure_key_comes_from_the_reader_and_follows_a_rotation() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let mut fixture = Fixture::new();
    fixture.secrets = managed(&reader, &["AZURE_API_KEY"], &[]);
    fixture.transport.queue(200, MESSAGE_REPLY);
    fixture.transport.queue(200, MESSAGE_REPLY);
    let message = data(r#"{"role":"user","content":"hello"}"#);
    let mut azure = params("azure");
    azure.api_key = None;
    let append = request("azure", Some(&message), &azure);
    call(&fixture, &append, Operation::Append, false).unwrap();
    answer(&reader, "AZURE_API_KEY", "rotated-key");
    call(&fixture, &append, Operation::Append, true).unwrap();
    let seen = fixture.transport.requests();
    assert_eq!(
        seen[0].headers.get("api-key").map(String::as_str),
        Some("vault-key")
    );
    assert_eq!(
        seen[1].headers.get("api-key").map(String::as_str),
        Some("rotated-key")
    );
    assert_eq!(reads(&reader), ["AZURE_API_KEY", "AZURE_API_KEY"]);
}

#[rstest]
#[case::null_reads_the_reader(Some(None), Some("vault-token"), true)]
#[case::object_token_wins(
    Some(Some(BTreeMap::from([(
        String::from("azure_ad_token"),
        Json::Text(String::from("body-token")),
    )]))),
    Some("body-token"),
    false
)]
#[case::absent_reads_none(None, None, false)]
fn live_only_a_null_extra_body_reads_the_ad_token(
    #[case] extra_body: Option<Option<BTreeMap<String, Json>>>,
    #[case] expected: Option<&str>,
    #[case] token_read: bool,
) {
    let reader = recording(&[("AZURE_AD_TOKEN", "vault-token")]);
    let secrets = managed(&reader, &AZURE_NAMES, &[]);
    let mut azure: MessageParams = params("azure");
    azure.extra_body = extra_body;
    let settings = empty_settings();
    let input = PrepareInput {
        provider: "azure",
        operation: "get_messages",
        data: None,
        params: &azure,
        settings: &settings,
        secrets: &secrets,
        drop_params: false,
        asynchronous: false,
    };
    let prepared = runtime().block_on(prepare(&input)).unwrap();
    let Route::Azure(credentials) = prepared.route else {
        panic!("expected the azure route");
    };
    assert_eq!(
        credentials
            .facade_ad_token
            .as_ref()
            .map(SecretString::expose_secret),
        expected
    );
    assert_eq!(
        reads(&reader).contains(&String::from("AZURE_AD_TOKEN")),
        token_read
    );
}

#[test]
fn live_an_openai_message_reads_no_azure_name() {
    let reader = recording(&[]);
    let mut fixture = Fixture::new();
    fixture.secrets = managed(&reader, &AZURE_NAMES, &[]);
    fixture.transport.queue(200, MESSAGE_REPLY);
    let message = data(r#"{"role":"user","content":"hello"}"#);
    let openai = params("openai");
    call(
        &fixture,
        &request("openai", Some(&message), &openai),
        Operation::Append,
        false,
    )
    .unwrap();
    assert_eq!(reads(&reader), Vec::<String>::new());
}
