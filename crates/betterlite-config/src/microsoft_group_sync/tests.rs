#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use super::{
    DEFAULT_GRAPH_API_BASE_URL, GraphSettingsError, MICROSOFT_GRAPH_ENDPOINT_ENV,
    SERVICE_PRINCIPAL_ID_ENV, load_graph_settings,
};
use crate::loader::ConfigError;

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, text)| ((*name).to_owned(), (*text).to_owned()))
        .collect()
}

fn object(text: &str) -> BTreeMap<String, JsonData> {
    serde_json::from_str(text).expect("the expected value is JSON")
}

#[rstest]
#[case::absent(&[], DEFAULT_GRAPH_API_BASE_URL)]
#[case::present(
    &[(MICROSOFT_GRAPH_ENDPOINT_ENV, "https://graph.microsoft.us/v1.0")],
    "https://graph.microsoft.us/v1.0"
)]
#[case::empty_is_the_default(&[(MICROSOFT_GRAPH_ENDPOINT_ENV, "")], DEFAULT_GRAPH_API_BASE_URL)]
fn loads_graph_settings_endpoint(#[case] pairs: &[(&str, &str)], #[case] expected: &str) {
    let settings = load_graph_settings("{}", &environment(pairs)).expect("the settings load");
    assert_eq!(settings.graph_api_base_url, expected);
    assert_eq!(settings.service_principal_id, None);
    assert_eq!(settings.default_team_params, None);
}

#[rstest]
#[case::absent(&[], None)]
#[case::present(&[(SERVICE_PRINCIPAL_ID_ENV, "sp-1")], Some("sp-1"))]
#[case::empty_is_unset(&[(SERVICE_PRINCIPAL_ID_ENV, "")], None)]
fn loads_graph_settings_service_principal(
    #[case] pairs: &[(&str, &str)],
    #[case] expected: Option<&str>,
) {
    let settings = load_graph_settings("{}", &environment(pairs)).expect("the settings load");
    assert_eq!(settings.service_principal_id.as_deref(), expected);
    assert_eq!(settings.graph_api_base_url, DEFAULT_GRAPH_API_BASE_URL);
}

#[test]
fn loads_graph_settings_resolves_nested_default_team_params() {
    let source = "
litellm_settings:
  default_team_params:
    models: [gpt-4o]
    max_budget: 12.5
    budget_duration: os.environ/TEAM_PERIOD
    metadata:
      owner: os.environ/TEAM_OWNER
    tags: [os.environ/IGNORED_IN_A_LIST]
";
    let lookup = environment(&[
        ("TEAM_PERIOD", "30d"),
        ("TEAM_OWNER", "sso"),
        ("IGNORED_IN_A_LIST", "kept-as-written"),
    ]);
    let settings = load_graph_settings(source, &lookup).expect("the settings load");
    let params = settings.default_team_params.expect("the defaults");
    let expected = object(
        r#"{
            "models": ["gpt-4o"],
            "max_budget": 12.5,
            "budget_duration": "30d",
            "metadata": {"owner": "sso"},
            "tags": ["os.environ/IGNORED_IN_A_LIST"]
        }"#,
    );
    assert_eq!(params, expected);
}

#[test]
fn loads_graph_settings_reads_env_defaults_as_their_declared_types() {
    let source = "
litellm_settings:
  default_team_params:
    tpm_limit: os.environ/TEAM_TPM
    rpm_limit: os.environ/TEAM_RPM
    max_budget: os.environ/TEAM_BUDGET
    budget_duration: os.environ/TEAM_WINDOW
    organization_id: os.environ/TEAM_EMPTY
";
    let lookup = environment(&[
        ("TEAM_TPM", "120"),
        ("TEAM_RPM", "60"),
        ("TEAM_BUDGET", "40.5"),
        ("TEAM_WINDOW", "30d"),
        ("TEAM_EMPTY", ""),
    ]);
    let settings = load_graph_settings(source, &lookup).expect("the settings load");
    let params = settings.default_team_params.expect("the defaults");
    let expected = object(
        r#"{
            "tpm_limit": 120,
            "rpm_limit": 60,
            "max_budget": 40.5,
            "budget_duration": "30d"
        }"#,
    );
    assert_eq!(params, expected);
}

#[test]
fn loads_graph_settings_names_the_missing_environment_variable() {
    let source =
        "litellm_settings:\n  default_team_params:\n    budget_duration: os.environ/ABSENT\n";
    let error = load_graph_settings(source, &environment(&[])).expect_err("the load fails");
    assert!(matches!(
        error,
        GraphSettingsError::Config(ConfigError::MissingEnvironment { variable, .. })
            if variable == "ABSENT"
    ));
}

#[test]
fn loads_graph_settings_rejects_default_team_params_that_are_not_a_mapping() {
    let source = "litellm_settings:\n  default_team_params: [gpt-4o]\n";
    let error = load_graph_settings(source, &environment(&[])).expect_err("the load fails");
    assert!(matches!(
        error,
        GraphSettingsError::Config(ConfigError::Yaml { .. })
    ));
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/microsoft-groups-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let settings =
        load_graph_settings(&source, &environment(&[])).expect("every corpus seed loads");
    assert!(settings.default_team_params.is_some());
}
