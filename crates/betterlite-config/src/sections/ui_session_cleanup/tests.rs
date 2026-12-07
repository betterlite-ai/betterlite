#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_env::EnvError;
use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::ui_session_cleanup::Settings;

const VARIABLE: &str = "LITELLM_EXPIRED_UI_SESSION_KEY_CLEANUP_BATCH_SIZE";

fn load(environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load("{}")
        .map(|config| config.sections.ui_session_cleanup)
}

#[rstest]
#[case::unset(&[], 1000)]
#[case::empty_counts_as_unset(&[(VARIABLE, "")], 1000)]
fn cleanup_batch_default(#[case] environment: &[(&str, &str)], #[case] expected: i64) {
    let settings = load(environment).unwrap();
    assert_eq!(settings.batch_size, expected);
}

#[rstest]
#[case::plain(&[(VARIABLE, "37")], 37)]
#[case::surrounding_spaces_are_trimmed(&[(VARIABLE, " 250 ")], 250)]
#[case::zero_is_kept(&[(VARIABLE, "0")], 0)]
#[case::negative_is_kept(&[(VARIABLE, "-2")], -2)]
fn cleanup_batch_integer_values(#[case] environment: &[(&str, &str)], #[case] expected: i64) {
    let settings = load(environment).unwrap();
    assert_eq!(settings.batch_size, expected);
}

#[rstest]
#[case::not_a_number("many")]
#[case::not_an_integer("1.5")]
#[case::outside_i64("99999999999999999999")]
fn cleanup_batch_invalid_startup(#[case] text: &str) {
    let error = load(&[(VARIABLE, text)]).unwrap_err();
    let ConfigError::Environment { source } = error else {
        panic!("an invalid batch size is an environment error, got {error:?}");
    };
    assert_eq!(
        source,
        EnvError::Number {
            name: VARIABLE.to_owned()
        }
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/ui-session-cleanup-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([(VARIABLE.to_owned(), "3".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(config.sections.ui_session_cleanup.batch_size, 3);
}
