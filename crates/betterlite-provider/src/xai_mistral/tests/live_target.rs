use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use http::header::AUTHORIZATION;
use rstest::rstest;
use secrecy::SecretString;

use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};
use crate::xai_mistral::XaiMistral;
use crate::xai_mistral::contract::XaiMistralPrepared;

use super::{catalog, listed, shared_environment};

const XAI: &str = "xai/grok-4";
const CODESTRAL: &str = "codestral/codestral-latest";

// the regional runtime over an empty config, the reader holding the hosted names and the map the rest
fn regional(
    reader: &Arc<RecordingReader>,
    hosted_keys: &[&str],
    environment: &[(&str, &str)],
) -> Arc<RegionalRuntime> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("model_list: []\n")
    .expect("the config");
    let keys = hosted_keys.iter().map(|name| (*name).to_owned()).collect();
    let map = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    live_runtime(&config, reader, Some(keys), map)
}

// a router-built deployment with no base and no key, so the chains reach their variables
fn bare(model: &str, runtime: &Arc<RegionalRuntime>) -> Deployment {
    let mut entry = listed(model);
    entry.api_base.clear();
    entry.api_key = None;
    entry.regional = Some(Arc::clone(runtime));
    entry
}

// the URL and Authorization header one chat call prepares after its credential stage
async fn sent(mut entry: Deployment) -> Result<(String, String), OperationError> {
    let chat = ChatOperation {
        model: entry.model.clone(),
        control: ControlOptions::default(),
        request: ChatRequest::parse(
            br#"{"model":"alias","messages":[{"role":"user","content":"hello"}]}"#,
        )
        .expect("a chat request"),
    };
    let request = OperationRequest::Chat(Box::new(chat));
    let prepared = Provider::XaiMistral(XaiMistral)
        .prepare_with_secrets(&request, &mut entry, &catalog())
        .await?;
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("an xAI or Mistral HTTP request");
    };
    let authorization = plan
        .chat
        .http
        .headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().expect("a text header").to_owned())
        .unwrap_or_default();
    Ok((plan.chat.http.url.to_string(), authorization))
}

#[tokio::test]
async fn live_xai_sends_the_manager_key_and_a_rotated_answer_reaches_the_next_call() {
    let reader = manager(&[("XAI_API_KEY", "vault-xai-one")]);
    let runtime = regional(&reader, &["XAI_API_KEY"], &[]);

    let (url, first) = sent(bare(XAI, &runtime)).await.expect("the first call");
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("XAI_API_KEY"), String::from("vault-xai-two"));
    let (_, second) = sent(bare(XAI, &runtime)).await.expect("the second call");

    assert_eq!(url, "https://api.x.ai/v1/chat/completions");
    assert_eq!(first, "Bearer vault-xai-one");
    assert_eq!(second, "Bearer vault-xai-two");
    assert_eq!(asked(&reader), ["XAI_API_KEY", "XAI_API_KEY"]);
}

// the chat order reads the loaded litellm.xai_key before XAI_API_KEY and never the generic litellm.api_key
#[rstest]
#[case::module_key(
    "litellm_settings:\n  api_key: generic\n  xai_key: module\n",
    "Bearer module",
    &[]
)]
#[case::generic_only(
    "litellm_settings:\n  api_key: generic\n",
    "Bearer vault-xai",
    &["XAI_API_KEY"]
)]
#[tokio::test]
async fn live_xai_a_loaded_xai_key_leaves_the_variable_unasked(
    #[case] yaml: &str,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let reader = manager(&[("XAI_API_KEY", "vault-xai")]);
    let runtime = regional(&reader, &["XAI_API_KEY"], &[]);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .expect("the config");
    let (_, client, _) = shared_environment(BTreeMap::new());
    let mut entry = bare(XAI, &runtime);
    entry.subscription = Some(Arc::new(SubscriptionRuntime::new(&config, &client)));

    let (_, authorization) = sent(entry).await.expect("the xai call");

    assert_eq!(authorization, expected);
    assert_eq!(asked(&reader), reads);
}

// XAI_API_BASE sits outside hosted_keys, so get_secret_str answers it from the process map without asking the manager
#[tokio::test]
async fn live_xai_reads_a_base_held_only_in_the_map_without_the_manager() {
    let reader = manager(&[("XAI_API_BASE", "http://vault.test/v1")]);
    let runtime = regional(
        &reader,
        &["XAI_API_KEY"],
        &[("XAI_API_BASE", "http://map.test/v2")],
    );
    let mut entry = bare(XAI, &runtime);
    entry.api_key = Some(SecretString::from("sk-deployment"));

    let (url, authorization) = sent(entry).await.expect("the xai call");

    assert_eq!(url, "http://map.test/v2/chat/completions");
    assert_eq!(authorization, "Bearer sk-deployment");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_codestral_sends_the_manager_key_over_the_public_base() {
    let reader = manager(&[("CODESTRAL_API_KEY", "vault-codestral")]);
    let runtime = regional(&reader, &["CODESTRAL_API_KEY"], &[]);

    let (url, authorization) = sent(bare(CODESTRAL, &runtime))
        .await
        .expect("the codestral call");

    assert_eq!(url, "https://codestral.mistral.ai/v1/chat/completions");
    assert_eq!(authorization, "Bearer vault-codestral");
    assert_eq!(asked(&reader), ["CODESTRAL_API_KEY"]);
}

// the manager branch of get_secret turns "True" into a bool through ast.literal_eval, and the str slot answers an error that names the variable and never its value
#[tokio::test]
async fn live_codestral_a_boolean_base_answers_an_error_naming_it() {
    let reader = manager(&[("CODESTRAL_API_KEY", "vault-codestral")]);
    let runtime = regional(
        &reader,
        &["CODESTRAL_API_KEY"],
        &[("CODESTRAL_API_BASE", "True")],
    );

    let outcome = sent(bare(CODESTRAL, &runtime)).await;

    let Err(OperationError::Provider { response }) = outcome else {
        panic!("a read failure");
    };
    assert_eq!(response.status, 500);
    let message = str::from_utf8(&response.body).expect("a text body");
    assert!(message.contains("CODESTRAL_API_BASE"), "{message}");
    assert!(asked(&reader).is_empty());
}

// with every name held by the manager, a deployment that carries its own key and base still asks for nothing
#[rstest]
#[case::xai(XAI)]
#[case::codestral(CODESTRAL)]
#[tokio::test]
async fn live_xai_mistral_a_deployment_with_key_and_base_asks_for_nothing(#[case] model: &str) {
    let reader = manager(&[
        ("XAI_API_BASE", "http://vault.test/v1"),
        ("XAI_API_KEY", "vault-xai"),
        ("CODESTRAL_API_BASE", "http://vault.test/v1"),
        ("CODESTRAL_API_KEY", "vault-codestral"),
    ]);
    let names = [
        "XAI_API_BASE",
        "XAI_API_KEY",
        "CODESTRAL_API_BASE",
        "CODESTRAL_API_KEY",
    ];
    let runtime = regional(&reader, &names, &[]);
    let mut entry = listed(model);
    entry.regional = Some(Arc::clone(&runtime));

    let (url, authorization) = sent(entry).await.expect("the call");

    assert_eq!(url, "https://example.com/v1/chat/completions");
    assert_eq!(authorization, "Bearer secret");
    assert!(asked(&reader).is_empty());
}
