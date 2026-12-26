use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_openai::embedding::EmbeddingRequest;
use http::header::AUTHORIZATION;
use rstest::rstest;
use secrecy::SecretString;

use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};

use super::{HostedPlatform, catalog, chat, deployment};

const GROQ: &str = "llama-3.1-8b-instant";
const CLOUDFLARE: &str = "@cf/meta/llama-3.1-8b-instruct";
const FIREWORKS_EMBEDDING: &str = "nomic-ai/nomic-embed-text-v1.5";
const NO_SETTINGS: &str = "model_list: []\n";
const GROQ_BASE: &str = "https://api.groq.com/openai/v1/";

fn settings(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config")
}

// a call's own deployment, built fresh like the route's inputs, with an empty base so the chains reach their variables
fn entry(model: &str, api_key: Option<&str>, runtime: &Arc<RegionalRuntime>) -> Deployment {
    let mut entry = deployment(model, false);
    entry.api_base.clear();
    entry.api_key = api_key.map(SecretString::from);
    entry.regional = Some(Arc::clone(runtime));
    entry
}

// the URL and Authorization header one call prepares after its credential stage
async fn sent(
    platform: HostedPlatform,
    request: &OperationRequest,
    mut entry: Deployment,
) -> Result<(String, String), OperationError> {
    let prepared = Provider::HostedPlatform(platform)
        .prepare_with_secrets(request, &mut entry, &catalog())
        .await?;
    let PreparedRequest::HostedPlatform(sent) = prepared else {
        panic!("a hosted request");
    };
    let authorization = sent
        .chat
        .http
        .headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().expect("a text header").to_owned())
        .unwrap_or_default();
    Ok((sent.chat.http.url.to_string(), authorization))
}

fn embedding() -> OperationRequest {
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from(FIREWORKS_EMBEDDING),
        request: serde_json::from_str::<EmbeddingRequest>(r#"{"model":"client","input":"hi"}"#)
            .expect("an embedding request"),
    }))
}

#[tokio::test]
async fn live_groq_sends_the_manager_key_over_the_map_one() {
    let reader = manager(&[("GROQ_API_KEY", "vault-groq")]);
    let environment = BTreeMap::from([(String::from("GROQ_API_KEY"), String::from("map-groq"))]);
    let hosted_keys = Some(vec![String::from("GROQ_API_KEY")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, hosted_keys, environment);

    let (url, authorization) = sent(
        HostedPlatform::Groq,
        &chat(GROQ, false, ""),
        entry(GROQ, None, &runtime),
    )
    .await
    .expect("the groq call");

    assert_eq!(authorization, "Bearer vault-groq");
    assert!(url.starts_with(GROQ_BASE), "{url}");
    assert_eq!(asked(&reader), ["GROQ_API_KEY"]);
}

#[tokio::test]
async fn live_groq_a_rotated_answer_reaches_the_second_call() {
    let reader = manager(&[("GROQ_API_KEY", "vault-one")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, None, BTreeMap::new());
    let request = chat(GROQ, false, "");

    let (_, first) = sent(HostedPlatform::Groq, &request, entry(GROQ, None, &runtime))
        .await
        .expect("the first call");
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("GROQ_API_KEY"), String::from("vault-two"));
    let (_, second) = sent(HostedPlatform::Groq, &request, entry(GROQ, None, &runtime))
        .await
        .expect("the second call");

    assert_eq!(first, "Bearer vault-one");
    assert_eq!(second, "Bearer vault-two");
}

// _complete_groq's `or` stops at the first set key, so GROQ_API_KEY is never asked for
#[rstest]
#[case::deployment_key(NO_SETTINGS, Some("sk-deployment"), "Bearer sk-deployment")]
#[case::litellm_api_key("litellm_settings:\n  api_key: sk-global\n", None, "Bearer sk-global")]
#[case::litellm_groq_key("litellm_settings:\n  groq_key: sk-groq\n", None, "Bearer sk-groq")]
#[tokio::test]
async fn live_groq_a_set_key_leaves_the_variable_unasked(
    #[case] source: &str,
    #[case] api_key: Option<&str>,
    #[case] expected: &str,
) {
    let reader = manager(&[("GROQ_API_KEY", "vault-groq")]);
    let hosted_keys = Some(vec![String::from("GROQ_API_KEY")]);
    let runtime = live_runtime(&settings(source), &reader, hosted_keys, BTreeMap::new());

    let (_, authorization) = sent(
        HostedPlatform::Groq,
        &chat(GROQ, false, ""),
        entry(GROQ, api_key, &runtime),
    )
    .await
    .expect("the groq call");

    assert_eq!(authorization, expected);
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_groq_a_base_only_in_the_map_is_used_and_not_asked() {
    let reader = manager(&[
        ("GROQ_API_KEY", "vault-groq"),
        ("GROQ_API_BASE", "http://vault.example/v1"),
    ]);
    let environment = BTreeMap::from([(
        String::from("GROQ_API_BASE"),
        String::from("http://map.example/openai/v1"),
    )]);
    let hosted_keys = Some(vec![String::from("GROQ_API_KEY")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, hosted_keys, environment);

    let (url, _) = sent(
        HostedPlatform::Groq,
        &chat(GROQ, false, ""),
        entry(GROQ, None, &runtime),
    )
    .await
    .expect("the groq call");

    assert!(url.starts_with("http://map.example/openai/v1/"), "{url}");
    assert_eq!(asked(&reader), ["GROQ_API_KEY"]);
}

#[tokio::test]
async fn live_groq_with_nothing_set_reaches_the_public_base() {
    let reader = manager(&[]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, None, BTreeMap::new());

    let (url, _) = sent(
        HostedPlatform::Groq,
        &chat(GROQ, false, ""),
        entry(GROQ, Some("sk-deployment"), &runtime),
    )
    .await
    .expect("the groq call");

    assert!(url.starts_with(GROQ_BASE), "{url}");
    assert_eq!(asked(&reader), ["GROQ_API_BASE"]);
}

// get_secret's literal_eval turns a manager's "True" into a bool that the key slot refuses ("true" stays text), and the answer names the variable only
#[tokio::test]
async fn live_groq_a_boolean_key_fails_naming_the_variable() {
    let reader = manager(&[("GROQ_API_KEY", "True")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, None, BTreeMap::new());

    let outcome = sent(
        HostedPlatform::Groq,
        &chat(GROQ, false, ""),
        entry(GROQ, None, &runtime),
    )
    .await;

    let Err(OperationError::Provider { response }) = outcome else {
        panic!("a read failure");
    };
    assert_eq!(response.status, 500);
    let body = String::from_utf8(response.body).expect("a text body");
    assert!(body.contains("GROQ_API_KEY"), "{body}");
}

#[tokio::test]
async fn live_groq_a_key_written_into_the_map_after_the_build_reaches_the_next_call() {
    let reader = manager(&[]);
    let runtime = live_runtime(
        &settings(NO_SETTINGS),
        &reader,
        Some(Vec::new()),
        BTreeMap::new(),
    );
    let request = chat(GROQ, false, "");
    let before = sent(HostedPlatform::Groq, &request, entry(GROQ, None, &runtime)).await;

    runtime
        .secrets
        .environment
        .lock()
        .await
        .insert(String::from("GROQ_API_KEY"), String::from("map-groq"));
    let (_, after) = sent(HostedPlatform::Groq, &request, entry(GROQ, None, &runtime))
        .await
        .expect("the call after the write");

    assert!(matches!(before, Err(OperationError::MissingApiKey)));
    assert_eq!(after, "Bearer map-groq");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_cloudflare_its_own_key_leaves_the_global_key_and_the_variable_unasked() {
    let reader = manager(&[("CLOUDFLARE_API_KEY", "vault-cloudflare")]);
    let source = "litellm_settings:\n  api_key: sk-global\n  cloudflare_api_key: sk-cloudflare\n";
    let runtime = live_runtime(&settings(source), &reader, None, BTreeMap::new());
    let mut call = entry(CLOUDFLARE, None, &runtime);
    call.api_base = String::from("https://cloudflare.example/v1");

    let (_, authorization) = sent(
        HostedPlatform::Cloudflare,
        &chat(CLOUDFLARE, false, ""),
        call,
    )
    .await
    .expect("the cloudflare call");

    assert_eq!(authorization, "Bearer sk-cloudflare");
    assert!(asked(&reader).is_empty());
}

// _complete_cloudflare's config reads CLOUDFLARE_ACCOUNT_ID only when no base is left
#[rstest]
#[case::no_base(
    "",
    "https://api.cloudflare.com/client/v4/accounts/vault-account/ai/v1/chat/completions",
    &["CLOUDFLARE_API_BASE", "CLOUDFLARE_ACCOUNT_ID"]
)]
#[case::deployment_base(
    "https://cloudflare.example/v1",
    "https://cloudflare.example/v1/chat/completions",
    &[]
)]
#[tokio::test]
async fn live_cloudflare_reads_the_account_id_only_without_a_base(
    #[case] api_base: &str,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let reader = manager(&[("CLOUDFLARE_ACCOUNT_ID", "vault-account")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = entry(CLOUDFLARE, Some("sk-deployment"), &runtime);
    call.api_base = String::from(api_base);

    let (url, _) = sent(
        HostedPlatform::Cloudflare,
        &chat(CLOUDFLARE, false, ""),
        call,
    )
    .await
    .expect("the cloudflare call");

    assert_eq!(url, expected);
    assert_eq!(asked(&reader), names);
}

#[rstest]
#[case::manager_key(NO_SETTINGS, "Bearer vault-fireworks", &["FIREWORKS_AI_API_KEY"])]
#[case::litellm_api_key("litellm_settings:\n  api_key: sk-global\n", "Bearer sk-global", &[])]
#[tokio::test]
async fn live_fireworks_embedding_reads_its_key_through_the_manager(
    #[case] source: &str,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let reader = manager(&[("FIREWORKS_AI_API_KEY", "vault-fireworks")]);
    let hosted_keys = Some(vec![String::from("FIREWORKS_AI_API_KEY")]);
    let runtime = live_runtime(&settings(source), &reader, hosted_keys, BTreeMap::new());

    let (_, authorization) = sent(
        HostedPlatform::FireworksAi,
        &embedding(),
        entry(FIREWORKS_EMBEDDING, None, &runtime),
    )
    .await
    .expect("the fireworks embedding");

    assert_eq!(authorization, expected);
    assert_eq!(asked(&reader), names);
}
