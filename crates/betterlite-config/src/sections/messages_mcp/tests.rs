#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::types::Config;

fn loaded(environment: &[(&str, &str)], source: &str) -> Result<Config, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(source)
}

enum Loaded {
    Settings(i64),
    Rejected,
}

#[rstest]
#[case::unset_defaults("", &[], Loaded::Settings(4096))]
#[case::default_max_tokens_environment_override(
    "",
    &[("DEFAULT_MAX_TOKENS", "2048")],
    Loaded::Settings(2048)
)]
#[case::default_max_tokens_empty_environment("", &[("DEFAULT_MAX_TOKENS", "")], Loaded::Settings(4096))]
#[case::default_max_tokens_environment_variables_table(
    "environment_variables:\n  DEFAULT_MAX_TOKENS: \"3072\"\n",
    &[],
    Loaded::Settings(4096)
)]
#[case::invalid_default_max_tokens_is_rejected("", &[("DEFAULT_MAX_TOKENS", "4k")], Loaded::Rejected)]
fn loads_settings(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: Loaded,
) {
    let result = loaded(environment, source);
    match expected {
        Loaded::Rejected => {
            let Err(error) = result else {
                panic!("a value that is not an integer fails the load")
            };
            assert!(error.to_string().contains("DEFAULT_MAX_TOKENS"), "{error}");
        }
        Loaded::Settings(default_max_tokens) => {
            let config = result.expect("the messages handler reads only known keys");
            assert_eq!(
                config.litellm_settings.default_max_tokens,
                default_max_tokens
            );
        }
    }
}

// every messages-mcp seed loads through B002's decoder with an injected environment
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/messages-mcp-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([("DEFAULT_MAX_TOKENS".to_owned(), "2048".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(config.litellm_settings.default_max_tokens, 2048);
}
