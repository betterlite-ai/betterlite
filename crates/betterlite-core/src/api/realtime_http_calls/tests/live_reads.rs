use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tokio::sync::Mutex as AsyncMutex;

use super::{
    EMPTY_SETTINGS, Harness, OPENAI_MODEL, ProviderTag, Seen, calls_call, client_secret_call,
    no_kwargs, only_calls, only_session,
};

const AZURE_MODEL: &str = "azure/deployment-a";
const GLOBAL_KEY_SETTINGS: &str = "litellm_settings:\n  api_key: sk-global\n";

// a harness whose provider names come from a recording Vault reader, with an empty environment behind it
fn recorded(source: &str, answers: &[(&str, &str)]) -> (Arc<RecordingReader>, Harness) {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .extend(
            answers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
        );
    let mut harness = Harness::new(source, &[]);
    harness.secrets = live_with_reader(
        Arc::clone(&reader),
        None,
        Arc::new(AsyncMutex::new(BTreeMap::new())),
    );
    (reader, harness)
}

fn reads(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

#[test]
fn live_azure_client_secret_reads_the_base_key_and_version_in_order() {
    let (reader, harness) = recorded(
        EMPTY_SETTINGS,
        &[
            ("AZURE_API_BASE", "https://vault-azure.example/"),
            ("AZURE_API_KEY", "vault-azure-key"),
            ("AZURE_API_VERSION", "2025-04-01-preview"),
        ],
    );
    let kwargs = no_kwargs();
    harness
        .run_client_secret(client_secret_call(&kwargs, Some(AZURE_MODEL)))
        .expect("the client secret");
    assert_eq!(
        reads(&reader),
        ["AZURE_API_BASE", "AZURE_API_KEY", "AZURE_API_VERSION"]
    );
    let seen = harness.seen();
    let posting = only_session(&seen);
    assert_eq!(posting.provider, ProviderTag::Azure);
    assert_eq!(posting.api_base, "https://vault-azure.example");
    assert_eq!(posting.api_key, "vault-azure-key");
    assert_eq!(
        posting.url,
        "https://vault-azure.example/openai/realtime/client_secrets?api-version=2025-04-01-preview"
    );
}

#[test]
fn live_litellm_settings_api_key_leaves_the_azure_key_unread() {
    let (reader, harness) = recorded(GLOBAL_KEY_SETTINGS, &[("AZURE_API_KEY", "vault-azure-key")]);
    let kwargs = no_kwargs();
    let mut call = client_secret_call(&kwargs, Some(AZURE_MODEL));
    call.common.api_version = Some("2024-10-01");
    harness.run_client_secret(call).expect("the client secret");
    assert_eq!(reads(&reader), ["AZURE_API_BASE"]);
    assert!(
        !reads(&reader)
            .iter()
            .any(|name| name == "AZURE_OPENAI_API_KEY")
    );
    let seen = harness.seen();
    assert_eq!(only_session(&seen).api_key, "sk-global");
}

#[test]
fn live_calls_route_reads_the_azure_key_when_the_call_key_is_unset() {
    let (reader, harness) = recorded(
        EMPTY_SETTINGS,
        &[("AZURE_API_BASE", "https://vault-azure.example")],
    );
    let kwargs = no_kwargs();
    let mut call = calls_call(&kwargs, "ep-caller");
    call.common.model = Some(AZURE_MODEL);
    harness.run_calls(call).expect("the realtime call");
    assert_eq!(
        reads(&reader),
        ["AZURE_API_BASE", "AZURE_API_KEY", "AZURE_API_VERSION"]
    );
    let seen = harness.seen();
    let posting = only_calls(&seen);
    assert_eq!(posting.provider, ProviderTag::Azure);
    assert_eq!(posting.api_base, "https://vault-azure.example");
}

#[test]
fn live_openai_client_secret_reads_the_base_then_the_key() {
    let (reader, harness) = recorded(
        EMPTY_SETTINGS,
        &[
            ("OPENAI_API_BASE", "https://vault-openai.example/v1"),
            ("OPENAI_API_KEY", "sk-vault"),
        ],
    );
    let kwargs = no_kwargs();
    harness
        .run_client_secret(client_secret_call(&kwargs, Some(OPENAI_MODEL)))
        .expect("the client secret");
    assert_eq!(reads(&reader), ["OPENAI_API_BASE", "OPENAI_API_KEY"]);
    let seen = harness.seen();
    let posting = only_session(&seen);
    assert_eq!(posting.provider, ProviderTag::OpenAi);
    assert_eq!(posting.api_base, "https://vault-openai.example/v1");
    assert_eq!(posting.api_key, "sk-vault");
}

#[test]
fn live_a_changed_answer_reaches_the_next_call() {
    let (reader, harness) = recorded(EMPTY_SETTINGS, &[("AZURE_API_KEY", "first-key")]);
    let kwargs = no_kwargs();
    harness
        .run_client_secret(client_secret_call(&kwargs, Some(AZURE_MODEL)))
        .expect("the first client secret");
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("AZURE_API_KEY"), String::from("second-key"));
    harness
        .run_client_secret(client_secret_call(&kwargs, Some(AZURE_MODEL)))
        .expect("the second client secret");
    let keys: Vec<String> = harness
        .seen()
        .iter()
        .map(|seen| {
            let Seen::Session(posting) = seen else {
                panic!("the request is a session POST");
            };
            posting.api_key.clone()
        })
        .collect();
    assert_eq!(keys, ["first-key", "second-key"]);
}
