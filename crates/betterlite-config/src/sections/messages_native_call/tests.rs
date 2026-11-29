#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::types::Config;

const SELECTION_KEY: &str = "use_chat_completions_url_for_anthropic_messages";
const MAX_TOKENS_VARIABLE: &str = "DEFAULT_MAX_TOKENS";
const DEFAULT_MAX_TOKENS: i64 = 4096;

fn load(source: &str, environment: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(source)
}

enum Expected {
    Selection(bool),
    MaxTokens(i64),
    Rejected(&'static str),
}

#[rstest]
#[case::selection_unset("model_list: []\n", &[], Expected::Selection(false))]
#[case::selection_true(
    "model_list: []\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n",
    &[],
    Expected::Selection(true)
)]
#[case::selection_false(
    "model_list: []\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: false\n",
    &[],
    Expected::Selection(false)
)]
#[case::selection_null(
    "model_list: []\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: null\n",
    &[],
    Expected::Selection(false)
)]
#[case::max_tokens_unset("model_list: []\n", &[], Expected::MaxTokens(DEFAULT_MAX_TOKENS))]
#[case::max_tokens_override(
    "model_list: []\n",
    &[(MAX_TOKENS_VARIABLE, "8192")],
    Expected::MaxTokens(8192)
)]
#[case::max_tokens_empty(
    "model_list: []\n",
    &[(MAX_TOKENS_VARIABLE, "")],
    Expected::MaxTokens(DEFAULT_MAX_TOKENS)
)]
#[case::max_tokens_invalid(
    "model_list: []\n",
    &[(MAX_TOKENS_VARIABLE, "4k")],
    Expected::Rejected(MAX_TOKENS_VARIABLE)
)]
#[case::selection_wrong_type(
    "model_list: []\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: maybe\n",
    &[],
    Expected::Rejected(SELECTION_KEY)
)]
fn loads_settings(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: Expected,
) {
    let loaded = load(source, environment);
    match expected {
        Expected::Rejected(name) => {
            let error = loaded.expect_err("the config is rejected");
            assert!(error.to_string().contains(name), "{error}");
        }
        Expected::Selection(value) => {
            let config = loaded.expect("the config loads");
            assert_eq!(
                config
                    .sections
                    .messages_native_call
                    .use_chat_completions_url_for_anthropic_messages,
                value
            );
        }
        Expected::MaxTokens(value) => {
            let config = loaded.expect("the config loads");
            assert_eq!(config.litellm_settings.default_max_tokens, value);
        }
    }
}

#[test]
fn the_selection_defaults_to_off() {
    assert!(
        !super::Settings::default().use_chat_completions_url_for_anthropic_messages,
        "an absent setting keeps LiteLLM's false default"
    );
}

#[test]
fn an_unknown_key_is_still_reported() {
    let error = load(
        "model_list: []\nlitellm_settings:\n  use_chat_completions_url_for_anthropic_messages: true\n  messages_native_call_vendor_flag: true\n",
        &[],
    )
    .expect_err("the unknown key is reported");
    assert!(
        error
            .to_string()
            .contains("messages_native_call_vendor_flag"),
        "{error}"
    );
}
