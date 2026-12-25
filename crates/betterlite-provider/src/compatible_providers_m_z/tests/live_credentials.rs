#![cfg(test)]

use std::collections::BTreeMap;

use http::header::AUTHORIZATION;
use rstest::rstest;

use super::chat_operation;
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::compatible_providers::Compatible;
use crate::compatible_providers::tests::live_credentials::{catalog, config, embedding, entry};
use crate::operation::{OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};

const NO_SETTINGS: &str = "model_list: []\n";
const GLOBAL_KEY: &str = "litellm_settings:\n  api_key: sk-global\n";
const MESSAGES: &str = r#"{"messages":[{"role":"user","content":"hi"}]}"#;

// the URL and Authorization header a bare m_z request carries
fn url_and_authorization(prepared: &PreparedRequest) -> (String, String) {
    let (PreparedRequest::Chat(sent)
    | PreparedRequest::Stream(sent)
    | PreparedRequest::Embedding(sent)) = prepared
    else {
        panic!("a bare m_z request");
    };
    let authorization = sent
        .http
        .headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().expect("a text header").to_owned())
        .unwrap_or_default();
    (sent.http.url.to_string(), authorization)
}

// one call prepared after Compatible's credential stage, as the route runs it
async fn sent(slug: &str, request: &OperationRequest, mut call: Deployment) -> (String, String) {
    let adapter = Compatible::from_slug(slug).expect("a compatible host");
    let prepared = Provider::Compatible(adapter)
        .prepare_with_secrets(request, &mut call, &catalog())
        .await
        .expect("the prepared call");
    url_and_authorization(&prepared)
}

// _complete_maritalk's `or` stops at litellm.maritalk_key; with nothing set the manager's MARITALK_API_KEY is sent
#[rstest]
#[case::own_key(
    "litellm_settings:\n  maritalk_key: sk-maritalk\n",
    "vault-maritalk",
    "Bearer sk-maritalk",
    &["MARITALK_API_BASE"]
)]
#[case::nothing_set(
    NO_SETTINGS,
    "vault-maritalk",
    "Bearer vault-maritalk",
    &["MARITALK_API_KEY", "MARITALK_API_BASE"]
)]
#[case::lowercase_text(
    NO_SETTINGS,
    "true",
    "Bearer true",
    &["MARITALK_API_KEY", "MARITALK_API_BASE"]
)]
#[tokio::test]
async fn live_maritalk_reads_its_variable_only_without_its_own_key(
    #[case] source: &str,
    #[case] answer: &str,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let reader = manager(&[("MARITALK_API_KEY", answer)]);
    let runtime = live_runtime(&config(source), &reader, None, BTreeMap::new());
    let call = entry("sabia", None, &runtime);
    let request = OperationRequest::Chat(Box::new(chat_operation(&call, MESSAGES)));

    let (url, authorization) = sent("maritalk", &request, call).await;

    assert_eq!(authorization, expected);
    assert_eq!(url, "https://chat.maritaca.ai/api/chat/completions");
    assert_eq!(asked(&reader), names);
}

#[rstest]
#[case::absent(&[])]
#[case::boolean(&[("OVHCLOUD_API_KEY", "True"), ("OVHCLOUD_API_BASE", "False")])]
#[tokio::test]
async fn live_ovhcloud_chat_asks_its_variable_before_the_litellm_key(
    #[case] answers: &[(&str, &str)],
) {
    let reader = manager(answers);
    let runtime = live_runtime(&config(GLOBAL_KEY), &reader, None, BTreeMap::new());
    let call = entry("ovh-model", None, &runtime);
    let request = OperationRequest::Chat(Box::new(chat_operation(&call, MESSAGES)));

    let (url, authorization) = sent("ovhcloud", &request, call).await;

    assert_eq!(
        url,
        "https://oai.endpoints.kepler.ai.cloud.ovh.net/v1/chat/completions"
    );
    assert_eq!(authorization, "Bearer sk-global");
    assert_eq!(asked(&reader), ["OVHCLOUD_API_KEY", "OVHCLOUD_API_BASE"]);
}

#[rstest]
#[case::nadir("nadir")]
#[case::maritalk("maritalk")]
#[tokio::test]
async fn live_no_embedding_arm_preserves_the_router_identity(#[case] slug: &str) {
    let reader = manager(&[
        ("NADIR_API_KEY", "vault-nadir"),
        ("MARITALK_API_KEY", "vault-sabia"),
    ]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = entry("embed", None, &runtime);
    call.api_base = String::from("https://custom.test/v1");
    let original = call.endpoint.clone();
    let adapter = Compatible::from_slug(slug).unwrap();
    adapter
        .credentials(&embedding("embed"), &mut call)
        .await
        .unwrap();

    assert!(call.api_key.is_none());
    assert_eq!(call.endpoint, original);
    assert!(asked(&reader).is_empty());
}

// the Nebius embedding arm reads litellm.api_key before NEBIUS_API_KEY
#[tokio::test]
async fn live_nebius_embedding_a_litellm_key_leaves_the_variable_unasked() {
    let reader = manager(&[("NEBIUS_API_KEY", "vault-nebius")]);
    let hosted_keys = Some(vec![String::from("NEBIUS_API_KEY")]);
    let runtime = live_runtime(&config(GLOBAL_KEY), &reader, hosted_keys, BTreeMap::new());
    let mut call = entry("nebius-embed", None, &runtime);
    call.api_base = String::from("https://nebius.test/v1");

    let (_, authorization) = sent("nebius", &embedding("nebius-embed"), call).await;

    assert_eq!(authorization, "Bearer sk-global");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_sambanova_embedding_without_a_base_sends_to_the_manager_base() {
    let reader = manager(&[("SAMBANOVA_API_BASE", "http://vault.example/v1")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());

    let (url, authorization) = sent(
        "sambanova",
        &embedding("sambanova-embed"),
        entry("sambanova-embed", Some("sk-deployment"), &runtime),
    )
    .await;

    assert_eq!(url, "http://vault.example/v1/embeddings");
    assert_eq!(authorization, "Bearer sk-deployment");
    assert_eq!(asked(&reader), ["SAMBANOVA_API_BASE"]);
}

// _complete_nadir reads a base chain and no key name
#[tokio::test]
async fn live_nadir_chat_asks_for_its_base_and_no_key() {
    let reader = manager(&[]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let call = entry("nadir-model", Some("sk-deployment"), &runtime);
    let request = OperationRequest::Chat(Box::new(chat_operation(&call, MESSAGES)));

    let (url, authorization) = sent("nadir", &request, call).await;

    assert_eq!(url, "https://api.getnadir.com/v1/chat/completions");
    assert_eq!(authorization, "Bearer sk-deployment");
    assert_eq!(asked(&reader), ["NADIR_API_BASE"]);
}

#[tokio::test]
async fn live_nadir_stream_sets_the_endpoint_on_the_call() {
    let reader = manager(&[("NADIR_API_BASE", "https://live.test/v1/")]);
    let runtime = live_runtime(&config(GLOBAL_KEY), &reader, None, BTreeMap::new());
    let mut call = entry("nadir-model", None, &runtime);
    let request = OperationRequest::Stream(Box::new(chat_operation(&call, MESSAGES)));
    let adapter = Compatible::from_slug("nadir").unwrap();

    let prepared = Provider::Compatible(adapter)
        .prepare_with_secrets(&request, &mut call, &catalog())
        .await
        .unwrap();

    assert_eq!(call.api_base, "https://live.test/v1/");
    assert_eq!(
        call.endpoint.as_str(),
        "https://live.test/v1/chat/completions"
    );
    let (url, authorization) = url_and_authorization(&prepared);
    assert_eq!(url, call.endpoint.as_str());
    assert!(authorization.is_empty());
    assert_eq!(asked(&reader), ["NADIR_API_BASE"]);
}

#[tokio::test]
async fn live_wandb_embedding_keeps_the_endpoint_for_the_resolved_base() {
    let reader = manager(&[
        ("WANDB_API_KEY", "vault-wandb"),
        ("WANDB_API_BASE", "https://live.test/v1"),
    ]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = entry("embed", None, &runtime);
    call.api_base = String::from("https://api.openai.com/v1");
    let adapter = Compatible::from_slug("wandb").unwrap();

    let prepared = Provider::Compatible(adapter)
        .prepare_with_secrets(&embedding("embed"), &mut call, &catalog())
        .await
        .unwrap();

    assert_eq!(
        call.endpoint.as_str(),
        "https://live.test/v1/chat/completions"
    );
    let (url, authorization) = url_and_authorization(&prepared);
    assert_eq!(url, "https://live.test/v1/embeddings");
    assert_eq!(authorization, "Bearer vault-wandb");
    assert_eq!(asked(&reader), ["WANDB_API_KEY", "WANDB_API_BASE"]);
}

#[tokio::test]
async fn live_ovhcloud_keeps_the_manager_base_even_when_it_matches_the_placeholder() {
    let reader = manager(&[("OVHCLOUD_API_BASE", "https://api.openai.com/v1")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let call = entry("ovh-model", Some("sk-deployment"), &runtime);
    let request = OperationRequest::Chat(Box::new(chat_operation(&call, MESSAGES)));

    let (url, authorization) = sent("ovhcloud", &request, call).await;

    assert_eq!(url, "https://api.openai.com/v1/chat/completions");
    assert_eq!(authorization, "Bearer sk-deployment");
    assert_eq!(asked(&reader), ["OVHCLOUD_API_BASE"]);
}

#[rstest]
#[case::key("MARITALK_API_KEY", &["MARITALK_API_KEY"])]
#[case::base("MARITALK_API_BASE", &["MARITALK_API_KEY", "MARITALK_API_BASE"])]
#[tokio::test]
async fn live_maritalk_rejects_a_boolean_without_echoing_the_answer(
    #[case] variable: &str,
    #[case] names: &[&str],
) {
    let reader = manager(&[(variable, "True")]);
    let runtime = live_runtime(&config(GLOBAL_KEY), &reader, None, BTreeMap::new());
    let mut call = entry("sabia", None, &runtime);
    let request = OperationRequest::Chat(Box::new(chat_operation(&call, MESSAGES)));
    let adapter = Compatible::from_slug("maritalk").unwrap();

    let error = Provider::Compatible(adapter)
        .prepare_with_secrets(&request, &mut call, &catalog())
        .await
        .unwrap_err();

    let OperationError::Provider { response } = error else {
        panic!("a credential read failure");
    };
    assert_eq!(response.status, 500);
    let body = String::from_utf8(response.body).unwrap();
    assert!(body.contains(variable));
    assert!(!body.contains("True"));
    assert_eq!(asked(&reader), names);
}

// the setup wizard and the Python binding prepare without the regional runtime, so no stage runs and nothing is read
#[test]
fn custom_without_stage_maritalk_sends_its_own_key_to_the_public_base() {
    let reader = manager(&[("MARITALK_API_KEY", "vault-maritalk")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = entry("sabia", Some("sk-deployment"), &runtime);
    call.regional = None;
    let request = OperationRequest::Chat(Box::new(chat_operation(&call, MESSAGES)));

    let prepared = Compatible::from_slug("maritalk")
        .expect("a compatible host")
        .prepare(&request, &call, &catalog())
        .expect("the prepared call");

    let (url, authorization) = url_and_authorization(&prepared);
    assert_eq!(url, "https://chat.maritaca.ai/api/chat/completions");
    assert_eq!(authorization, "Bearer sk-deployment");
    assert!(asked(&reader).is_empty());
}
