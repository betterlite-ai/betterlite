#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use indexmap::IndexMap;
use rstest::rstest;
use tokio::sync::Mutex as AsyncMutex;

use super::PrepareWithSecrets as _;
use crate::azure_dispatch::Azure;
use crate::azure_dispatch::call::{AdapterComposition, Composition, Credentials, Request};
use crate::azure_dispatch::compose::prepare;
use crate::azure_dispatch::error::AzureProviderError;
use crate::azure_dispatch::tests::support;
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedHttp, PreparedRequest};
use crate::provider::{Adapter as _, Provider};

const CHAT_NAMES: [&str; 4] = [
    "AZURE_API_TYPE",
    "AZURE_OPENAI_API_KEY",
    "AZURE_API_KEY",
    "AZURE_AD_TOKEN",
];
const AZURE_CHAT: &[u8] = br#"{"model":"gpt-live","messages":[{"role":"user","content":"hi"}],"api_version":"2024-10-21"}"#;
const PLAIN_CHAT: &[u8] = br#"{"model":"gpt-live","messages":[{"role":"user","content":"hi"}]}"#;

// the recording manager reads every name unless hosted_keys narrows it, and the live map answers the rest
struct Live {
    reader: Arc<RecordingReader>,
    composition: Composition,
}

fn with_reader(
    hosted_keys: Option<Vec<String>>,
    environment: &[(&str, &str)],
    answers: &[(&str, &str)],
) -> Live {
    let reader = Arc::new(RecordingReader::default());
    for (name, value) in answers {
        reader
            .answers
            .lock()
            .unwrap()
            .insert((*name).to_owned(), (*value).to_owned());
    }
    let map: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let mut composition = support::composition(&[]);
    composition.live_secrets = Some(live_with_reader(
        Arc::clone(&reader),
        hosted_keys,
        Arc::new(AsyncMutex::new(map)),
    ));
    Live {
        reader,
        composition,
    }
}

fn reads(live: &Live) -> Vec<String> {
    live.reader.reads.lock().unwrap().clone()
}

fn azure(composition: &Composition) -> Azure {
    Azure {
        composition: AdapterComposition(Arc::new(composition.clone())),
    }
}

fn based() -> Credentials {
    Credentials {
        api_version: Some(String::from("2024-10-21")),
        ..support::base_only()
    }
}

fn chat(credentials: Credentials) -> Request {
    Request::Chat(Box::new(support::chat(
        "gpt-4o",
        Object::new(),
        credentials,
    )))
}

fn api_key(http: &PreparedHttp) -> Option<String> {
    http.headers
        .get("api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn sent_key(composition: &Composition, request: Request) -> Option<String> {
    let composed = prepare(composition, request).expect("the Azure request");
    api_key(&composed.http)
}

// ChatRequest::parse refuses a client's api_version, so the body deserializes as a request built past that parse
fn chat_operation(body: &[u8]) -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("gpt-live"),
        request: serde_json::from_slice(body).expect("the chat request"),
        control: ControlOptions::default(),
    }))
}

fn row(api_key: Option<&str>) -> Deployment {
    let mut params = IndexMap::new();
    params.insert(
        String::from("model"),
        JsonValue::Text(String::from("gpt-live")),
    );
    params.insert(
        String::from("api_base"),
        JsonValue::Text(String::from(support::AZURE_BASE)),
    );
    if let Some(key) = api_key {
        params.insert(String::from("api_key"), JsonValue::Text(key.to_owned()));
    }
    Deployment::from_params(params).expect("the deployment")
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

async fn provider_key(provider: &Provider) -> Option<String> {
    let prepared = provider
        .prepare_with_secrets(&chat_operation(AZURE_CHAT), &mut row(None), &catalog())
        .await
        .expect("the Azure request");
    let PreparedRequest::Chat(chat) = prepared else {
        panic!("a chat request");
    };
    api_key(&chat.http)
}

// main.py L1365-L1383: a name behind a given value is never read, and the rest are read in the branch's order
#[rstest]
#[case::nothing_given(
    support::credentials(),
    None,
    &["AZURE_API_TYPE", "AZURE_API_BASE", "AZURE_API_VERSION", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY", "AZURE_AD_TOKEN"]
)]
#[case::base_and_version_given(based(), None, &CHAT_NAMES)]
#[case::row_key(
    Credentials { api_key: Some(support::key("row-key")), ..based() },
    None,
    &["AZURE_API_TYPE", "AZURE_AD_TOKEN"]
)]
#[case::settings_key(based(), Some("settings-key"), &["AZURE_API_TYPE", "AZURE_AD_TOKEN"])]
#[case::extra_body_token(
    Credentials { extra_body: Some(support::json(r#"{"azure_ad_token":"body-token"}"#)), ..based() },
    None,
    &["AZURE_API_TYPE", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY"]
)]
#[tokio::test]
async fn call_environment_reads_the_unset_chat_names(
    #[case] credentials: Credentials,
    #[case] settings_key: Option<&str>,
    #[case] expected: &[&str],
) {
    let mut live = with_reader(None, &[], &[]);
    live.composition.globals.api_key = settings_key.map(support::key);
    azure(&live.composition)
        .call_composition(&chat(credentials))
        .await
        .expect("the call's composition");
    assert_eq!(reads(&live), expected);
}

// Python's `or` moves past an unset or empty answer, and get_secret_str drops a boolean one
#[rstest]
#[case::the_first_key_ends_the_chain(
    &[("AZURE_OPENAI_API_KEY", "openai-key")],
    &["AZURE_API_TYPE", "AZURE_OPENAI_API_KEY", "AZURE_AD_TOKEN"],
    Some("openai-key")
)]
#[case::an_empty_key_reads_the_next(
    &[("AZURE_OPENAI_API_KEY", ""), ("AZURE_API_KEY", "azure-key")],
    &CHAT_NAMES,
    Some("azure-key")
)]
#[case::a_boolean_key_reads_the_next(
    &[("AZURE_OPENAI_API_KEY", "True"), ("AZURE_API_KEY", "azure-key")],
    &CHAT_NAMES,
    Some("azure-key")
)]
#[case::no_answer_sends_no_key(&[], &CHAT_NAMES, None)]
#[tokio::test]
async fn call_environment_walks_the_chat_keys(
    #[case] answers: &[(&str, &str)],
    #[case] expected: &[&str],
    #[case] sent: Option<&str>,
) {
    let live = with_reader(None, &[], answers);
    let composition = azure(&live.composition)
        .call_composition(&chat(based()))
        .await
        .expect("the call's composition");
    assert_eq!(reads(&live), expected);
    assert_eq!(sent_key(&composition, chat(based())).as_deref(), sent);
    assert!(composition.live_secrets.is_none());
}

// main.py L6450-L6467: an embedding reads no AZURE_API_TYPE or AZURE_OPENAI_API_KEY, and its own token skips AZURE_AD_TOKEN
#[rstest]
#[case::no_token(None, &["AZURE_AD_TOKEN", "AZURE_API_KEY"])]
#[case::the_call_token(Some("call-token"), &["AZURE_API_KEY"])]
#[tokio::test]
async fn call_environment_reads_the_embedding_names(
    #[case] token: Option<&str>,
    #[case] expected: &[&str],
) {
    let live = with_reader(None, &[], &[]);
    let credentials = Credentials {
        azure_ad_token: token.map(support::key),
        ..based()
    };
    let request = Request::Embedding(Box::new(support::embedding(
        "text-embedding-3-small",
        r#"{"input":["hi"]}"#,
        credentials,
    )));
    azure(&live.composition)
        .call_composition(&request)
        .await
        .expect("the call's composition");
    assert_eq!(reads(&live), expected);
}

// a name outside hosted_keys reads the live map, so AZURE_OPENAI_API_KEY there ends the chain before the manager is asked
#[rstest]
#[case::the_manager_holds_the_key(&[], &["AZURE_API_KEY"], "vault-key")]
#[case::the_map_holds_the_openai_key(&[("AZURE_OPENAI_API_KEY", "map-key")], &[], "map-key")]
#[tokio::test]
async fn call_environment_reads_unhosted_names_from_the_map(
    #[case] environment: &[(&str, &str)],
    #[case] expected: &[&str],
    #[case] sent: &str,
) {
    let live = with_reader(
        Some(vec![String::from("AZURE_API_KEY")]),
        environment,
        &[("AZURE_API_KEY", "vault-key")],
    );
    let composition = azure(&live.composition)
        .call_composition(&chat(based()))
        .await
        .expect("the call's composition");
    assert_eq!(reads(&live), expected);
    assert_eq!(sent_key(&composition, chat(based())).as_deref(), Some(sent));
}

// get_secret_str keeps an empty AZURE_API_BASE, so text's `is None` guard passes and the URL builder refuses it
#[tokio::test]
async fn call_environment_keeps_an_empty_text_base() {
    let live = with_reader(None, &[], &[("AZURE_API_BASE", "")]);
    let text = support::text_call(Object::new(), support::credentials(), false);
    let composition = azure(&live.composition)
        .call_composition(&Request::Text(Box::new(text.clone())))
        .await
        .expect("the call's composition");
    assert_eq!(
        composition
            .environment
            .get("AZURE_API_BASE")
            .map(String::as_str),
        Some("")
    );
    let error = prepare(&composition, Request::Text(Box::new(text)))
        .err()
        .expect("the empty base");
    assert!(matches!(error, AzureProviderError::Url { .. }));
}

// each call reads the manager again, so a rotated key reaches the next request
#[tokio::test]
async fn call_environment_reads_a_changed_answer_on_the_next_call() {
    let live = with_reader(None, &[], &[("AZURE_API_KEY", "first-key")]);
    let provider = Provider::from_slug("azure", &Arc::new(live.composition.clone()))
        .expect("the Azure provider");
    let first = provider_key(&provider).await;
    live.reader
        .answers
        .lock()
        .unwrap()
        .insert(String::from("AZURE_API_KEY"), String::from("second-key"));
    let second = provider_key(&provider).await;
    assert_eq!(first.as_deref(), Some("first-key"));
    assert_eq!(second.as_deref(), Some("second-key"));
}

// an openai call makes no Azure read, and a composition built from a plain map keeps reading that map
#[tokio::test]
async fn call_environment_leaves_other_compositions_unread() {
    let live = with_reader(None, &[], &[("AZURE_API_KEY", "vault-key")]);
    let openai = Provider::from_slug("openai", &Arc::new(live.composition.clone()))
        .expect("the openai provider");
    openai
        .prepare_with_secrets(
            &chat_operation(PLAIN_CHAT),
            &mut row(Some("openai-key")),
            &catalog(),
        )
        .await
        .expect("the openai request");
    assert!(reads(&live).is_empty());
    let plain = Composition::from_environment(BTreeMap::from([(
        String::from("AZURE_API_KEY"),
        String::from("map-key"),
    )]));
    let unread = azure(&plain)
        .call_composition(&chat(based()))
        .await
        .expect("the plain composition");
    assert_eq!(unread.environment, plain.environment);
    let provider = Provider::from_slug("azure", &Arc::new(plain)).expect("the Azure provider");
    assert_eq!(provider_key(&provider).await.as_deref(), Some("map-key"));
}

// a call site that skips the live read fails loudly instead of sending no key
#[test]
fn call_environment_refuses_a_plain_prepare_over_a_reader() {
    let live = with_reader(None, &[], &[("AZURE_API_KEY", "vault-key")]);
    let error = azure(&live.composition)
        .prepare(&chat_operation(AZURE_CHAT), &row(None), &catalog())
        .expect_err("the unread environment");
    let OperationError::Provider { response } = error else {
        panic!("a provider error");
    };
    assert_eq!(response.status, 500);
    assert!(
        str::from_utf8(&response.body)
            .expect("a UTF-8 error body")
            .contains("the Azure call was prepared before its environment was read")
    );
    assert!(reads(&live).is_empty());
}
