use std::collections::BTreeMap;

use betterlite_config::sections::batch_provider_create::Settings;
use secrecy::{ExposeSecret as _, SecretString};

use super::{input, run_with};
use crate::api::batch_provider_create::{
    BatchProvider, BatchProviderCreateCall, VertexCredentials,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};

const HOSTED: [&str; 4] = [
    "AZURE_API_KEY",
    "VERTEXAI_PROJECT",
    "VERTEXAI_CREDENTIALS",
    "OPENAI_API_KEY",
];

fn azure_key(call: &BatchProviderCreateCall) -> Option<String> {
    let BatchProviderCreateCall::Azure(azure) = call else {
        panic!("azure owns its own branch");
    };
    azure
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned())
}

#[test]
fn live_azure_key_comes_from_the_manager_on_every_call() {
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(
        &fake,
        &HOSTED,
        &[("AZURE_API_BASE", "https://azure.example")],
    );
    let request = input(BatchProvider::Azure);
    let (first, _calls) = run_with(&request, &Settings::default(), secrets.clone());
    let first_call = first.expect("the batch is created").call;
    assert_eq!(azure_key(&first_call).as_deref(), Some("vault-key"));
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    let (second, _calls) = run_with(&request, &Settings::default(), secrets);
    let second_call = second.expect("the batch is created").call;
    assert_eq!(azure_key(&second_call).as_deref(), Some("rotated-key"));
}

#[test]
fn live_vertex_project_comes_from_the_manager_and_fields_skip_the_credentials_name() {
    let fake = recording(&[
        ("VERTEXAI_PROJECT", "vault-project"),
        ("VERTEXAI_CREDENTIALS", "vault-credentials"),
    ]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let mut request = input(BatchProvider::VertexAi);
    request.optional_params.vertex_credentials =
        Some(VertexCredentials::Fields(BTreeMap::from([(
            "client_email".to_owned(),
            SecretString::from("svc@example.com"),
        )])));
    let (outcome, _calls) = run_with(&request, &Settings::default(), secrets);
    let BatchProviderCreateCall::VertexAi(call) = outcome.expect("the batch is created").call
    else {
        panic!("vertex owns its own branch");
    };
    assert_eq!(call.vertex_project.as_deref(), Some("vault-project"));
    assert!(matches!(
        call.vertex_credentials,
        Some(VertexCredentials::Fields(_))
    ));
    assert_eq!(reads(&fake), vec!["VERTEXAI_PROJECT".to_owned()]);
}

#[test]
fn live_openai_target_asks_the_manager_for_nothing() {
    let fake = recording(&[("OPENAI_API_KEY", "vault-openai-key")]);
    let secrets = managed(&fake, &HOSTED, &[]);
    let (outcome, _calls) = run_with(&input(BatchProvider::Openai), &Settings::default(), secrets);
    assert!(matches!(
        outcome.expect("the batch is created").call,
        BatchProviderCreateCall::OpenAiCompatible(_)
    ));
    assert!(reads(&fake).is_empty());
}
