#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

const VARIABLE: &str = "DEFAULT_MAX_TOKENS";
const DEFAULT_TOKENS: i64 = 4096;

fn load(environment: &[(&str, &str)], source: &str) -> Result<i64, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.litellm_settings.default_max_tokens)
}

enum Expected {
    Tokens(i64),
    Rejected,
}

#[rstest]
#[case::unset_defaults(&[], "", Expected::Tokens(DEFAULT_TOKENS))]
#[case::explicit_override(&[(VARIABLE, "2048")], "", Expected::Tokens(2048))]
#[case::surrounding_space(&[(VARIABLE, " 123 ")], "", Expected::Tokens(123))]
#[case::explicit_zero_is_used(&[(VARIABLE, "0")], "", Expected::Tokens(0))]
#[case::empty_counts_as_unset(&[(VARIABLE, "")], "", Expected::Tokens(DEFAULT_TOKENS))]
#[case::litellm_settings_table_loads(
    &[],
    "litellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n",
    Expected::Tokens(DEFAULT_TOKENS)
)]
#[case::not_a_number(&[(VARIABLE, "4k")], "", Expected::Rejected)]
#[case::fraction_is_not_an_integer(&[(VARIABLE, "1.5")], "", Expected::Rejected)]
fn loads_settings(
    #[case] environment: &[(&str, &str)],
    #[case] source: &str,
    #[case] expected: Expected,
) {
    let loaded = load(environment, source);
    match expected {
        Expected::Rejected => {
            let Err(error) = loaded else {
                panic!("a value that is not an integer fails the load")
            };
            assert!(error.to_string().contains(VARIABLE), "{error}");
        }
        Expected::Tokens(tokens) => assert_eq!(loaded.expect("the config loads"), tokens),
    }
}

#[test]
fn loads_settings_accepts_the_environment_variables_table() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("environment_variables:\n  DEFAULT_MAX_TOKENS: \"1234\"\n")
    .expect("the variable is a known key");
    assert_eq!(config.litellm_settings.default_max_tokens, DEFAULT_TOKENS);
}
