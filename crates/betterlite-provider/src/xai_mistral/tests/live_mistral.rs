#![cfg(test)]

use super::live_target::{chat, prepare};
use super::{
    Deployment, OperationError, OperationRequest, PreparedRequest, ProxiedClient,
    SelfHostedRuntime, XaiMistral, catalog, environment_secrets, shared_environment, target,
};
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::compatible_providers::tests::live_credentials::{config, embedding, entry};
use crate::provider::Provider;
use crate::provider::credentials::Purpose;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{
    asked, live_runtime as regional, manager,
};
use http::header::AUTHORIZATION;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;

const MISTRAL: &str = "mistral/small";

// a litellm_settings block reaches the stage through the self-hosted runtime's settings
fn with_litellm(call: &mut Deployment, source: &str) {
    let (_, client, models) = shared_environment(BTreeMap::new());
    let runtime = SelfHostedRuntime::new(&config(source), BTreeMap::new(), &client, &models);
    call.self_hosted = Some(Arc::new(runtime.unwrap()));
}

// no manager, so the map answers every name and a lowercase true reads as the boolean it parses to
fn unmanaged(map: BTreeMap<String, String>) -> Arc<RegionalRuntime> {
    let (loaded, client, models) = shared_environment(BTreeMap::new());
    let media: &ProxiedClient = &client;
    let runtime = RegionalRuntime::new(&loaded, media, models, environment_secrets(map));
    Arc::new(runtime.unwrap())
}

#[tokio::test]
async fn live_mistral_chat_sends_the_hosted_key_and_its_rotation() {
    let reader = manager(&[("MISTRAL_API_KEY", "first")]);
    let runtime = regional(
        &config("{}"),
        &reader,
        Some(vec!["MISTRAL_API_KEY".to_owned()]),
        BTreeMap::new(),
    );
    let mut call = entry(MISTRAL, None, &runtime);
    let first = prepare(&mut call, &OperationRequest::Chat(chat(MISTRAL)))
        .await
        .unwrap();
    assert_eq!(first.headers[AUTHORIZATION], "Bearer first");
    assert_eq!(
        first.url.as_str(),
        "https://api.mistral.ai/v1/chat/completions"
    );
    reader
        .answers
        .lock()
        .unwrap()
        .insert("MISTRAL_API_KEY".to_owned(), "second".to_owned());
    let mut next = entry(MISTRAL, None, &runtime);
    let second = prepare(&mut next, &OperationRequest::Stream(chat(MISTRAL)))
        .await
        .unwrap();
    assert_eq!(second.headers[AUTHORIZATION], "Bearer second");
    assert_eq!(asked(&reader), ["MISTRAL_API_KEY", "MISTRAL_API_KEY"]);
}

#[rstest]
#[case::key_only(
    "litellm_settings: {api_key: generic}",
    "https://managed.example/v1/chat/completions",
    &["MISTRAL_API_BASE"]
)]
#[case::key_and_base(
    "litellm_settings: {api_key: generic, api_base: 'https://global.example/v1'}",
    "https://global.example/v1/chat/completions",
    &[]
)]
#[tokio::test]
async fn live_mistral_litellm_settings_come_before_the_variables(
    #[case] source: &str,
    #[case] url: &str,
    #[case] reads: &[&str],
) {
    let reader = manager(&[
        ("MISTRAL_API_KEY", "managed"),
        ("MISTRAL_API_BASE", "https://managed.example/v1"),
    ]);
    let runtime = regional(&config("{}"), &reader, None, BTreeMap::new());
    let mut call = entry(MISTRAL, None, &runtime);
    with_litellm(&mut call, source);
    let sent = prepare(&mut call, &OperationRequest::Chat(chat(MISTRAL)))
        .await
        .unwrap();
    assert_eq!(sent.headers[AUTHORIZATION], "Bearer generic");
    assert_eq!(sent.url.as_str(), url);
    assert_eq!(asked(&reader), reads);
}

#[tokio::test]
async fn live_mistral_empty_base_reads_the_unhosted_map_base() {
    let reader = manager(&[
        ("MISTRAL_API_KEY", "held"),
        ("MISTRAL_API_BASE", "https://manager.example/v1"),
    ]);
    let map = BTreeMap::from([(
        "MISTRAL_API_BASE".to_owned(),
        "https://map.example/v1".to_owned(),
    )]);
    let runtime = regional(
        &config("{}"),
        &reader,
        Some(vec!["MISTRAL_API_KEY".to_owned()]),
        map,
    );
    let mut call = entry(MISTRAL, Some(""), &runtime);
    let sent = prepare(&mut call, &OperationRequest::Chat(chat(MISTRAL)))
        .await
        .unwrap();
    assert_eq!(sent.headers[AUTHORIZATION], "Bearer held");
    assert_eq!(sent.url.as_str(), "https://map.example/v1/chat/completions");
    assert_eq!(call.endpoint, sent.url);
    assert_eq!(asked(&reader), ["MISTRAL_API_KEY"]);
}

#[rstest]
#[case::manager(Some("True"), None)]
#[case::environment(None, Some("true"))]
#[tokio::test]
async fn live_mistral_boolean_key_names_the_variable_on_a_chat(
    #[case] managed: Option<&str>,
    #[case] variable: Option<&str>,
) {
    let map = variable
        .map(|value| ("MISTRAL_API_KEY".to_owned(), value.to_owned()))
        .into_iter()
        .collect();
    let runtime = match managed {
        Some(answer) => {
            let reader = manager(&[("MISTRAL_API_KEY", answer)]);
            regional(&config("{}"), &reader, None, map)
        }
        None => unmanaged(map),
    };
    let mut call = entry(MISTRAL, None, &runtime);
    let Err(OperationError::Provider { response }) =
        prepare(&mut call, &OperationRequest::Chat(chat(MISTRAL))).await
    else {
        panic!("expected a secret read failure")
    };
    assert_eq!(response.status, 500);
    assert_eq!(
        response.body,
        b"MISTRAL_API_KEY holds a boolean where a text value belongs"
    );
}

#[tokio::test]
async fn live_mistral_embedding_reads_only_the_key() {
    let reader = manager(&[
        ("MISTRAL_API_KEY", "vector-key"),
        ("MISTRAL_API_BASE", "https://manager.example/v1"),
    ]);
    let runtime = regional(&config("{}"), &reader, None, BTreeMap::new());
    let mut call = entry(MISTRAL, None, &runtime);
    let prepared = Provider::XaiMistral(XaiMistral)
        .prepare_with_secrets(&embedding(MISTRAL), &mut call, &catalog())
        .await
        .unwrap();
    let PreparedRequest::Embedding(plan) = prepared else {
        panic!("expected an embedding")
    };
    assert_eq!(
        plan.http.url.as_str(),
        "https://api.mistral.ai/v1/embeddings"
    );
    assert_eq!(plan.http.headers[AUTHORIZATION], "Bearer vector-key");
    assert_eq!(asked(&reader), ["MISTRAL_API_KEY"]);
}

// get_secret_str reads a boolean as unset on the embedding arm, where the chat arm refuses it
#[tokio::test]
async fn live_mistral_embedding_reads_a_boolean_key_as_unset() {
    let map = BTreeMap::from([("MISTRAL_API_KEY".to_owned(), "true".to_owned())]);
    let runtime = unmanaged(map);
    let call = entry(MISTRAL, None, &runtime);
    let resolved = target::resolve_live(
        &call,
        target::Arm::Mistral,
        Purpose::Embedding,
        &runtime.secrets,
    )
    .await
    .unwrap();
    assert!(resolved.api_key.is_none());
    assert!(resolved.api_base.is_none());
    let unset = environment_secrets(BTreeMap::new());
    let chat_arm = target::resolve_live(&call, target::Arm::Mistral, Purpose::Chat, &unset)
        .await
        .unwrap();
    assert_eq!(
        chat_arm.api_base.as_deref(),
        Some("https://api.mistral.ai/v1")
    );
}
