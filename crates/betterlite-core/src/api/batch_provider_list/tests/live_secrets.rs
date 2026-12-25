use betterlite_config::sections::batch_provider_list::Settings as ConfiguredSettings;
use betterlite_prompts::arguments::json::Json;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;

use super::{azure_call, input, ran, vertex_call};
use crate::api::batch_provider_list::{BatchListProvider, BatchProviderList};
use crate::api::resource_sdk_settings::ResourceSdkSettings;
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};
use crate::genai_setup::params::VertexCredentials;

const HOSTED: [&str; 4] = [
    "AZURE_API_KEY",
    "VERTEXAI_PROJECT",
    "VERTEXAI_CREDENTIALS",
    "OPENAI_API_KEY",
];

fn live_service(secrets: LiveSecrets) -> BatchProviderList {
    BatchProviderList {
        settings: ResourceSdkSettings::from(ConfiguredSettings::default()),
        secrets,
    }
}

#[test]
fn live_azure_key_comes_from_the_manager_on_every_call() {
    let fake = recording(&[("AZURE_API_KEY", "vault-key")]);
    let service = live_service(managed(&fake, &HOSTED, &[]));
    let request = input(BatchListProvider::Azure);
    let first = azure_call(ran(&service, &request).expect("prepares"));
    assert_eq!(
        first
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some("vault-key".to_owned())
    );
    answer(&fake, "AZURE_API_KEY", "rotated-key");
    let second = azure_call(ran(&service, &request).expect("prepares"));
    assert_eq!(
        second
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some("rotated-key".to_owned())
    );
}

#[test]
fn live_vertex_project_comes_from_the_manager_and_an_object_skips_the_credentials_name() {
    let fake = recording(&[
        ("VERTEXAI_PROJECT", "vault-project"),
        ("VERTEXAI_CREDENTIALS", "vault-credentials"),
    ]);
    let service = live_service(managed(&fake, &HOSTED, &[]));
    let mut request = input(BatchListProvider::VertexAi);
    request.vertex_credentials =
        Some(serde_json::from_str::<Json>(r#"{"type": "service_account"}"#).expect("an object"));
    let call = vertex_call(ran(&service, &request).expect("prepares"));
    assert_eq!(call.vertex_project.as_deref(), Some("vault-project"));
    assert!(matches!(
        call.vertex_credentials,
        Some(VertexCredentials::ServiceAccount(_))
    ));
    assert_eq!(reads(&fake), vec!["VERTEXAI_PROJECT".to_owned()]);
}

#[test]
fn live_openai_target_asks_the_manager_for_nothing() {
    let fake = recording(&[("OPENAI_API_KEY", "vault-openai-key")]);
    let service = live_service(managed(&fake, &HOSTED, &[]));
    ran(&service, &input(BatchListProvider::OpenAi)).expect("prepares");
    assert!(reads(&fake).is_empty());
}
