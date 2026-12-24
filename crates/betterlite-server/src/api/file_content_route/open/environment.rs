use std::collections::BTreeMap;

use betterlite_config::sections::resource_sdk_settings::Settings;
use betterlite_config::types::Config;
use secrecy::ExposeSecret as _;

use crate::state::ServerState;

pub(crate) fn resource_settings(config: &Config) -> Settings {
    let mut settings = config.sections.resource_sdk_settings.clone();
    // YAML environment_variables override the startup environment without mutating the process.
    for (name, target) in [
        ("AZURE_AD_TOKEN", &mut settings.azure_ad_token),
        ("OPENAI_API_KEY", &mut settings.openai_api_key),
        ("AZURE_OPENAI_API_KEY", &mut settings.azure_openai_api_key),
        ("AZURE_API_KEY", &mut settings.azure_api_key),
        ("VERTEXAI_CREDENTIALS", &mut settings.vertexai_credentials),
    ] {
        if let Some(value) = config.environment_variables.get(name) {
            target.clone_from(value);
        }
    }
    for (name, target) in [
        ("OPENAI_BASE_URL", &mut settings.openai_base_url),
        ("OPENAI_API_BASE", &mut settings.openai_api_base),
        ("OPENAI_ORGANIZATION", &mut settings.openai_organization),
        ("AZURE_API_BASE", &mut settings.azure_api_base),
        ("AZURE_API_VERSION", &mut settings.azure_api_version),
        ("VERTEXAI_PROJECT", &mut settings.vertexai_project),
        ("VERTEXAI_LOCATION", &mut settings.vertexai_location),
    ] {
        if let Some(value) = config.environment_variables.get(name) {
            *target = value.as_ref().map(|text| text.expose_secret().to_owned());
        }
    }
    settings
}

pub(crate) fn environment_variables(state: &ServerState) -> BTreeMap<String, String> {
    state
        .config
        .environment_variables
        .iter()
        .map(|(name, value)| {
            let text = value
                .as_ref()
                .map_or_else(String::new, |secret| secret.expose_secret().to_owned());
            (name.clone(), text)
        })
        .collect()
}
