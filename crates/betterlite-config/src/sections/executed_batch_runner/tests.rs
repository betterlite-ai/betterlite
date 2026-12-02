#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_env::EnvError;
use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::executed_batch_runner::Settings;

const VARIABLE: &str = "LITELLM_EXECUTED_BATCH_CONCURRENCY";

fn load(environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load("{}")
        .map(|config| config.sections.executed_batch_runner)
}

#[rstest]
#[case::unset(&[], 4)]
#[case::explicit_override(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", "9")], 9)]
#[case::empty_counts_as_unset(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", "")], 4)]
#[case::surrounding_spaces_are_trimmed(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", " 6 ")], 6)]
#[case::zero_clamps_to_one(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", "0")], 1)]
#[case::negative_clamps_to_one(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", "-2")], 1)]
fn loads_settings(#[case] environment: &[(&str, &str)], #[case] expected: usize) {
    let settings = load(environment).unwrap();
    assert_eq!(settings.concurrency, expected);
}

#[test]
fn an_invalid_concurrency_is_a_load_error_that_names_the_variable() {
    let error = load(&[(VARIABLE, "many")]).unwrap_err();
    let ConfigError::Environment { source } = error else {
        panic!("an invalid concurrency is an environment error, got {error:?}");
    };
    assert_eq!(
        source,
        EnvError::Number {
            name: VARIABLE.to_owned()
        }
    );
}

#[test]
fn the_environment_variables_table_stays_a_known_key() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("environment_variables:\n  LITELLM_EXECUTED_BATCH_CONCURRENCY: \"5\"\n")
    .expect("the variables table is a known key");
    assert_eq!(
        config.sections.executed_batch_runner,
        Settings::default(),
        "the table resolves os.environ references and does not feed the environment lookup"
    );
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/executed-batch-runner-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([(VARIABLE.to_owned(), "3".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(config.sections.executed_batch_runner.concurrency, 3);
}
