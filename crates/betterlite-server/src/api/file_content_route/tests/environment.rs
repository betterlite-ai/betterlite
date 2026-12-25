use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use secrecy::ExposeSecret;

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
            .map(ExposeSecret::expose_secret),
        key
    );
    assert_eq!(settings.openai_base_url.as_deref(), base);
}

#[test]
fn yaml_environment_overrides_only_the_openai_names() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([(
            String::from("AZURE_API_KEY"),
            String::from("process-azure-key"),
        )]),
    }
    .load(
        "litellm_settings: {api_base: global-base, api_key: global-key}\nenvironment_variables:\n  OPENAI_API_KEY: openai-key\n  OPENAI_BASE_URL: base-url\n  OPENAI_API_BASE: api-base\n  OPENAI_ORGANIZATION: org\n  AZURE_API_KEY: yaml-azure-key\n  AZURE_API_BASE: azure-base\n",
    )
    .unwrap();
    let settings = resource_settings(&config);
    let secrets = [settings.openai_api_key, settings.api_key]
        .map(|value| value.unwrap().expose_secret().to_owned());
    assert_eq!(secrets, ["openai-key", "global-key"]);
    let strings = [
        settings.openai_base_url,
        settings.openai_api_base,
        settings.openai_organization,
        settings.api_base,
    ]
    .map(Option::unwrap);
    assert_eq!(strings, ["base-url", "api-base", "org", "global-base"]);
    // the call reads the moved names through Shared.live_secrets, so the section keeps the startup values
    assert_eq!(
        settings
            .azure_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("process-azure-key")
    );
    assert_eq!(settings.azure_api_base, None);
}
