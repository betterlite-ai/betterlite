use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::params::ParameterError;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::time::timeout;

use super::{EXCHANGE_TIMEOUT, client, serve};
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::compatible_providers::Compatible;
use crate::compatible_providers::tests::live_credentials::{catalog, config, embedding, entry};
use crate::operation::OperationError;
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;

const NO_SETTINGS: &str = "model_list: []\n";
const MODEL: &str = "embedding-model";
const PLACEHOLDER: &str = "fake-api-key";
const BASE: &str = "OPENAI_LIKE_API_BASE";
const KEY: &str = "OPENAI_LIKE_API_KEY";
const OPENAI_LIKE: Compatible = Compatible {
    provider: ProviderId::OpenaiLike,
};

// a loopback upstream and the /v1 base that reaches it
async fn upstream() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let base = format!("http://{}/v1", listener.local_addr().expect("the address"));
    (listener, base)
}

// a self-hosted member's deployment carries the self-hosted runtime prepare reads beside the gateway runtime the stage reads
fn member_entry(api_key: Option<&str>, runtime: &Arc<RegionalRuntime>) -> Deployment {
    let mut call = entry(MODEL, api_key, runtime);
    let built = SelfHostedRuntime::new(
        &config(NO_SETTINGS),
        BTreeMap::new(),
        &Arc::new(client()),
        &Arc::new(ModelCatalog::default()),
    )
    .expect("the self-hosted runtime");
    call.self_hosted = Some(Arc::new(built));
    call
}

// one embedding through prepare_with_secrets and execute, answering the request text the listener read
async fn sent(
    provider: &Provider,
    mut call: Deployment,
    listener: &TcpListener,
) -> Result<String, OperationError> {
    let request = embedding(MODEL);
    let prepared = provider
        .prepare_with_secrets(&request, &mut call, &catalog())
        .await?;
    let client = client();
    let (served, answer) = timeout(EXCHANGE_TIMEOUT, async {
        tokio::join!(serve(listener), provider.execute(&client, &prepared, &call))
    })
    .await
    .expect("the exchange ends in time");
    assert!(matches!(answer?, Upstream::Buffered(_)));
    Ok(served)
}

fn authorization(request: &str) -> String {
    request
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim().to_owned())
        .unwrap_or_default()
}

#[tokio::test]
async fn live_openai_like_sends_the_manager_key_over_the_map_one() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(KEY, "vault-openai-like")]);
    let environment = BTreeMap::from([
        (KEY.to_owned(), String::from("map-openai-like")),
        (BASE.to_owned(), base),
    ]);
    let hosted_keys = Some(vec![KEY.to_owned()]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, environment);

    let request = sent(
        &Provider::Compatible(OPENAI_LIKE),
        entry(MODEL, None, &runtime),
        &listener,
    )
    .await
    .expect("the openai_like embedding");

    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    assert_eq!(authorization(&request), "Bearer vault-openai-like");
    assert_eq!(asked(&reader), [KEY]);
}

#[tokio::test]
async fn live_openai_like_a_changed_reader_answer_reaches_the_next_call() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(KEY, "vault-one")]);
    let hosted_keys = Some(vec![KEY.to_owned()]);
    let environment = BTreeMap::from([(BASE.to_owned(), base)]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, environment);
    let provider = Provider::Compatible(OPENAI_LIKE);

    let first = sent(&provider, entry(MODEL, None, &runtime), &listener)
        .await
        .expect("the first embedding");
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(KEY.to_owned(), String::from("vault-two"));
    let second = sent(&provider, entry(MODEL, None, &runtime), &listener)
        .await
        .expect("the second embedding");

    assert_eq!(authorization(&first), "Bearer vault-one");
    assert_eq!(authorization(&second), "Bearer vault-two");
}

// a name outside hosted_keys reads the live map, so the reader is never asked for the base
#[tokio::test]
async fn live_openai_like_a_base_only_in_the_map_is_sent_and_not_asked() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(BASE, "http://vault.invalid/v1")]);
    let hosted_keys = Some(vec![KEY.to_owned()]);
    let environment = BTreeMap::from([(BASE.to_owned(), base)]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, environment);

    let request = sent(
        &Provider::Compatible(OPENAI_LIKE),
        entry(MODEL, Some("sk-deployment"), &runtime),
        &listener,
    )
    .await
    .expect("the openai_like embedding");

    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    assert_eq!(authorization(&request), "Bearer sk-deployment");
    assert!(asked(&reader).is_empty());
}

// main.py's key chain reads litellm.api_key, then litellm.openai_like_key, before OPENAI_LIKE_API_KEY
#[rstest]
#[case::api_key("api_key", "sk-litellm")]
#[case::openai_like_key("openai_like_key", "sk-like")]
#[tokio::test]
async fn live_openai_like_a_litellm_key_leaves_the_variable_unasked(
    #[case] setting: &str,
    #[case] value: &str,
) {
    let (listener, base) = upstream().await;
    let reader = manager(&[(KEY, "vault-openai-like")]);
    let hosted_keys = Some(vec![KEY.to_owned()]);
    let environment = BTreeMap::from([(BASE.to_owned(), base)]);
    let source = format!("litellm_settings:\n  {setting}: {value}\n");
    let runtime = live_runtime(&config(&source), &reader, hosted_keys, environment);

    let request = sent(
        &Provider::Compatible(OPENAI_LIKE),
        entry(MODEL, None, &runtime),
        &listener,
    )
    .await
    .expect("the openai_like embedding");

    assert_eq!(authorization(&request), format!("Bearer {value}"));
    assert!(asked(&reader).is_empty());
}

// the arm reads a key only `if api_key is None`, so an empty one is sent as it came
#[tokio::test]
async fn live_openai_like_an_empty_deployment_key_is_sent_and_no_key_is_read() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(KEY, "vault-openai-like")]);
    let hosted_keys = Some(vec![KEY.to_owned()]);
    let environment = BTreeMap::from([
        (KEY.to_owned(), String::from("map-openai-like")),
        (BASE.to_owned(), base),
    ]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, environment);

    let request = sent(
        &Provider::Compatible(OPENAI_LIKE),
        entry(MODEL, Some(""), &runtime),
        &listener,
    )
    .await
    .expect("the openai_like embedding");

    assert_eq!(authorization(&request), "Bearer");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_openai_like_an_empty_base_falls_through_to_the_variable() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(BASE, base.as_str())]);
    let hosted_keys = Some(vec![BASE.to_owned()]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, BTreeMap::new());

    let request = sent(
        &Provider::Compatible(OPENAI_LIKE),
        entry(MODEL, Some("sk-deployment"), &runtime),
        &listener,
    )
    .await
    .expect("the openai_like embedding");

    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    assert_eq!(asked(&reader), [BASE]);
}

// from_params gives a deployment without a base the OpenAI one, which the openai_like chain reads as unset
#[tokio::test]
async fn live_openai_like_the_openai_default_base_reaches_the_base_variable() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(BASE, base.as_str())]);
    let hosted_keys = Some(vec![BASE.to_owned()]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, BTreeMap::new());
    let mut call = entry(MODEL, Some("sk-deployment"), &runtime);
    call.api_base = String::from("https://api.openai.com/v1");

    let request = sent(&Provider::Compatible(OPENAI_LIKE), call, &listener)
        .await
        .expect("the openai_like embedding");

    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    assert_eq!(asked(&reader), [BASE]);
}

#[tokio::test]
async fn live_openai_like_a_key_written_into_the_map_after_the_build_reaches_the_next_call() {
    let (listener, base) = upstream().await;
    let reader = manager(&[]);
    let environment = BTreeMap::from([(BASE.to_owned(), base)]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, Some(Vec::new()), environment);
    let provider = Provider::Compatible(OPENAI_LIKE);

    let before = sent(&provider, entry(MODEL, None, &runtime), &listener).await;
    runtime
        .secrets
        .environment
        .lock()
        .await
        .insert(KEY.to_owned(), String::from("map-openai-like"));
    let after = sent(&provider, entry(MODEL, None, &runtime), &listener)
        .await
        .expect("the embedding after the write");

    let Err(OperationError::Parameters {
        source: ParameterError::Encode { source },
    }) = before
    else {
        panic!("the first call must fail key validation");
    };
    assert!(source.to_string().contains("Missing API Key"));
    assert_eq!(authorization(&after), "Bearer map-openai-like");
    assert!(asked(&reader).is_empty());
}

// get_llm_provider hands llamafile and lm_studio the placeholder key, so the shared arm's key chain is never reached
#[rstest]
#[case::llamafile(SelfHosted::Llamafile)]
#[case::lm_studio(SelfHosted::LmStudio)]
#[tokio::test]
async fn live_self_hosted_the_placeholder_key_is_sent_and_no_key_is_read(
    #[case] member: SelfHosted,
) {
    let (listener, base) = upstream().await;
    let reader = manager(&[(KEY, "vault-openai-like")]);
    let hosted_keys = Some(vec![KEY.to_owned()]);
    let environment = BTreeMap::from([(BASE.to_owned(), base)]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, environment);

    let request = sent(
        &Provider::SelfHosted(member),
        member_entry(Some(PLACEHOLDER), &runtime),
        &listener,
    )
    .await
    .expect("the self-hosted embedding");

    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    assert_eq!(authorization(&request), "Bearer fake-api-key");
    assert!(asked(&reader).is_empty());
}

// an lm_studio row with no base falls through litellm.api_base to OPENAI_LIKE_API_BASE
#[tokio::test]
async fn live_lm_studio_an_empty_base_is_sent_to_the_manager_base() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(BASE, base.as_str())]);
    let hosted_keys = Some(vec![BASE.to_owned()]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, BTreeMap::new());

    let request = sent(
        &Provider::SelfHosted(SelfHosted::LmStudio),
        member_entry(Some(PLACEHOLDER), &runtime),
        &listener,
    )
    .await
    .expect("the lm_studio embedding");

    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    assert_eq!(asked(&reader), [BASE]);
}

#[tokio::test]
async fn live_lm_studio_the_litellm_base_leaves_the_base_variable_unasked() {
    let (listener, base) = upstream().await;
    let reader = manager(&[(BASE, "http://vault.invalid/v1")]);
    let hosted_keys = Some(vec![BASE.to_owned()]);
    let source = format!("litellm_settings:\n  api_base: {base}\n");
    let runtime = live_runtime(&config(&source), &reader, hosted_keys, BTreeMap::new());

    let request = sent(
        &Provider::SelfHosted(SelfHosted::LmStudio),
        member_entry(Some(PLACEHOLDER), &runtime),
        &listener,
    )
    .await
    .expect("the lm_studio embedding");

    assert!(request.starts_with("POST /v1/embeddings "), "{request}");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_ollama_embedding_asks_for_nothing() {
    let reader = manager(&[
        (BASE, "http://vault.invalid/v1"),
        (KEY, "vault-openai-like"),
    ]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = member_entry(None, &runtime);

    let prepared = Provider::SelfHosted(SelfHosted::Ollama)
        .prepare_with_secrets(&embedding(MODEL), &mut call, &catalog())
        .await
        .expect("the ollama embedding");

    assert!(matches!(prepared, PreparedRequest::SelfHosted(_)));
    assert!(asked(&reader).is_empty());
}
