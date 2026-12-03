use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use secrecy::ExposeSecret as _;

use super::super::open::environment::resource_settings;

#[rstest::rstest]
#[case::configured(
    "environment_variables: {OPENAI_API_KEY: yaml-key, OPENAI_BASE_URL: yaml-base}",
    Some("yaml-key"),
    Some("yaml-base")
)]
#[case::absent("{}", Some("process-key"), Some("process-base"))]
#[case::null(
    "environment_variables: {OPENAI_API_KEY: null, OPENAI_BASE_URL: null}",
    None,
    None
)]
#[case::empty(
    "environment_variables: {OPENAI_API_KEY: '', OPENAI_BASE_URL: ''}",
    Some(""),
    Some("")
)]
#[test]
fn yaml_environment_overrides_startup(
    #[case] yaml: &str,
    #[case] key: Option<&str>,
    #[case] base: Option<&str>,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            (String::from("OPENAI_API_KEY"), String::from("process-key")),
            (
                String::from("OPENAI_BASE_URL"),
                String::from("process-base"),
            ),
        ]),
    }
    .load(yaml)
    .unwrap();
    let settings = resource_settings(&config);
    assert_eq!(
        settings
            .openai_api_key
            .as_ref()
            .map(|secret| secret.expose_secret()),
        key
    );
    assert_eq!(settings.openai_base_url.as_deref(), base);
}

#[test]
fn yaml_resource_environment_keeps_all_fields() {
    let config = ConfigLoader { lookup: BTreeMap::new() }.load(
        "litellm_settings: {api_base: global-base, api_key: global-key}\nenvironment_variables:\n  AZURE_AD_TOKEN: ad-token\n  OPENAI_API_KEY: openai-key\n  AZURE_OPENAI_API_KEY: azure-openai-key\n  AZURE_API_KEY: azure-key\n  VERTEXAI_CREDENTIALS: vertex-credentials\n  OPENAI_BASE_URL: base-url\n  OPENAI_API_BASE: api-base\n  OPENAI_ORGANIZATION: org\n  AZURE_API_BASE: azure-base\n  AZURE_API_VERSION: version\n  VERTEXAI_PROJECT: project\n  VERTEXAI_LOCATION: location\n"
    ).unwrap();
    let settings = resource_settings(&config);
    let secrets = [
        settings.azure_ad_token,
        settings.openai_api_key,
        settings.azure_openai_api_key,
        settings.azure_api_key,
        settings.vertexai_credentials,
        settings.api_key,
    ]
    .map(|value| value.unwrap().expose_secret().to_owned());
    assert_eq!(secrets, SECRET_VALUES);
    let strings = [
        settings.openai_base_url,
        settings.openai_api_base,
        settings.openai_organization,
        settings.azure_api_base,
        settings.azure_api_version,
        settings.vertexai_project,
        settings.vertexai_location,
        settings.api_base,
    ]
    .map(Option::unwrap);
    assert_eq!(strings, TEXT_VALUES);
}

const SECRET_VALUES: [&str; 6] = [
    "ad-token",
    "openai-key",
    "azure-openai-key",
    "azure-key",
    "vertex-credentials",
    "global-key",
];
const TEXT_VALUES: [&str; 8] = [
    "base-url",
    "api-base",
    "org",
    "azure-base",
    "version",
    "project",
    "location",
    "global-base",
];
