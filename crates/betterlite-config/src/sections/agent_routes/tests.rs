#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use super::Settings;
use crate::loader::{ConfigError, ConfigLoader};

fn load(source: &str) -> Result<Settings, ConfigError> {
    let lookup = BTreeMap::<String, String>::new();
    Ok(ConfigLoader { lookup }.load(source)?.sections.agent_routes)
}

#[rstest]
#[case::one_group(
    "litellm_settings:\n  public_agent_groups:\n    - research\n",
    Some(vec![String::from("research")])
)]
#[case::several_groups(
    "litellm_settings:\n  public_agent_groups: [research, support]\n",
    Some(vec![String::from("research"), String::from("support")])
)]
#[case::kept_order(
    "litellm_settings:\n  public_agent_groups: [second, first]\n",
    Some(vec![String::from("second"), String::from("first")])
)]
#[case::empty_list("litellm_settings:\n  public_agent_groups: []\n", Some(Vec::new()))]
#[case::environment_text_stays_literal(
    "litellm_settings:\n  public_agent_groups:\n    - os.environ/AGENT_GROUP\n",
    Some(vec![String::from("os.environ/AGENT_GROUP")])
)]
#[case::absent("litellm_settings:\n  num_retries: 2\n", None)]
#[case::null_value("litellm_settings:\n  public_agent_groups: null\n", None)]
#[case::empty_document("", None)]
fn loads_public_agent_groups(#[case] source: &str, #[case] expected: Option<Vec<String>>) {
    assert_eq!(load(source).unwrap().public_agent_groups, expected);
}

#[test]
fn the_default_has_no_public_groups() {
    assert_eq!(load("model_list: []\n").unwrap(), Settings::default());
    assert_eq!(Settings::default().public_agent_groups, None);
}

#[test]
fn the_model_groups_key_is_not_the_agent_groups_key() {
    let settings = load("litellm_settings:\n  public_model_groups: [gpt-4o]\n").unwrap();
    assert_eq!(settings.public_agent_groups, None);
}

#[rstest]
#[case::scalar("litellm_settings:\n  public_agent_groups: research\n")]
#[case::number("litellm_settings:\n  public_agent_groups: 3\n")]
#[case::mapping_entry("litellm_settings:\n  public_agent_groups:\n    - {name: research}\n")]
fn a_value_that_is_not_a_list_of_names_fails_the_document(#[case] source: &str) {
    let loaded = load(source);
    assert!(
        matches!(loaded, Err(ConfigError::Yaml { .. })),
        "{loaded:?}"
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/agent-routes-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let settings = load(&source).expect("every corpus seed loads");
    assert_eq!(
        settings.public_agent_groups,
        Some(vec![String::from("research"), String::from("support")])
    );
}
