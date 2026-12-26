use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::regional_host_keys::{Environment, Settings as RegionalKeys};
use betterlite_config::types::Config;
use betterlite_models::catalog::ModelCatalog;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

use crate::operation::{EmbeddingOperation, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gigachat::completion_key;

use super::super::Regional;
use super::regional_calls::{CHAT, chat_request, loopback, regional_entry, reply, serve_once};
use super::{catalog, client, config};

const CHAT_REPLY: &str = r#"{"id":"chat-gigachat","created":1700000000,"model":"GigaChat-2","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;
const EMBEDDING_REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"emb","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

pub(crate) fn manager(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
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
    reader
}

pub(crate) fn asked(reader: &RecordingReader) -> Vec<String> {
    reader
        .reads
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

// the gateway runtime over a config, with the reader as its manager and the map as the process environment
pub(crate) fn live_runtime(
    config: &Config,
    reader: &Arc<RecordingReader>,
    hosted_keys: Option<Vec<String>>,
    environment: BTreeMap<String, String>,
) -> Arc<RegionalRuntime> {
    let secrets = live_with_reader(
        Arc::clone(reader),
        hosted_keys,
        Arc::new(AsyncMutex::new(environment)),
    );
    Arc::new(
        RegionalRuntime::new(
            config,
            &client(),
            Arc::new(ModelCatalog::default()),
            Arc::new(config.sections.user_url_policy.clone()),
            secrets,
        )
        .expect("the runtime"),
    )
}

// One GigaChat call prepared and executed against the loopback upstream, answering the request head it sent.
async fn sent_head(
    listener: TcpListener,
    request: &OperationRequest,
    entry: &Deployment,
    answer: &str,
) -> String {
    let provider = Provider::Regional(Regional::Gigachat);
    let prepared = provider
        .prepare(request, entry, &catalog())
        .expect("the prepared GigaChat call");
    let client = client();
    let raw_reply = reply(200, "application/json", answer);
    let (result, (head, _body)) = tokio::join!(
        provider.execute(&client, &prepared, entry),
        serve_once(listener, &raw_reply),
    );
    result.expect("the GigaChat call");
    head
}

// _complete_gigachat's chain asks the manager for each name only when every source before it is unset.
#[rstest]
#[case::passed_key(Some("sk-passed"), &[], None, Some("sk-passed"), &[])]
#[case::manager_api_key(None, &[("GIGACHAT_API_KEY", "sk-vault")], None, Some("sk-vault"), &["GIGACHAT_API_KEY"])]
#[case::settings_key(
    None,
    &[("GIGACHAT_CREDENTIALS", "sk-cred")],
    Some("sk-settings"),
    Some("sk-settings"),
    &["GIGACHAT_API_KEY"]
)]
#[case::manager_credentials(
    None,
    &[("GIGACHAT_CREDENTIALS", "sk-cred")],
    None,
    Some("sk-cred"),
    &["GIGACHAT_API_KEY", "GIGACHAT_CREDENTIALS"]
)]
#[case::all_unset(None, &[], None, None, &["GIGACHAT_API_KEY", "GIGACHAT_CREDENTIALS"])]
#[tokio::test]
async fn live_gigachat_completion_key_reads_in_order(
    #[case] passed: Option<&str>,
    #[case] answers: &[(&str, &str)],
    #[case] settings_key: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] names: &[&str],
) {
    let reader = manager(answers);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let settings = RegionalKeys {
        api_base: None,
        api_key: settings_key.map(SecretString::from),
        headers: None,
        gigachat_key: None,
        nlp_cloud_key: None,
        environment: Environment::default(),
    };
    let passed_key = passed.map(SecretString::from);

    let key = completion_key(&secrets, passed_key.as_ref(), &settings)
        .await
        .expect("the manager answers");

    assert_eq!(
        key.as_ref().map(|secret| secret.expose_secret().to_owned()),
        expected.map(str::to_owned)
    );
    assert_eq!(asked(&reader), names);
}

#[tokio::test]
async fn live_gigachat_chat_sends_the_manager_token_and_a_rotated_one_reaches_the_next_call() {
    let reader = manager(&[("GIGACHAT_ACCESS_TOKEN", "vault-token-one")]);
    let runtime = live_runtime(&config(), &reader, None, BTreeMap::new());
    let (first_listener, first_base) = loopback().await;
    let first_entry = regional_entry("GigaChat-2", &first_base, Arc::clone(&runtime));
    let first = sent_head(
        first_listener,
        &chat_request(CHAT, false),
        &first_entry,
        CHAT_REPLY,
    )
    .await;
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            String::from("GIGACHAT_ACCESS_TOKEN"),
            String::from("vault-token-two"),
        );
    let (second_listener, second_base) = loopback().await;
    let second_entry = regional_entry("GigaChat-2", &second_base, runtime);
    let second = sent_head(
        second_listener,
        &chat_request(CHAT, false),
        &second_entry,
        CHAT_REPLY,
    )
    .await;

    assert!(
        first.contains("authorization: Bearer vault-token-one"),
        "{first}"
    );
    assert!(
        second.contains("authorization: Bearer vault-token-two"),
        "{second}"
    );
}

#[tokio::test]
async fn live_gigachat_an_empty_api_base_sends_to_the_manager_base() {
    let (listener, base) = loopback().await;
    let vault_base = format!("{base}/vault/v1");
    let reader = manager(&[
        ("GIGACHAT_ACCESS_TOKEN", "vault-token"),
        ("GIGACHAT_API_BASE", vault_base.as_str()),
    ]);
    let entry = regional_entry(
        "GigaChat-2",
        "",
        live_runtime(&config(), &reader, None, BTreeMap::new()),
    );

    let head = sent_head(listener, &chat_request(CHAT, false), &entry, CHAT_REPLY).await;

    assert!(
        head.starts_with("POST /vault/v1/chat/completions "),
        "{head}"
    );
    assert!(head.contains("authorization: Bearer vault-token"), "{head}");
}

#[tokio::test]
async fn live_gigachat_an_embedding_reaches_the_manager_base_with_the_manager_token() {
    let (listener, base) = loopback().await;
    let vault_base = format!("{base}/vault/v1");
    let reader = manager(&[
        ("GIGACHAT_ACCESS_TOKEN", "vault-token"),
        ("GIGACHAT_API_BASE", vault_base.as_str()),
    ]);
    let entry = regional_entry(
        "EmbeddingsGigaR",
        "",
        live_runtime(&config(), &reader, None, BTreeMap::new()),
    );
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request: EmbeddingRequest::parse(br#"{"model":"emb","input":"hello"}"#)
            .expect("an embedding request"),
    }));

    let head = sent_head(listener, &request, &entry, EMBEDDING_REPLY).await;

    assert!(head.starts_with("POST /vault/v1/embeddings "), "{head}");
    assert!(head.contains("authorization: Bearer vault-token"), "{head}");
}

#[tokio::test]
async fn live_gigachat_a_base_outside_hosted_keys_is_read_from_the_map() {
    let (listener, base) = loopback().await;
    let reader = manager(&[("GIGACHAT_ACCESS_TOKEN", "vault-token")]);
    let environment =
        BTreeMap::from([(String::from("GIGACHAT_API_BASE"), format!("{base}/map/v1"))]);
    let hosted_keys = Some(vec![String::from("GIGACHAT_ACCESS_TOKEN")]);
    let entry = regional_entry(
        "GigaChat-2",
        "",
        live_runtime(&config(), &reader, hosted_keys, environment),
    );

    let head = sent_head(listener, &chat_request(CHAT, false), &entry, CHAT_REPLY).await;

    assert!(head.starts_with("POST /map/v1/chat/completions "), "{head}");
    assert_eq!(asked(&reader), ["GIGACHAT_ACCESS_TOKEN"]);
}
