#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::batch_cost_finalize::Settings;

fn load(source: &str) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.batch_cost_finalize)
}

#[rstest]
#[case::unset_defaults_off("{}", false)]
#[case::explicit_true(
    "litellm_settings:\n  disable_vertex_batch_output_transformation: true\n",
    true
)]
#[case::explicit_false(
    "litellm_settings:\n  disable_vertex_batch_output_transformation: false\n",
    false
)]
#[case::null_is_off(
    "litellm_settings:\n  disable_vertex_batch_output_transformation: null\n",
    false
)]
fn loads_settings(#[case] source: &str, #[case] disabled: bool) {
    let settings = load(source).expect("the vertex batch output setting loads");
    assert_eq!(settings.disable_output_transformation, disabled);
}

#[test]
fn a_non_boolean_value_is_a_load_error() {
    let error = load("litellm_settings:\n  disable_vertex_batch_output_transformation: maybe\n")
        .expect_err("a text value is not a bool");
    assert_eq!(error.category(), "yaml");
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/batch-cost-finalize-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let settings = load(&source).expect("every corpus seed loads");
    assert!(settings.disable_output_transformation);
}
