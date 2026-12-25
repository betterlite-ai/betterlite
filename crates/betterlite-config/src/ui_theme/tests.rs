#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use super::{
    FAVICON_URL, FIELD_ENV_VARS, LITELLM_FAVICON_URL, LOGO_URL, LOGO_URL_DARK, UI_LOGO_PATH,
    UI_LOGO_PATH_DARK, UIThemeConfig, UiThemeSettings, load_ui_theme_settings,
};
use crate::loader::ConfigError;
use crate::sections::settings::JsonValue;

fn environment(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn loads_ui_theme_settings() {
    let source = "litellm_settings:\n  ui_theme_config:\n    logo_url: https://cdn.example.com/logo.png\n    logo_url_dark: /srv/theme/dark.png\n    favicon_url: null\n";
    let env = environment(&[
        (UI_LOGO_PATH, "https://env.example.com/logo.png"),
        (UI_LOGO_PATH_DARK, "https://env.example.com/dark.png"),
        (LITELLM_FAVICON_URL, "https://env.example.com/favicon.ico"),
    ]);
    let settings = load_ui_theme_settings(source, &env).expect("the config loads");
    assert_eq!(
        settings.stored.logo_url.as_deref(),
        Some("https://cdn.example.com/logo.png")
    );
    assert_eq!(
        settings.stored.logo_url_dark.as_deref(),
        Some("/srv/theme/dark.png")
    );
    assert_eq!(settings.stored.favicon_url, None);
    let dumped = settings.stored.values();
    assert_eq!(
        dumped.get(LOGO_URL),
        Some(&JsonValue::String(
            "https://cdn.example.com/logo.png".to_owned()
        ))
    );
    assert_eq!(
        dumped.get(LOGO_URL_DARK),
        Some(&JsonValue::String("/srv/theme/dark.png".to_owned()))
    );
    assert_eq!(dumped.get(FAVICON_URL), Some(&JsonValue::Null));
    assert_eq!(
        settings.stored.set_values().get(LOGO_URL_DARK),
        Some(&JsonValue::String("/srv/theme/dark.png".to_owned()))
    );
    assert_eq!(settings.stored.set_values().get(FAVICON_URL), None);
}

#[test]
fn loads_ui_theme_settings_environment_values() {
    let source = "litellm_settings:\n  ui_theme_config:\n    logo_url: https://cdn.example.com/logo.png\n    logo_url_dark: /srv/theme/dark.png\n    favicon_url: null\n";
    let env = environment(&[
        (UI_LOGO_PATH, "https://env.example.com/logo.png"),
        (UI_LOGO_PATH_DARK, "https://env.example.com/dark.png"),
        (LITELLM_FAVICON_URL, "https://env.example.com/favicon.ico"),
    ]);
    let settings = load_ui_theme_settings(source, &env).expect("the config loads");
    assert_eq!(
        settings.environment.logo_url.as_deref(),
        Some("https://env.example.com/logo.png")
    );
    assert_eq!(
        settings.environment.logo_url_dark.as_deref(),
        Some("https://env.example.com/dark.png")
    );
    assert_eq!(
        settings.environment.favicon_url.as_deref(),
        Some("https://env.example.com/favicon.ico")
    );
}

#[test]
fn loads_ui_theme_settings_treats_an_empty_environment_value_as_unset() {
    let env = environment(&[
        (UI_LOGO_PATH, ""),
        (UI_LOGO_PATH_DARK, ""),
        (LITELLM_FAVICON_URL, ""),
    ]);
    let settings = load_ui_theme_settings("{}", &env).expect("the empty config loads");
    assert_eq!(settings.environment.logo_url, None);
    assert_eq!(settings.environment.logo_url_dark, None);
    assert_eq!(settings.environment.favicon_url, None);
}

#[test]
fn loads_ui_theme_settings_defaults_to_null_and_absent() {
    let settings = load_ui_theme_settings("{}", &BTreeMap::new()).expect("the empty config loads");
    assert_eq!(settings, UiThemeSettings::default());
    assert_eq!(
        UIThemeConfig::default().values().get(LOGO_URL_DARK),
        Some(&JsonValue::Null)
    );
}

#[test]
fn loads_ui_theme_settings_reads_a_null_block_as_defaults() {
    let source = "litellm_settings:\n  ui_theme_config: null\n";
    let settings = load_ui_theme_settings(source, &BTreeMap::new()).expect("the config loads");
    assert_eq!(settings.stored, UIThemeConfig::default());
}

#[test]
fn loads_ui_theme_settings_ignores_other_litellm_settings() {
    let source = "litellm_settings:\n  num_retries: 3\n  ui_theme_config:\n    logo_url: https://cdn.example.com/logo.png\n    favicon_url: https://cdn.example.com/favicon.ico\n";
    let settings = load_ui_theme_settings(source, &BTreeMap::new()).expect("the config loads");
    assert_eq!(
        settings.stored.logo_url.as_deref(),
        Some("https://cdn.example.com/logo.png")
    );
    assert_eq!(
        settings.stored.field(FAVICON_URL),
        Some("https://cdn.example.com/favicon.ico")
    );
    assert_eq!(
        settings.stored.values().get(FAVICON_URL),
        Some(&JsonValue::String(
            "https://cdn.example.com/favicon.ico".to_owned()
        ))
    );
}

#[test]
fn loads_ui_theme_settings_rejects_a_wrong_field_type() {
    let source = "litellm_settings:\n  ui_theme_config:\n    logo_url: [1]\n";
    let error = load_ui_theme_settings(source, &BTreeMap::new()).expect_err("the field is a list");
    assert!(matches!(error, ConfigError::Yaml { .. }));
}

#[test]
fn field_env_vars_pair_each_field_with_its_environment_name() {
    assert_eq!(FIELD_ENV_VARS.len(), 3);
    assert!(FIELD_ENV_VARS.contains(&(LOGO_URL, UI_LOGO_PATH)));
    assert!(FIELD_ENV_VARS.contains(&(LOGO_URL_DARK, UI_LOGO_PATH_DARK)));
    assert!(FIELD_ENV_VARS.contains(&(FAVICON_URL, LITELLM_FAVICON_URL)));
}

// every ui-theme seed loads through the module's production reader with an injected environment
#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/ui-theme-*")] path: PathBuf) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let env = environment(&[
        (UI_LOGO_PATH, "https://env.example.com/logo.png"),
        (UI_LOGO_PATH_DARK, ""),
        (LITELLM_FAVICON_URL, "https://env.example.com/favicon.ico"),
    ]);
    let settings = load_ui_theme_settings(&source, &env).expect("every corpus seed loads");
    assert_eq!(
        settings.environment.logo_url.as_deref(),
        Some("https://env.example.com/logo.png")
    );
    assert_eq!(settings.environment.logo_url_dark, None);
}
