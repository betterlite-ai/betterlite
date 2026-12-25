#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::code_interpreter_interception::Settings;

fn variables(variables: &[(&str, &str)]) -> BTreeMap<String, String> {
    variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn settings(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup = variables(environment);
    let config = ConfigLoader { lookup }.load(source).unwrap();
    config.sections.code_interpreter_interception
}

fn load_error(source: &str) -> ConfigError {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect_err("the config fails to load")
}

fn params(body: &str) -> String {
    format!("litellm_settings:\n  code_interpreter_interception_params:\n{body}")
}

#[test]
fn the_params_mapping_is_read() {
    let loaded = settings(
        &params(
            "    enabled: false\n    enabled_providers: [openai, azure]\n    sandbox_tool_name: my-e2b\n",
        ),
        &[],
    );
    assert!(!loaded.enabled);
    assert_eq!(
        loaded.enabled_providers,
        Some(vec!["openai".to_owned(), "azure".to_owned()])
    );
    assert_eq!(loaded.sandbox_tool_name.as_deref(), Some("my-e2b"));
}

#[test]
fn the_litellm_settings_params_win_over_callback_settings() {
    let loaded = settings(
        "litellm_settings:\n  code_interpreter_interception_params:\n    sandbox_tool_name: settings-tool\ncallback_settings:\n  code_interpreter_interception:\n    enabled: false\n    sandbox_tool_name: callback-tool\n",
        &[],
    );
    assert!(loaded.enabled);
    assert_eq!(loaded.sandbox_tool_name.as_deref(), Some("settings-tool"));
}

#[rstest]
#[case::absent("")]
#[case::null("litellm_settings:\n  code_interpreter_interception_params: null\n")]
fn the_callback_settings_entry_is_used_when_the_key_is_absent(#[case] head: &str) {
    let loaded = settings(
        &format!(
            "{head}callback_settings:\n  code_interpreter_interception:\n    enabled: false\n    sandbox_tool_name: callback-tool\n"
        ),
        &[],
    );
    assert!(!loaded.enabled);
    assert_eq!(loaded.enabled_providers, None);
    assert_eq!(loaded.sandbox_tool_name.as_deref(), Some("callback-tool"));
}

#[test]
fn an_empty_params_mapping_ignores_the_callback_entry() {
    let loaded = settings(
        "litellm_settings:\n  code_interpreter_interception_params: {}\ncallback_settings:\n  code_interpreter_interception:\n    enabled: false\n",
        &[],
    );
    assert_eq!(loaded, Settings::default());
}

#[rstest]
#[case::nothing("litellm_settings: {}\n")]
#[case::empty_callback_settings("litellm_settings: {}\ncallback_settings: {}\n")]
#[case::other_callback(
    "callback_settings:\n  websearch_interception:\n    search_tool_name: web\n"
)]
fn both_absent_give_the_defaults(#[case] source: &str) {
    let loaded = settings(source, &[]);
    assert!(loaded.enabled);
    assert_eq!(loaded.enabled_providers, None);
    assert_eq!(loaded.sandbox_tool_name, None);
}

#[rstest]
#[case::null_values(
    "    enabled: null\n    enabled_providers: null\n    sandbox_tool_name: null\n"
)]
#[case::no_values("    {}\n")]
fn null_and_absent_keys_take_the_defaults(#[case] body: &str) {
    let loaded = settings(&params(body), &[]);
    assert_eq!(loaded, Settings::default());
}

#[test]
fn an_explicit_empty_provider_list_is_kept() {
    let loaded = settings(&params("    enabled_providers: []\n"), &[]);
    assert_eq!(loaded.enabled_providers, Some(Vec::new()));
}

#[test]
fn an_environment_reference_resolves_in_the_sandbox_tool_name() {
    let loaded = settings(
        &params("    sandbox_tool_name: os.environ/SANDBOX_TOOL\n"),
        &[("SANDBOX_TOOL", "env-tool")],
    );
    assert_eq!(loaded.sandbox_tool_name.as_deref(), Some("env-tool"));
}

#[test]
fn a_missing_environment_reference_names_the_key() {
    let error = load_error(&params("    sandbox_tool_name: os.environ/SANDBOX_TOOL\n"));
    let ConfigError::MissingEnvironment { variable, path } = error else {
        panic!("expected a missing environment variable, got {error}");
    };
    assert_eq!(variable, "SANDBOX_TOOL");
    assert_eq!(
        path,
        "litellm_settings.code_interpreter_interception_params.sandbox_tool_name"
    );
}

#[test]
fn a_callback_entry_reference_names_the_callback_key() {
    let error = load_error(
        "callback_settings:\n  code_interpreter_interception:\n    sandbox_tool_name: os.environ/SANDBOX_TOOL\n",
    );
    let ConfigError::MissingEnvironment { path, .. } = error else {
        panic!("expected a missing environment variable, got {error}");
    };
    assert_eq!(
        path,
        "callback_settings.code_interpreter_interception.sandbox_tool_name"
    );
}

#[rstest]
#[case::text("    enabled_providers: openai\n", "enabled_providers")]
#[case::mapping("    enabled_providers: {openai: true}\n", "enabled_providers")]
#[case::enabled_text("    enabled: maybe\n", "enabled")]
#[case::tool_list("    sandbox_tool_name: [a]\n", "sandbox_tool_name")]
fn a_wrong_type_fails_naming_the_key(#[case] body: &str, #[case] key: &str) {
    let error = load_error(&params(body));
    assert!(matches!(error, ConfigError::Yaml { .. }), "{error}");
    assert!(error.to_string().contains(key), "{error}");
}
