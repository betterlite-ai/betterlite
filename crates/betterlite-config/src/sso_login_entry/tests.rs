#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_env::EnvError;
use rstest::rstest;
use secrecy::ExposeSecret;

use super::load_login_entry_settings;
use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use crate::types::Config;

const CONFIG_YAML: &str = "\
general_settings:
  control_plane_url: https://control.example/
  hide_default_credentials_hint: true
";

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("GOOGLE_CLIENT_ID".to_owned(), "google-id".to_owned()),
        (
            "GOOGLE_CLIENT_SECRET".to_owned(),
            "google-secret".to_owned(),
        ),
        ("MICROSOFT_CLIENT_ID".to_owned(), "microsoft-id".to_owned()),
        (
            "MICROSOFT_CLIENT_SECRET".to_owned(),
            "microsoft-secret".to_owned(),
        ),
        ("MICROSOFT_TENANT".to_owned(), "contoso".to_owned()),
        ("GENERIC_CLIENT_ID".to_owned(), "generic-id".to_owned()),
        (
            "GENERIC_AUTHORIZATION_ENDPOINT".to_owned(),
            "https://idp.example/authorize".to_owned(),
        ),
        ("GENERIC_INCLUDE_CLIENT_ID".to_owned(), "true".to_owned()),
        ("GENERIC_CLIENT_USE_PKCE".to_owned(), "true".to_owned()),
        (
            "GENERIC_CLIENT_STATE".to_owned(),
            "state-from-env".to_owned(),
        ),
        (
            "SAML_IDP_METADATA_URL".to_owned(),
            "https://idp.example/metadata".to_owned(),
        ),
        ("SAML_SP_ENTITY_ID".to_owned(), "betterlite".to_owned()),
    ])
}

fn store_with(values: BTreeMap<String, JsonValue>) -> SettingsStore {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.apply_db_row(DbRow::GeneralSettings, values);
    store
}

fn hook_setting(value: JsonValue) -> SettingsStore {
    store_with(BTreeMap::from([(
        "custom_ui_sso_sign_in_handler".to_owned(),
        value,
    )]))
}

fn load(
    environment: &BTreeMap<String, String>,
    store: &SettingsStore,
) -> Result<super::LoginEntrySettings, ConfigError> {
    let config: Config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(CONFIG_YAML)?;
    load_login_entry_settings(&config, store, environment)
}

#[test]
fn loads_login_entry_settings_from_the_shared_sections_and_environment() {
    let environment = environment();
    let store = hook_setting(JsonValue::String("my.module.handler".to_owned()));
    let settings = load(&environment, &store).expect("the login entry settings compose");

    assert!(!settings.disable_admin_ui);
    assert!(settings.custom_ui_sso_sign_in_handler);
    assert_eq!(
        settings.providers.google_client_id.as_deref(),
        Some("google-id")
    );
    assert_eq!(
        settings.providers.microsoft_client_id.as_deref(),
        Some("microsoft-id")
    );
    assert_eq!(
        settings.providers.generic_client_id.as_deref(),
        Some("generic-id")
    );
    assert_eq!(
        settings.providers.saml_idp_metadata_url.as_deref(),
        Some("https://idp.example/metadata")
    );
}

#[test]
fn loads_login_entry_settings_with_the_provider_secrets_and_tenant() {
    let settings =
        load(&environment(), &store_with(BTreeMap::new())).expect("the settings compose");

    let google_secret = settings
        .google
        .client_secret
        .as_ref()
        .map(ExposeSecret::expose_secret);
    assert_eq!(google_secret, Some("google-secret"));
    assert_eq!(settings.microsoft.tenant.as_deref(), Some("contoso"));
    let microsoft_secret = settings
        .microsoft
        .client_secret
        .as_ref()
        .map(ExposeSecret::expose_secret);
    assert_eq!(microsoft_secret, Some("microsoft-secret"));
}

#[test]
fn loads_login_entry_settings_across_the_shared_sections() {
    let settings =
        load(&environment(), &store_with(BTreeMap::new())).expect("the settings compose");

    assert_eq!(
        settings.mappings.authorization_endpoint.as_deref(),
        Some("https://idp.example/authorize")
    );
    assert!(settings.mappings.include_client_id);
    assert!(settings.saml.is_configured());
    assert_eq!(settings.saml.sp_entity_id.as_deref(), Some("betterlite"));
    assert!(settings.saml.strict.0);
    assert!(settings.pkce.use_pkce);
    assert_eq!(
        settings.pkce.generic_client_state.as_deref(),
        Some("state-from-env")
    );
    assert_eq!(
        settings.login_return.control_plane_url.as_deref(),
        Some("https://control.example/")
    );
    assert!(settings.login_form.hide_default_credentials_hint);
}

#[test]
fn loads_login_entry_settings_defaults_without_providers_or_a_hook() {
    let store = store_with(BTreeMap::new());
    let environment = BTreeMap::<String, String>::new();
    let config: Config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("{}")
    .expect("an empty config loads");
    let settings = load_login_entry_settings(&config, &store, &environment)
        .expect("an empty environment loads");

    assert!(!settings.disable_admin_ui);
    assert!(!settings.custom_ui_sso_sign_in_handler);
    assert!(settings.providers.google_client_id.is_none());
    assert!(settings.providers.microsoft_client_id.is_none());
    assert!(settings.providers.generic_client_id.is_none());
    assert!(settings.google.client_secret.is_none());
    assert!(settings.microsoft.tenant.is_none());
    assert!(!settings.saml.is_configured());
    assert!(!settings.pkce.use_pkce);
    assert!(settings.login_return.control_plane_url.is_none());
    assert!(!settings.login_form.hide_default_credentials_hint);
}

#[test]
fn loads_login_entry_settings_leaves_a_null_hook_unconfigured() {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    store.load_yaml(BTreeMap::from([(
        "custom_ui_sso_sign_in_handler".to_owned(),
        JsonValue::Null,
    )]));
    let settings = load(&BTreeMap::new(), &store).expect("a null hook still loads");

    assert!(!settings.custom_ui_sso_sign_in_handler);
}

#[rstest]
#[case("true", true)]
#[case(" TRUE ", true)]
#[case("1", true)]
#[case("yes", true)]
#[case("on", true)]
#[case("false", false)]
#[case("0", false)]
#[case("no", false)]
#[case("off", false)]
#[case("", false)]
fn loads_login_entry_settings_reads_disable_admin_ui_with_the_shared_parser(
    #[case] text: &str,
    #[case] disabled: bool,
) {
    let environment = BTreeMap::from([("DISABLE_ADMIN_UI".to_owned(), text.to_owned())]);
    let settings = load(&environment, &store_with(BTreeMap::new())).expect("the flag parses");

    assert_eq!(settings.disable_admin_ui, disabled);
}

#[test]
fn loads_login_entry_settings_rejects_a_bad_disable_admin_ui_flag() {
    let environment = BTreeMap::from([("DISABLE_ADMIN_UI".to_owned(), "maybe".to_owned())]);
    let error = load(&environment, &store_with(BTreeMap::new())).unwrap_err();

    let ConfigError::Environment { source } = &error else {
        panic!("a bad DISABLE_ADMIN_UI is an environment error, got {error:?}");
    };
    assert_eq!(
        source,
        &EnvError::Bool {
            name: "DISABLE_ADMIN_UI".to_owned()
        }
    );
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/sso-login-entry-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let environment = environment();
    let store = store_with(BTreeMap::new());
    let loaded = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&source);
    if let Ok(config) = loaded {
        drop(load_login_entry_settings(&config, &store, &environment));
    }
}
