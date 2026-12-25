#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use secrecy::SecretString;

use super::{
    Recorded, Scripted, azure_target, base_call, ran_with, secret, settings, vertex_target,
};
use crate::api::fine_tuning_create::service::FineTuningCreate;
use crate::api::fine_tuning_create::{AzureCreateCall, CreateFineTuningJobCall};
use crate::api::resource_sdk_settings::ResourceSdkSettings;
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    answer, environment_only, managed, reads, recording, unhosted,
};

fn names(asked: &[&str]) -> Vec<String> {
    asked.iter().map(|name| (*name).to_owned()).collect()
}

async fn azure_create(
    tiers: ResourceSdkSettings,
    secrets: LiveSecrets,
    call: &CreateFineTuningJobCall,
) -> AzureCreateCall {
    let (outcome, calls) = ran_with(tiers, secrets, call).await;
    outcome.expect("the provider answered");
    azure_target(calls)
}

// one service kept across creates, so a later create reads what changed after it was built
fn kept(secrets: LiveSecrets) -> (FineTuningCreate<Scripted>, Arc<Mutex<Vec<Recorded>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let service = FineTuningCreate {
        dispatch: Scripted {
            calls: Arc::clone(&calls),
            failure: None,
        },
        settings: settings(),
        secrets,
    };
    (service, calls)
}

async fn next_azure(
    service: &FineTuningCreate<Scripted>,
    calls: &Mutex<Vec<Recorded>>,
) -> AzureCreateCall {
    service
        .create(&base_call("azure"))
        .await
        .expect("the provider answered");
    let recorded = calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .pop()
        .expect("one dispatch");
    azure_target(vec![recorded.target])
}

#[tokio::test]
async fn live_a_hosted_key_comes_from_the_manager_and_the_rest_from_the_map() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let map = [
        ("AZURE_API_BASE", "https://map.example"),
        ("AZURE_API_VERSION", "2024-02-01"),
    ];
    let secrets = managed(&reader, &["AZURE_API_KEY"], &map);
    let target = azure_create(settings(), secrets, &base_call("azure")).await;
    assert_eq!(target.api_base.as_deref(), Some("https://map.example"));
    assert_eq!(target.api_version.as_deref(), Some("2024-02-01"));
    assert_eq!(target.api_key.as_ref().map(secret), Some("vault-key"));
    assert_eq!(reads(&reader), names(&["AZURE_API_KEY"]));
}

#[tokio::test]
async fn live_unset_azure_names_are_asked_in_litellm_order() {
    let reader = recording(&[]);
    let target = azure_create(settings(), unhosted(&reader, &[]), &base_call("azure")).await;
    assert!(target.api_key.is_none());
    assert_eq!(
        reads(&reader),
        names(&[
            "AZURE_API_BASE",
            "AZURE_API_VERSION",
            "AZURE_OPENAI_API_KEY",
            "AZURE_API_KEY"
        ])
    );
}

#[tokio::test]
async fn live_an_answered_openai_key_leaves_the_api_key_unasked() {
    let reader = recording(&[("AZURE_OPENAI_API_KEY", "vault-openai-key")]);
    let target = azure_create(settings(), unhosted(&reader, &[]), &base_call("azure")).await;
    assert_eq!(
        target.api_key.as_ref().map(secret),
        Some("vault-openai-key")
    );
    assert_eq!(
        reads(&reader),
        names(&[
            "AZURE_API_BASE",
            "AZURE_API_VERSION",
            "AZURE_OPENAI_API_KEY"
        ])
    );
}

#[rstest]
#[case::call_key(Some("call-key"), None, None, Some("call-key"), &["AZURE_API_BASE", "AZURE_API_VERSION"])]
#[case::settings_key(None, Some("settings-key"), None, Some("settings-key"), &["AZURE_API_BASE", "AZURE_API_VERSION"])]
#[case::azure_key(None, None, Some("azure-key"), Some("azure-key"), &["AZURE_API_BASE", "AZURE_API_VERSION"])]
#[case::empty_call_key(Some(""), None, None, None, &["AZURE_API_BASE", "AZURE_API_VERSION", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY"])]
#[tokio::test]
async fn live_a_key_tier_asks_for_no_key_name(
    #[case] call_key: Option<&str>,
    #[case] api_key: Option<&str>,
    #[case] azure_key: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] asked: &[&str],
) {
    let reader = recording(&[]);
    let mut tiers = settings();
    tiers.api_key = api_key.map(SecretString::from);
    tiers.azure_key = azure_key.map(SecretString::from);
    let mut call = base_call("azure");
    call.params.api_key = call_key.map(SecretString::from);
    let target = azure_create(tiers, unhosted(&reader, &[]), &call).await;
    assert_eq!(target.api_key.as_ref().map(secret), expected);
    assert_eq!(reads(&reader), names(asked));
}

#[tokio::test]
async fn live_a_changed_answer_reaches_the_second_create() {
    let reader = recording(&[("AZURE_API_KEY", "first-key")]);
    let (service, calls) = kept(managed(&reader, &["AZURE_API_KEY"], &[]));
    let first = next_azure(&service, &calls).await;
    assert_eq!(first.api_key.as_ref().map(secret), Some("first-key"));
    answer(&reader, "AZURE_API_KEY", "rotated-key");
    let second = next_azure(&service, &calls).await;
    assert_eq!(second.api_key.as_ref().map(secret), Some("rotated-key"));
}

#[tokio::test]
async fn live_a_map_write_after_the_build_reaches_the_next_create() {
    let secrets = environment_only(&[]);
    let environment = Arc::clone(&secrets.environment);
    let (service, calls) = kept(secrets);
    environment.lock().await.insert(
        "AZURE_API_BASE".to_owned(),
        "https://written.example".to_owned(),
    );
    let target = next_azure(&service, &calls).await;
    assert_eq!(target.api_base.as_deref(), Some("https://written.example"));
}

#[tokio::test]
async fn live_vertex_takes_the_hosted_names_from_the_manager_and_the_location_from_the_map() {
    let reader = recording(&[
        ("VERTEXAI_PROJECT", "vault-project"),
        ("VERTEXAI_CREDENTIALS", "vault-credentials"),
    ]);
    let hosted = ["VERTEXAI_PROJECT", "VERTEXAI_CREDENTIALS"];
    let secrets = managed(&reader, &hosted, &[("VERTEXAI_LOCATION", "map-location")]);
    let (outcome, calls) = ran_with(settings(), secrets, &base_call("vertex_ai")).await;
    outcome.expect("the provider answered");
    let target = vertex_target(calls);
    assert_eq!(target.vertex_project.as_deref(), Some("vault-project"));
    assert_eq!(target.vertex_location.as_deref(), Some("map-location"));
    assert_eq!(
        target.vertex_credentials.as_ref().map(secret),
        Some("vault-credentials")
    );
    assert_eq!(reads(&reader), names(&hosted));
}

#[tokio::test]
async fn live_vertex_asks_project_location_then_credentials() {
    let reader = recording(&[]);
    let secrets = unhosted(&reader, &[]);
    let (outcome, _calls) = ran_with(settings(), secrets, &base_call("vertex_ai")).await;
    outcome.expect("the provider answered");
    assert_eq!(
        reads(&reader),
        names(&[
            "VERTEXAI_PROJECT",
            "VERTEXAI_LOCATION",
            "VERTEXAI_CREDENTIALS"
        ])
    );
}

#[tokio::test]
async fn live_vertex_call_and_settings_values_ask_for_nothing() {
    let reader = recording(&[]);
    let mut tiers = settings();
    tiers.vertex_project = Some("settings-project".to_owned());
    let mut call = base_call("vertex_ai");
    call.params.vertex_location = Some("call-location".to_owned());
    call.params.vertex_credentials = Some(SecretString::from("call-credentials"));
    let (outcome, calls) = ran_with(tiers, unhosted(&reader, &[]), &call).await;
    outcome.expect("the provider answered");
    let target = vertex_target(calls);
    assert_eq!(target.vertex_project.as_deref(), Some("settings-project"));
    assert_eq!(target.vertex_location.as_deref(), Some("call-location"));
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::openai("openai", 1)]
#[case::unsupported("anthropic", 0)]
#[tokio::test]
async fn live_openai_and_unsupported_creates_ask_for_nothing(
    #[case] provider: &str,
    #[case] dispatched: usize,
) {
    let reader = recording(&[]);
    let secrets = unhosted(&reader, &[]);
    let (_outcome, calls) = ran_with(settings(), secrets, &base_call(provider)).await;
    assert_eq!(calls.len(), dispatched);
    assert!(reads(&reader).is_empty());
}
