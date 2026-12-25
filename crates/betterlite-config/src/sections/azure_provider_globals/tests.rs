#![cfg(test)]

use std::collections::BTreeMap;

use secrecy::ExposeSecret as _;

use crate::loader::{ConfigError, ConfigLoader};

use super::Settings;

fn load(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.azure_provider_globals)
}

fn settings(params: &str) -> String {
    format!("litellm_settings: {params}\n")
}

// the proxy sets each litellm_settings key as a litellm global, and the Azure adapter reads them before the environment
#[test]
fn azure_provider_globals_come_from_litellm_settings() {
    let loaded = load(
        &settings(
            "{api_base: 'https://settings.example', api_version: '2024-10-21', api_key: os.environ/GLOBAL_API_KEY, azure_key: settings-azure-key, headers: {x-gateway: os.environ/GATEWAY_VALUE}}",
        ),
        &[("GLOBAL_API_KEY", "settings-key"), ("GATEWAY_VALUE", "gateway-value")],
    )
    .expect("the config should load");
    assert_eq!(
        loaded.globals.api_base.as_deref(),
        Some("https://settings.example")
    );
    assert_eq!(loaded.globals.api_version.as_deref(), Some("2024-10-21"));
    let api_key = loaded
        .globals
        .api_key
        .as_ref()
        .expect("the settings carry the api key");
    assert_eq!(api_key.expose_secret(), "settings-key");
    let azure_key = loaded
        .globals
        .azure_key
        .as_ref()
        .expect("the settings carry the azure key");
    assert_eq!(azure_key.expose_secret(), "settings-azure-key");
    let headers = loaded.globals.headers.as_ref().expect("the headers map");
    assert_eq!(
        headers.get("x-gateway").map(String::as_str),
        Some("gateway-value")
    );
}

// the loaded config's Debug is what a dump or a panic prints, so the two settings keys stay out of it
#[test]
fn the_section_debug_carries_no_azure_secret() {
    let loaded = load(
        &settings(
            "{api_base: 'https://debug.example', api_key: debug-api-key, azure_key: debug-azure-key}",
        ),
        &[],
    )
    .expect("the config should load");
    let rendered = format!("{loaded:?}");
    assert!(rendered.contains("https://debug.example"), "{rendered}");
    assert!(!rendered.contains("debug-api-key"), "{rendered}");
    assert!(!rendered.contains("debug-azure-key"), "{rendered}");
}

#[test]
fn azure_provider_globals_default_to_none() {
    let loaded = load("", &[]).expect("the config should load");
    assert_eq!(loaded.globals.api_base, None);
    assert_eq!(loaded.globals.api_version, None);
    assert!(loaded.globals.api_key.is_none());
    assert!(loaded.globals.azure_key.is_none());
    assert!(loaded.globals.headers.is_none());
}

#[test]
fn a_missing_azure_environment_reference_names_the_path() {
    let error = load(&settings("{api_base: os.environ/MISSING_AZURE_BASE}"), &[])
        .expect_err("the reference cannot resolve");
    let rendered = error.to_string();
    assert!(rendered.contains("MISSING_AZURE_BASE"), "{rendered}");
    assert!(rendered.contains("litellm_settings.api_base"), "{rendered}");
}

// the section reads only its own keys, so an unrelated litellm_settings key stays unsupported
#[test]
fn an_unrelated_litellm_settings_key_stays_unsupported() {
    let error =
        load(&settings("{azure_unrelated_setting: 1}"), &[]).expect_err("the key is unknown");
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected unsupported keys, got {error:?}");
    };
    assert_eq!(paths, ["litellm_settings.azure_unrelated_setting"]);
}
