#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::presidio_runtime::Settings;

fn settings(source: &str) -> Result<Settings, ConfigError> {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .map(|config| config.sections.presidio_runtime)
}

#[rstest]
#[case::absent("model_list: []\n", false)]
#[case::empty_settings("litellm_settings: {}\n", false)]
#[case::enabled("litellm_settings:\n  output_parse_pii: true\n", true)]
#[case::disabled("litellm_settings:\n  output_parse_pii: false\n", false)]
#[case::null("litellm_settings:\n  output_parse_pii: null\n", false)]
#[case::beside_other_keys(
    "litellm_settings:\n  disable_aiohttp_transport: true\n  output_parse_pii: true\n",
    true
)]
fn loads_output_parse_pii(#[case] source: &str, #[case] expected: bool) {
    let loaded = settings(source).expect("the section");
    assert_eq!(loaded.output_parse_pii, expected);
}

#[test]
fn rejects_a_wrong_type() {
    let error = settings("litellm_settings:\n  output_parse_pii: yes please\n")
        .expect_err("a string is not a flag");
    let text = error.to_string();
    assert!(text.contains("litellm_settings.output_parse_pii"));
    let ConfigError::InvalidScalar { path, .. } = &error else {
        panic!("expected an invalid scalar");
    };
    assert_eq!(path, "litellm_settings.output_parse_pii");
}

#[rstest]
#[case::absent("litellm_settings:\n  output_parse_pii: true\n", None)]
#[case::null("litellm_settings:\n  presidio_logging_only: null\n", None)]
#[case::enabled("litellm_settings:\n  presidio_logging_only: true\n", Some(true))]
#[case::disabled("litellm_settings:\n  presidio_logging_only: false\n", Some(false))]
fn loaded_presidio_logging_only(#[case] source: &str, #[case] expected: Option<bool>) {
    let loaded = settings(source).expect("the section");
    assert_eq!(loaded.presidio_logging_only, expected);
}

#[test]
fn loaded_presidio_logging_only_leaves_output_parse_pii_alone() {
    let loaded =
        settings("litellm_settings:\n  presidio_logging_only: true\n").expect("the section");
    assert_eq!(
        loaded,
        Settings {
            output_parse_pii: false,
            presidio_logging_only: Some(true),
        }
    );
}

#[test]
fn rejects_a_presidio_logging_only_of_the_wrong_type() {
    let error = settings("litellm_settings:\n  presidio_logging_only: [true]\n")
        .expect_err("a list is not a flag");
    let ConfigError::InvalidScalar { path, .. } = &error else {
        panic!("expected an invalid scalar");
    };
    assert_eq!(path, "litellm_settings.presidio_logging_only");
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/presidio-logging-only-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let loaded = settings(&source).expect("every corpus seed loads");
    assert!(
        loaded.presidio_logging_only.is_some(),
        "every seed sets litellm_settings.presidio_logging_only"
    );
}
