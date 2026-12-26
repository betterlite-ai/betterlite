use std::collections::BTreeMap;

use rstest::rstest;

use super::super::target::{Operation, PrepareRequest, Target};
use super::super::{GetThreadCall, ThreadFacade as _, ThreadOperation};
use super::{Harness, THREAD, create_call, empty_create, json, kwargs_of, secret_text};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const AZURE_NAMES: [&str; 5] = [
    "AZURE_API_BASE",
    "AZURE_API_VERSION",
    "AZURE_OPENAI_API_KEY",
    "AZURE_API_KEY",
    "AZURE_AD_TOKEN",
];
const LOCATED: [(&str, &str); 2] = [
    ("AZURE_API_BASE", "https://azure.test"),
    ("AZURE_API_VERSION", "2024-02-01"),
];
const CALL_TIERS: &str =
    r#"{"api_base":"https://azure.test","api_key":"call-key","api_version":"2024-02-01"}"#;

#[tokio::test]
async fn live_the_azure_key_comes_from_the_reader_and_follows_a_rotation() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let mut harness = Harness::new();
    harness.secrets = managed(&reader, &["AZURE_API_KEY"], &LOCATED);
    harness.recorder.queue(200, THREAD);
    harness.recorder.queue(200, THREAD);
    let threads = harness.threads();
    let mut create_kwargs = BTreeMap::new();
    let mut create = create_call(&mut create_kwargs, None);
    create.custom_llm_provider = String::from("azure");
    threads
        .create_thread(create)
        .await
        .expect("the create succeeds");
    answer(&reader, "AZURE_API_KEY", "rotated-key");
    let mut get_kwargs = BTreeMap::new();
    let get = GetThreadCall {
        custom_llm_provider: String::from("azure"),
        thread_id: String::from("thread_a"),
        client: None,
        kwargs: &mut get_kwargs,
    };
    threads.get_thread(get).await.expect("the get succeeds");
    let seen = harness.recorder.seen();
    assert_eq!(seen[0].api_key.as_deref(), Some("vault-key"));
    assert_eq!(seen[1].api_key.as_deref(), Some("rotated-key"));
    assert_eq!(reads(&reader), ["AZURE_API_KEY", "AZURE_API_KEY"]);
}

#[rstest]
#[case::create_reads_the_keys_first(
    ThreadOperation::Create,
    ["AZURE_OPENAI_API_KEY", "AZURE_API_KEY", "AZURE_API_VERSION"]
)]
#[case::retrieve_reads_the_version_first(
    ThreadOperation::Get,
    ["AZURE_API_VERSION", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY"]
)]
#[tokio::test]
async fn live_create_reads_the_keys_before_the_version_and_retrieve_after(
    #[case] facade: ThreadOperation,
    #[case] expected: [&str; 3],
) {
    let reader = recording(&[
        ("AZURE_API_KEY", "vault-key"),
        ("AZURE_API_VERSION", "2024-02-01"),
    ]);
    let mut harness = Harness::new();
    harness.secrets = managed(&reader, &AZURE_NAMES, &[]);
    let kwargs = kwargs_of(r#"{"api_base":"https://azure.test"}"#);
    harness
        .threads()
        .prepare(PrepareRequest {
            provider: String::from("azure"),
            operation: Operation::Retrieve(String::from("thread_a")),
            client: None,
            kwargs: &kwargs,
            facade,
            flag: None,
        })
        .await
        .expect("the call prepares");
    assert_eq!(reads(&reader), expected);
}

#[rstest]
#[case::null_reads_the_reader(Some("null"), Some("vault-token"), true)]
#[case::object_token_wins(Some(r#"{"azure_ad_token":"body-token"}"#), Some("body-token"), false)]
#[case::absent_reads_none(None, None, false)]
#[tokio::test]
async fn live_only_a_null_extra_body_reads_the_ad_token(
    #[case] extra_body: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] token_read: bool,
) {
    let reader = recording(&[("AZURE_AD_TOKEN", "vault-token")]);
    let mut harness = Harness::new();
    harness.secrets = managed(&reader, &AZURE_NAMES, &[]);
    let mut kwargs = kwargs_of(CALL_TIERS);
    if let Some(body) = extra_body {
        kwargs.insert(String::from("extra_body"), json(body));
    }
    let prepared = harness
        .threads()
        .prepare(PrepareRequest {
            provider: String::from("azure"),
            operation: Operation::Retrieve(String::from("thread_a")),
            client: None,
            kwargs: &kwargs,
            facade: ThreadOperation::Get,
            flag: None,
        })
        .await
        .expect("the call prepares");
    let Target::Azure { request, .. } = prepared.target else {
        panic!("azure prepares an azure client");
    };
    assert_eq!(
        request.azure_ad_token.as_ref().map(secret_text),
        expected.map(String::from)
    );
    assert_eq!(
        reads(&reader).contains(&String::from("AZURE_AD_TOKEN")),
        token_read
    );
}

#[tokio::test]
async fn live_an_openai_thread_reads_no_azure_name() {
    let reader = recording(&[]);
    let mut harness = Harness::new();
    harness.secrets = managed(&reader, &AZURE_NAMES, &[]);
    let kwargs = BTreeMap::new();
    harness
        .threads()
        .prepare(PrepareRequest {
            provider: String::from("openai"),
            operation: empty_create(),
            client: None,
            kwargs: &kwargs,
            facade: ThreadOperation::Create,
            flag: None,
        })
        .await
        .expect("the call prepares");
    assert_eq!(reads(&reader), Vec::<String>::new());
}
