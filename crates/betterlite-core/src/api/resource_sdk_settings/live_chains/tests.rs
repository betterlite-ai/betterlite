#![cfg(test)]

use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::VertexTarget;
use super::fixtures::{answer, managed, reads, recording};
use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};

const HOSTED: [&str; 2] = ["AZURE_API_KEY", "VERTEXAI_PROJECT"];

fn live(fake: &Arc<RecordingReader>, pairs: &[(&str, &str)]) -> LiveSecrets {
    managed(fake, &HOSTED, pairs)
}

async fn azure_key(settings: &ResourceSdkSettings, secrets: &LiveSecrets) -> Option<String> {
    let found = settings
        .azure_credentials(&ResourceSdkRequestOptions::default(), secrets)
        .await
        .unwrap();
    found
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned())
}

#[rstest]
#[case::no_tier(None, None, None, "vault-key", &["AZURE_API_KEY"])]
#[case::call_key(Some("call-key"), None, None, "call-key", &[])]
#[case::settings_key(None, Some("settings-key"), None, "settings-key", &[])]
#[case::azure_key(None, None, Some("azure-key"), "azure-key", &[])]
#[case::empty_call_key(Some(""), Some("settings-key"), None, "settings-key", &[])]
#[case::empty_tiers(Some(""), Some(""), Some(""), "vault-key", &["AZURE_API_KEY"])]
#[tokio::test]
async fn live_chain_azure_key_reads_the_manager_only_after_every_tier(
    #[case] call: Option<&str>,
    #[case] api_key: Option<&str>,
    #[case] settings_azure_key: Option<&str>,
    #[case] expected: &str,
    #[case] manager_reads: &[&str],
) {
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = live(&fake, &[]);
    let mut settings = ResourceSdkSettings::default();
    settings.api_key = api_key.map(SecretString::from);
    settings.azure_key = settings_azure_key.map(SecretString::from);
    let mut request = ResourceSdkRequestOptions::default();
    request.api_key = call.map(SecretString::from);
    let found = settings
        .azure_credentials(&request, &secrets)
        .await
        .unwrap();
    assert_eq!(
        found.api_key.as_ref().map(SecretString::expose_secret),
        Some(expected)
    );
    let expected_reads: Vec<String> = manager_reads
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    assert_eq!(reads(&fake), expected_reads);
}

#[tokio::test]
async fn live_chain_a_name_outside_hosted_keys_reads_the_map() {
    let fake = recording(&[
        ("AZURE_API_BASE", "https://vault.example"),
        ("AZURE_API_KEY", "vault-key"),
    ]);
    let secrets = live(&fake, &[("AZURE_API_BASE", "https://map.example")]);
    let found = ResourceSdkSettings::default()
        .azure_credentials(&ResourceSdkRequestOptions::default(), &secrets)
        .await
        .unwrap();
    assert_eq!(found.api_base.as_deref(), Some("https://map.example"));
    assert_eq!(reads(&fake), vec!["AZURE_API_KEY".to_owned()]);
}

#[tokio::test]
async fn live_chain_a_clone_reads_a_value_written_after_it() {
    let fake = recording(&[]);
    let secrets = live(&fake, &[]);
    let copy = secrets.clone();
    secrets
        .environment
        .lock()
        .await
        .insert("AZURE_API_VERSION".to_owned(), "2024-02-01".to_owned());
    let found = ResourceSdkSettings::default()
        .azure_credentials(&ResourceSdkRequestOptions::default(), &copy)
        .await
        .unwrap();
    assert_eq!(found.api_version.as_deref(), Some("2024-02-01"));
}

#[tokio::test]
async fn live_chain_a_changed_manager_answer_reaches_the_next_call() {
    let fake = recording(&[("AZURE_API_KEY", "first-key")]);
    let secrets = live(&fake, &[]);
    let settings = ResourceSdkSettings::default();
    assert_eq!(
        azure_key(&settings, &secrets).await.as_deref(),
        Some("first-key")
    );
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    assert_eq!(
        azure_key(&settings, &secrets).await.as_deref(),
        Some("rotated-key")
    );
}

#[tokio::test]
async fn live_chain_vertex_target_reads_the_project_from_the_manager() {
    let fake = recording(&[("VERTEXAI_PROJECT", "vault-project")]);
    let secrets = live(&fake, &[("VERTEXAI_LOCATION", "map-location")]);
    let mut settings = ResourceSdkSettings::default();
    settings.vertex_location = Some("settings-location".to_owned());
    let target = settings
        .vertex_target(&ResourceSdkRequestOptions::default(), &secrets)
        .await
        .unwrap();
    assert_eq!(
        target,
        VertexTarget {
            project: Some("vault-project".to_owned()),
            location: Some("settings-location".to_owned()),
        }
    );
    assert_eq!(reads(&fake), vec!["VERTEXAI_PROJECT".to_owned()]);
}

#[rstest]
#[case::call_text(Some("call-credentials"), "call-credentials")]
#[case::map_text(None, "map-credentials")]
#[case::empty_call_text(Some(""), "map-credentials")]
#[tokio::test]
async fn live_chain_vertex_credentials_fall_back_to_the_name(
    #[case] call: Option<&str>,
    #[case] expected: &str,
) {
    let fake = recording(&[]);
    let secrets = live(&fake, &[("VERTEXAI_CREDENTIALS", "map-credentials")]);
    let mut request = ResourceSdkRequestOptions::default();
    request.vertex_credentials = call.map(SecretString::from);
    let found = ResourceSdkSettings::vertex_credential_text(&request, &secrets)
        .await
        .unwrap();
    assert_eq!(
        found.as_ref().map(SecretString::expose_secret),
        Some(expected)
    );
}
