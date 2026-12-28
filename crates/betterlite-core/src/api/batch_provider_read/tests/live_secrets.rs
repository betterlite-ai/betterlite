use betterlite_prompts::arguments::json::Json;

use super::{Recorded, answered_with, base_settings, input};
use crate::api::batch_provider_read::call::VertexReadCredentials;
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const HOSTED: [&str; 7] = [
    "AZURE_API_KEY",
    "VERTEXAI_PROJECT",
    "VERTEXAI_CREDENTIALS",
    "ANTHROPIC_API_BASE",
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
];

fn azure_key(calls: &[Recorded]) -> Option<String> {
    let Some(Recorded::Azure { api_key, .. }) = calls.first() else {
        panic!("expected an Azure call");
    };
    api_key.clone()
}

#[tokio::test]
async fn live_azure_key_comes_from_the_manager_on_every_call() {
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(&fake, &HOSTED, &[("AZURE_API_VERSION", "2024-02-01")]);
    let (_, first) = answered_with(base_settings(), &input("azure"), secrets.clone()).await;
    assert_eq!(azure_key(&first).as_deref(), Some("vault-key"));
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    let (_, second) = answered_with(base_settings(), &input("azure"), secrets).await;
    assert_eq!(azure_key(&second).as_deref(), Some("rotated-key"));
}

#[tokio::test]
async fn live_vertex_project_comes_from_the_manager_and_an_object_skips_the_credentials_name() {
    let fake = recording(&[
        ("VERTEXAI_PROJECT", "vault-project"),
        ("VERTEXAI_CREDENTIALS", "vault-credentials"),
    ]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let account: Json =
        serde_json::from_str(r#"{"type": "service_account"}"#).expect("a JSON object");
    let mut call = input("vertex_ai");
    call.optional_params.vertex_credentials = Some(account);
    let (_, calls) = answered_with(base_settings(), &call, secrets).await;
    let Some(Recorded::VertexAi {
        vertex_project,
        vertex_credentials,
        ..
    }) = calls.first()
    else {
        panic!("expected a Vertex call");
    };
    assert_eq!(vertex_project.as_deref(), Some("vault-project"));
    assert!(matches!(
        vertex_credentials,
        Some(VertexReadCredentials::ServiceAccount(_))
    ));
    assert_eq!(reads(&fake), vec!["VERTEXAI_PROJECT".to_owned()]);
}

#[tokio::test]
async fn live_anthropic_reads_its_base_before_the_base_url_and_its_key_from_the_manager() {
    let fake = recording(&[
        ("ANTHROPIC_API_BASE", "https://api-base.example"),
        ("ANTHROPIC_BASE_URL", "https://base-url.example"),
        ("ANTHROPIC_API_KEY", "vault-anthropic-key"),
    ]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let (_, calls) = answered_with(base_settings(), &input("anthropic"), secrets).await;
    let Some(Recorded::Anthropic {
        api_base, api_key, ..
    }) = calls.first()
    else {
        panic!("expected an Anthropic call");
    };
    assert_eq!(api_base.as_deref(), Some("https://api-base.example"));
    assert_eq!(api_key.as_deref(), Some("vault-anthropic-key"));
    assert_eq!(
        reads(&fake),
        vec![
            "ANTHROPIC_API_BASE".to_owned(),
            "ANTHROPIC_API_KEY".to_owned()
        ]
    );
}

#[tokio::test]
async fn live_openai_target_asks_the_manager_for_nothing() {
    let fake = recording(&[("OPENAI_API_KEY", "vault-openai-key")]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let (_, calls) = answered_with(base_settings(), &input("openai"), secrets).await;
    assert!(matches!(calls.first(), Some(Recorded::OpenAi { .. })));
    assert!(reads(&fake).is_empty());
}
