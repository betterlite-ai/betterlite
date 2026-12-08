#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use betterlite_interactions::poll_settings::{
    ENABLED_VARIABLE, INITIAL_INTERVAL_VARIABLE, MAX_INTERVAL_VARIABLE, TIMEOUT_VARIABLE,
};
use rstest::rstest;

use crate::spend_storage::load_spend_storage_policy;

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn loads_spend_callback_settings() {
    let defaults = super::load_spend_callback_settings(&BTreeMap::new()).unwrap();
    assert!(defaults.enabled);
    assert_eq!(defaults.initial_interval, Duration::from_secs(5));
    assert_eq!(defaults.max_interval, Duration::from_secs(60));
    assert_eq!(defaults.timeout, Duration::from_secs(3600));

    let upper =
        super::load_spend_callback_settings(&environment(&[(ENABLED_VARIABLE, "TRUE")])).unwrap();
    assert!(upper.enabled);
    let false_text =
        super::load_spend_callback_settings(&environment(&[(ENABLED_VARIABLE, "false")])).unwrap();
    assert!(!false_text.enabled);
    let one =
        super::load_spend_callback_settings(&environment(&[(ENABLED_VARIABLE, "1")])).unwrap();
    assert!(!one.enabled);
    // litellm compares the raw text lowercased, so padding turns the switch off
    let padded =
        super::load_spend_callback_settings(&environment(&[(ENABLED_VARIABLE, " true ")])).unwrap();
    assert!(!padded.enabled);

    let numbers = environment(&[
        (INITIAL_INTERVAL_VARIABLE, "0.5"),
        (MAX_INTERVAL_VARIABLE, "90"),
        (TIMEOUT_VARIABLE, "120"),
    ]);
    let tuned = super::load_spend_callback_settings(&numbers).unwrap();
    assert_eq!(tuned.initial_interval, Duration::from_millis(500));
    assert_eq!(tuned.max_interval, Duration::from_secs(90));
    assert_eq!(tuned.timeout, Duration::from_secs(120));

    let invalid = super::load_spend_callback_settings(&environment(&[(TIMEOUT_VARIABLE, "soon")]))
        .unwrap_err();
    assert!(invalid.to_string().contains(TIMEOUT_VARIABLE));
}

// every spend-callback seed loads through the config loader and the callback settings reader
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/spend-callback-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let environment = environment(&[(ENABLED_VARIABLE, "TRUE")]);
    let policy = load_spend_storage_policy(&source, &environment).expect("every corpus seed loads");
    assert!(policy.max_string_length_prompt_in_db > 0);
    let settings = super::load_spend_callback_settings(&environment).expect("the seed environment");
    assert!(settings.enabled);
}
