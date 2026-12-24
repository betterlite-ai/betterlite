#![cfg(test)]

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::sections::compatible_providers_m_z::Settings;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;

fn settings(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load(source)
        .unwrap()
        .sections
        .compatible_providers_m_z
}

#[test]
fn rejects_unknown_siblings_of_provider_and_shared_settings() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let result = loader.load(
        "litellm_settings:\n  maritalk_key: fixture\n  api_base: https://example.test\n  maritalk_typo: true\n",
    );
    assert!(matches!(
        result,
        Err(ConfigError::Unsupported { paths }) if paths == ["litellm_settings.maritalk_typo"]
    ));
}

#[rstest]
#[case::maritalk("maritalk_key", 0)]
#[case::ovhcloud("ovhcloud_key", 1)]
#[case::shared("api_key", 2)]
#[case::openai("openai_key", 3)]
fn loads_secret_globals(#[case] name: &str, #[case] field: usize) {
    let absent = settings("", &[]);
    assert!(key(&absent, field).is_none());
    let loaded = settings(
        &format!("litellm_settings:\n  {name}: os.environ/CREDENTIAL\n"),
        &[("CREDENTIAL", "private-fixture")],
    );
    assert_eq!(key(&loaded, field), Some("private-fixture"));
    assert!(!format!("{loaded:?}").contains("private-fixture"));
    let empty = settings(&format!("litellm_settings:\n  {name}: ''\n"), &[]);
    assert_eq!(key(&empty, field), Some(""));
    let null = settings(&format!("litellm_settings:\n  {name}: null\n"), &[]);
    assert!(key(&null, field).is_none());
}

fn key(settings: &Settings, field: usize) -> Option<&str> {
    let values = [
        settings.maritalk_key.as_ref(),
        settings.ovhcloud_key.as_ref(),
        settings.common.api_key.as_ref(),
        settings.common.openai_key.as_ref(),
    ];
    values
        .get(field)
        .copied()
        .flatten()
        .map(SecretString::expose_secret)
}

#[rstest]
#[case::maritalk_key("MARITALK_API_KEY")]
#[case::maritalk_base("MARITALK_API_BASE")]
#[case::nadir_base("NADIR_API_BASE")]
#[case::ovhcloud_key("OVHCLOUD_API_KEY")]
#[case::ovhcloud_base("OVHCLOUD_API_BASE")]
#[case::scaleway_key("SCW_SECRET_KEY")]
#[case::nebius_key("NEBIUS_API_KEY")]
#[case::nebius_base("NEBIUS_API_BASE")]
#[case::wandb_key("WANDB_API_KEY")]
#[case::wandb_base("WANDB_API_BASE")]
#[case::sambanova_key("SAMBANOVA_API_KEY")]
#[case::sambanova_base("SAMBANOVA_API_BASE")]
#[case::sail_key("SAIL_API_KEY")]
#[case::sail_base("SAIL_API_BASE")]
#[case::llama_key("LLAMA_API_KEY")]
#[case::llama_base("LLAMA_API_BASE")]
#[case::moonshot_key("MOONSHOT_API_KEY")]
#[case::moonshot_base("MOONSHOT_API_BASE")]
#[case::morph_key("MORPH_API_KEY")]
#[case::morph_base("MORPH_API_BASE")]
#[case::novita_key("NOVITA_API_KEY")]
#[case::novita_base("NOVITA_API_BASE")]
#[case::nscale_key("NSCALE_API_KEY")]
#[case::nscale_base("NSCALE_API_BASE")]
#[case::v0_key("V0_API_KEY")]
#[case::v0_base("V0_API_BASE")]
#[case::zai_key("ZAI_API_KEY")]
#[case::zai_base("ZAI_API_BASE")]
fn loads_dispatch_environment(#[case] name: &str) {
    let populated = settings("", &[(name, "configured-value")]);
    assert_eq!(
        populated
            .environment
            .get(name)
            .map(SecretString::expose_secret),
        Some("configured-value")
    );
    assert!(!settings("", &[(name, "")]).environment.contains_key(name));
    assert!(!settings("", &[]).environment.contains_key(name));
}

#[test]
fn loads_shared_base_headers_and_sail_drop_params() {
    let loaded = settings(
        "litellm_settings:\n  api_base: os.environ/BASE\n  headers:\n    x-tenant: os.environ/TENANT\n  drop_params: true\n",
        &[("BASE", "https://configured.test"), ("TENANT", "tenant")],
    );
    assert_eq!(
        loaded.common.api_base.as_deref(),
        Some("https://configured.test")
    );
    assert_eq!(
        loaded
            .headers
            .as_ref()
            .unwrap()
            .get("x-tenant")
            .map(String::as_str),
        Some("tenant")
    );
    assert!(loaded.drop_params);
    let absent = settings("", &[]);
    assert!(absent.common.api_base.is_none());
    assert!(absent.headers.is_none());
    assert!(!absent.drop_params);
    let empty = settings(
        "litellm_settings:\n  api_base: ''\n  headers: {}\n  drop_params: false\n",
        &[],
    );
    assert_eq!(empty.common.api_base.as_deref(), Some(""));
    assert!(empty.headers.unwrap().is_empty());
    assert!(!empty.drop_params);
}

#[rstest]
#[case::maritalk("maritalk_key")]
#[case::ovhcloud("ovhcloud_key")]
#[case::base("api_base")]
#[case::shared_key("api_key")]
fn rejects_missing_global_references(#[case] field: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let error = loader
        .load(&format!(
            "litellm_settings:\n  {field}: os.environ/MISSING\n"
        ))
        .unwrap_err();
    assert!(error.to_string().contains(field));
    assert!(error.to_string().contains("MISSING"));
}

#[test]
fn rejects_missing_header_references() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let error = loader
        .load("litellm_settings:\n  headers:\n    x-tenant: os.environ/MISSING\n")
        .unwrap_err();
    assert!(error.to_string().contains("headers"));
    assert!(error.to_string().contains("MISSING"));
}

#[rstest]
#[case::polling(
    "responses:\n    background_mode:\n      polling_via_cache: all\n      unsupported: true",
    "litellm_settings.responses.?.background_mode.?.unsupported"
)]
#[case::catalog(
    "anthropic_capability_catalog_unrelated_key: 1",
    "litellm_settings.anthropic_capability_catalog_unrelated_key"
)]
fn shared_settings_keep_other_sections_unknown_paths(#[case] sibling: &str, #[case] path: &str) {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let source =
        format!("model_list: []\nlitellm_settings:\n  ovhcloud_key: test-key\n  {sibling}\n");
    assert!(
        matches!(loader.load(&source), Err(ConfigError::Unsupported { paths }) if paths == [path])
    );
}
