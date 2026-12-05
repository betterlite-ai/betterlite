#![cfg(test)]

use std::collections::BTreeMap;

use secrecy::ExposeSecret;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use crate::vertex::VertexDispatchSettings;

fn load(source: &str, environment: &[(&str, &str)]) -> Result<VertexDispatchSettings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(source)?;
    config
        .sections
        .vertex_dispatch_settings(&lookup)
        .map_err(ConfigError::from)
}

#[test]
fn loads_absent_settings_as_none() {
    let absent = load("", &[]).unwrap();
    assert!(absent.project.is_none());
    assert!(absent.location.is_none());
    assert!(absent.credentials.is_none());
    assert!(absent.generic_api_base.is_none());
    assert!(absent.vertex_api_base.is_none());
    assert!(absent.gemini_api_base.is_none());
    assert!(absent.generic_api_key.is_none());
    assert!(absent.environment_key.is_none());
    assert!(absent.palm_api_key.is_none());
    assert_eq!(
        absent.thinking.budgets,
        [128, 1, 128, 512, 1024, 2048, 4096, 0]
    );
}

// LiteLLM reads the reasoning budgets once at import, so the load resolves them from the same environment
#[test]
fn reads_the_thinking_budgets_from_the_environment() {
    let settings = load(
        "",
        &[
            ("DEFAULT_REASONING_EFFORT_LOW_THINKING_BUDGET", "777"),
            ("DEFAULT_REASONING_EFFORT_DISABLE_THINKING_BUDGET", "0"),
        ],
    )
    .unwrap();
    assert_eq!(settings.thinking.budgets[4], 777);
    assert_eq!(settings.thinking.budgets[0], 128);
    assert!(!settings.thinking.default_thinking_level_low);
}

// LiteLLM's litellm_settings sets the module global the Gemini 3 thinking map reads, and explicit false is a value
#[test]
fn reads_the_gemini_default_thinking_level_low_flag() {
    let enabled = load(
        "litellm_settings:\n  enable_gemini_default_thinking_level_low: true\n",
        &[],
    )
    .unwrap();
    assert!(enabled.thinking.default_thinking_level_low);

    let disabled = load(
        "litellm_settings:\n  enable_gemini_default_thinking_level_low: false\n",
        &[],
    )
    .unwrap();
    assert!(!disabled.thinking.default_thinking_level_low);

    let absent = load("", &[]).unwrap();
    assert!(!absent.thinking.default_thinking_level_low);
}

// the thinking module's int(os.getenv(...)) fails the load on a value that is not a number
#[test]
fn rejects_a_non_numeric_thinking_budget() {
    let error = load(
        "",
        &[("DEFAULT_REASONING_EFFORT_MEDIUM_THINKING_BUDGET", "many")],
    )
    .unwrap_err();
    assert_eq!(error.category(), "environment");
}

#[test]
fn reads_the_module_settings_the_entries_use() {
    let settings = load(
        "litellm_settings:\n  api_base: settings-base\n  api_key: sk-settings\n  vertex_project: yaml-project\n  vertex_location: yaml-region\n",
        &[],
    )
    .unwrap();
    assert_eq!(settings.project.as_deref(), Some("yaml-project"));
    assert_eq!(settings.location.as_deref(), Some("yaml-region"));
    assert_eq!(settings.generic_api_base.as_deref(), Some("settings-base"));
    assert_eq!(
        settings
            .generic_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-settings")
    );
    // GEMINI_API_BASE has a default in the Studio section, which the beta entry must not read
    assert!(settings.gemini_api_base.is_none());
}

#[test]
fn reads_the_environment_the_entries_use() {
    let settings = load(
        "",
        &[
            ("VERTEXAI_PROJECT", "env-project"),
            ("VERTEXAI_LOCATION", "env-region"),
            ("VERTEXAI_API_BASE", "env-vertex-base"),
            ("GEMINI_API_BASE", "env-gemini-base"),
            ("GOOGLE_API_KEY", "google-key"),
            ("GEMINI_API_KEY", "gemini-key"),
            ("PALM_API_KEY", "palm-key"),
        ],
    )
    .unwrap();
    assert_eq!(settings.project.as_deref(), Some("env-project"));
    assert_eq!(settings.location.as_deref(), Some("env-region"));
    assert_eq!(settings.vertex_api_base.as_deref(), Some("env-vertex-base"));
    assert_eq!(settings.gemini_api_base.as_deref(), Some("env-gemini-base"));
    assert_eq!(
        settings
            .environment_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("google-key")
    );
    assert_eq!(
        settings
            .palm_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("palm-key")
    );
}

#[test]
fn reads_an_empty_environment_as_unset() {
    let settings = load(
        "litellm_settings:\n  api_base: \"\"\n  api_key: \"\"\n",
        &[
            ("VERTEXAI_PROJECT", ""),
            ("VERTEXAI_LOCATION", ""),
            ("VERTEXAI_API_BASE", ""),
            ("GEMINI_API_BASE", ""),
            ("GOOGLE_API_KEY", ""),
            ("GEMINI_API_KEY", ""),
            ("PALM_API_KEY", ""),
        ],
    )
    .unwrap();
    assert!(settings.project.is_none());
    assert!(settings.location.is_none());
    assert!(settings.generic_api_base.is_none());
    assert!(settings.vertex_api_base.is_none());
    assert!(settings.gemini_api_base.is_none());
    assert!(settings.generic_api_key.is_none());
    assert!(settings.environment_key.is_none());
    assert!(settings.palm_api_key.is_none());
}

#[test]
fn litellm_settings_win_over_the_environment() {
    let settings = load(
        "litellm_settings:\n  vertex_project: yaml-project\n  vertex_location: yaml-region\n",
        &[
            ("VERTEXAI_PROJECT", "env-project"),
            ("VERTEXAI_LOCATION", "env-region"),
        ],
    )
    .unwrap();
    assert_eq!(settings.project.as_deref(), Some("yaml-project"));
    assert_eq!(settings.location.as_deref(), Some("yaml-region"));
}

#[test]
fn an_empty_litellm_setting_falls_through_to_the_environment() {
    let settings = load(
        "litellm_settings:\n  vertex_project: \"\"\n  vertex_location: \"\"\n",
        &[
            ("VERTEXAI_PROJECT", "env-project"),
            ("VERTEXAI_LOCATION", "env-region"),
        ],
    )
    .unwrap();
    assert_eq!(settings.project.as_deref(), Some("env-project"));
    assert_eq!(settings.location.as_deref(), Some("env-region"));
}

#[test]
fn ignores_the_location_variable_the_base_class_adds() {
    let settings = load("", &[("VERTEX_LOCATION", "base-region")]).unwrap();
    assert!(settings.location.is_none());
}

#[test]
fn falls_back_to_the_gemini_key() {
    let fallback = load("", &[("GEMINI_API_KEY", "gemini-key")]).unwrap();
    assert_eq!(
        fallback
            .environment_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("gemini-key")
    );
}

#[test]
fn resolves_an_environment_reference_in_the_module_settings() {
    let settings = load(
        "litellm_settings:\n  api_base: os.environ/MODULE_BASE\n  api_key: os.environ/MODULE_KEY\n",
        &[
            ("MODULE_BASE", "referenced-base"),
            ("MODULE_KEY", "referenced-key"),
        ],
    )
    .unwrap();
    assert_eq!(
        settings.generic_api_base.as_deref(),
        Some("referenced-base")
    );
    assert_eq!(
        settings
            .generic_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("referenced-key")
    );
}

#[test]
fn parses_the_environment_credentials_as_a_source() {
    let authorized = r#"{"type": "authorized_user", "client_id": "id", "client_secret": "secret", "refresh_token": "refresh"}"#;
    let parsed = load("", &[("VERTEXAI_CREDENTIALS", authorized)]).unwrap();
    assert!(matches!(
        parsed.credentials.as_deref(),
        Some(ConfiguredCredentials::Source(_))
    ));
    assert!(matches!(
        parsed.credentials.as_deref(),
        Some(ConfiguredCredentials::Source(
            crate::sections::vertex_credential_sources::credential_source::CredentialSource::AuthorizedUser(_)
        ))
    ));
}

#[test]
fn reads_empty_credentials_as_unset() {
    let settings = load("", &[("VERTEXAI_CREDENTIALS", "")]).unwrap();
    assert!(settings.credentials.is_none());
}

#[test]
fn rejects_a_malformed_environment_credential() {
    let settings = load(
        "",
        &[("VERTEXAI_CREDENTIALS", r#"{"type": "authorized_user"}"#)],
    );
    let _error = settings.unwrap_err();
}
