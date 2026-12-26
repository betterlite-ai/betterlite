#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::{AdTokenRead, AssistantCredentials, AssistantReads, AzureOrder};
use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use crate::api::resource_sdk_settings::live_chains::fixtures::{managed, reads, recording, tiers};
use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};

const VERSION_FIRST: AssistantReads = AssistantReads {
    order: AzureOrder::VersionThenKey,
    ad_token: AdTokenRead::Skip,
};

// a manager with no hosted_keys list, which get_secret asks for every name
fn every_name(reader: &Arc<RecordingReader>) -> LiveSecrets {
    live_with_reader(
        Arc::clone(reader),
        None,
        Arc::new(AsyncMutex::new(BTreeMap::new())),
    )
}

async fn credentials(
    settings: &ResourceSdkSettings,
    request: &ResourceSdkRequestOptions,
    secrets: &LiveSecrets,
    asked: AssistantReads,
) -> Result<AssistantCredentials, LiveChainError> {
    settings
        .azure_assistant_credentials(request, secrets, asked)
        .await
}

#[rstest]
#[case::version_then_key(
    AzureOrder::VersionThenKey,
    ["AZURE_API_BASE", "AZURE_API_VERSION", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY"]
)]
#[case::key_then_version(
    AzureOrder::KeyThenVersion,
    ["AZURE_API_BASE", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY", "AZURE_API_VERSION"]
)]
#[tokio::test]
async fn assistant_reads_walk_the_names_in_the_function_order(
    #[case] order: AzureOrder,
    #[case] expected: [&str; 4],
) {
    let reader = recording(&[]);
    let secrets = every_name(&reader);
    let asked = AssistantReads {
        order,
        ad_token: AdTokenRead::Skip,
    };
    let found = credentials(
        &ResourceSdkSettings::default(),
        &ResourceSdkRequestOptions::default(),
        &secrets,
        asked,
    )
    .await
    .unwrap();
    assert!(found.api_base.is_none());
    assert!(found.api_version.is_none());
    assert!(found.api_key.is_none());
    assert_eq!(reads(&reader), expected);
}

#[tokio::test]
async fn assistant_reads_an_answered_openai_key_leaves_the_api_key_unread() {
    let reader = recording(&[("AZURE_OPENAI_API_KEY", "vault-openai-key")]);
    let secrets = every_name(&reader);
    let found = credentials(
        &ResourceSdkSettings::default(),
        &ResourceSdkRequestOptions::default(),
        &secrets,
        VERSION_FIRST,
    )
    .await
    .unwrap();
    assert_eq!(
        found.api_key.as_ref().map(SecretString::expose_secret),
        Some("vault-openai-key")
    );
    assert_eq!(
        reads(&reader),
        [
            "AZURE_API_BASE",
            "AZURE_API_VERSION",
            "AZURE_OPENAI_API_KEY"
        ]
    );
}

#[rstest]
#[case::call_base(Some("https://call.test"), None, None, &["AZURE_API_VERSION", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY"])]
#[case::settings_key(None, Some("settings-key"), None, &["AZURE_API_BASE", "AZURE_API_VERSION"])]
#[case::azure_key(None, None, Some("azure-key"), &["AZURE_API_BASE", "AZURE_API_VERSION"])]
#[tokio::test]
async fn assistant_reads_a_set_tier_leaves_its_names_unread(
    #[case] call_base: Option<&str>,
    #[case] api_key: Option<&str>,
    #[case] azure_key: Option<&str>,
    #[case] expected: &[&str],
) {
    let reader = recording(&[]);
    let secrets = every_name(&reader);
    let (settings, mut request) = tiers(None, None, api_key, azure_key, None);
    request.api_base = call_base.map(str::to_owned);
    credentials(&settings, &request, &secrets, VERSION_FIRST)
        .await
        .unwrap();
    assert_eq!(reads(&reader), expected);
}

#[rstest]
#[case::from_environment(
    AdTokenRead::FromEnvironment,
    Some("vault-token"),
    &["AZURE_API_BASE", "AZURE_API_VERSION", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY", "AZURE_AD_TOKEN"]
)]
#[case::skip(
    AdTokenRead::Skip,
    None,
    &["AZURE_API_BASE", "AZURE_API_VERSION", "AZURE_OPENAI_API_KEY", "AZURE_API_KEY"]
)]
#[tokio::test]
async fn assistant_reads_the_ad_token_after_the_key_only_when_asked(
    #[case] ad_token: AdTokenRead,
    #[case] expected: Option<&str>,
    #[case] names: &[&str],
) {
    let reader = recording(&[("AZURE_AD_TOKEN", "vault-token")]);
    let secrets = every_name(&reader);
    let asked = AssistantReads {
        order: AzureOrder::VersionThenKey,
        ad_token,
    };
    let found = credentials(
        &ResourceSdkSettings::default(),
        &ResourceSdkRequestOptions::default(),
        &secrets,
        asked,
    )
    .await
    .unwrap();
    assert_eq!(
        found.env_ad_token.as_ref().map(SecretString::expose_secret),
        expected
    );
    assert_eq!(reads(&reader), names);
}

#[tokio::test]
async fn assistant_reads_a_boolean_key_is_an_error_naming_it() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(
        &reader,
        &["AZURE_API_KEY"],
        &[("AZURE_OPENAI_API_KEY", "true")],
    );
    let failed = credentials(
        &ResourceSdkSettings::default(),
        &ResourceSdkRequestOptions::default(),
        &secrets,
        VERSION_FIRST,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        failed,
        LiveChainError::NotText {
            name: "AZURE_OPENAI_API_KEY"
        }
    ));
    assert!(failed.to_string().contains("AZURE_OPENAI_API_KEY"));
    assert_eq!(reads(&reader), Vec::<String>::new());
}

#[tokio::test]
async fn assistant_reads_an_empty_key_moves_on_to_the_api_key() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(&reader, &["AZURE_API_KEY"], &[("AZURE_OPENAI_API_KEY", "")]);
    let found = credentials(
        &ResourceSdkSettings::default(),
        &ResourceSdkRequestOptions::default(),
        &secrets,
        VERSION_FIRST,
    )
    .await
    .unwrap();
    assert_eq!(
        found.api_key.as_ref().map(SecretString::expose_secret),
        Some("vault-key")
    );
    assert_eq!(reads(&reader), ["AZURE_API_KEY"]);
}

#[tokio::test]
async fn assistant_reads_the_str_chain_still_reads_a_boolean_as_unset() {
    let reader = recording(&[("AZURE_API_KEY", "vault-key")]);
    let secrets = managed(
        &reader,
        &["AZURE_API_KEY"],
        &[("AZURE_OPENAI_API_KEY", "true")],
    );
    let found = ResourceSdkSettings::default()
        .azure_credentials(&ResourceSdkRequestOptions::default(), &secrets)
        .await
        .unwrap();
    assert_eq!(
        found.api_key.as_ref().map(SecretString::expose_secret),
        Some("vault-key")
    );
}
