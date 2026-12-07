#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

use super::Settings;

fn load(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }.load(source)?.sections.model_create)
}

#[rstest]
#[case::one_target("general_settings: {alerting: [slack]}", &[][..], &["slack"][..])]
#[case::several_targets("general_settings: {alerting: [slack, email]}", &[][..], &["slack", "email"][..])]
#[case::empty_list("general_settings: {alerting: []}", &[][..], &[][..])]
#[case::env_reference_elsewhere(
    "general_settings: {master_key: os.environ/MASTER_KEY, alerting: [slack]}",
    &[("MASTER_KEY", "sk-test")][..],
    &["slack"][..]
)]
fn loads_settings(
    #[case] source: &str,
    #[case] variables: &[(&str, &str)],
    #[case] expected: &[&str],
) {
    let settings = load(source, variables).unwrap();
    let expected: Vec<String> = expected.iter().map(|target| (*target).to_owned()).collect();
    assert_eq!(settings.alerting, expected);
}

#[rstest]
#[case::absent_section("{}", &[][..])]
#[case::absent_key("general_settings: {master_key: sk-1234}", &[][..])]
#[case::null("general_settings: {alerting: null}", &[][..])]
#[case::literal_list_beats_a_same_named_variable(
    "general_settings: {alerting: [slack]}",
    &[("ALERTING", "email")][..]
)]
#[case::unreferenced_variable_is_ignored("{}", &[("ALERTING", "slack")][..])]
fn defaults_and_precedence(#[case] source: &str, #[case] variables: &[(&str, &str)]) {
    let settings = load(source, variables).unwrap();
    assert!(settings.alerting.is_empty(), "{:?}", settings.alerting);
}

#[test]
fn invalid_value_fallback() {
    let scalar = load("general_settings: {alerting: slack}", &[]);
    assert!(
        matches!(scalar, Err(ConfigError::Yaml { .. })),
        "{scalar:?}"
    );
    let member = load("general_settings: {alerting: [slack, 1]}", &[]);
    assert!(
        matches!(member, Err(ConfigError::Yaml { .. })),
        "{member:?}"
    );
    let mapping = load("general_settings: {alerting: {slack: true}}", &[]);
    assert!(
        matches!(mapping, Err(ConfigError::Yaml { .. })),
        "{mapping:?}"
    );
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/model-create-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([("MASTER_KEY".to_owned(), "sk-test".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(
        config.sections.model_create.alerting,
        vec!["slack".to_owned()]
    );
}
