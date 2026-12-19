#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::tls::VerifySetting;
use crate::types::Config;

fn loaded(environment: &[(&str, &str)], source: &str) -> Result<Config, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(source)
}

enum Loaded {
    Settings {
        allow_client_side_credentials: bool,
        default_max_tokens: i64,
        tls_verification_disabled: bool,
    },
    Rejected,
}

#[rstest]
#[case::unset_defaults("", &[], Loaded::Settings {
    allow_client_side_credentials: false,
    default_max_tokens: 4096,
    tls_verification_disabled: false,
})]
#[case::allow_true(
    "general_settings: {allow_client_side_credentials: true}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: true,
        default_max_tokens: 4096,
        tls_verification_disabled: false,
    }
)]
#[case::allow_false(
    "general_settings: {allow_client_side_credentials: false}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        default_max_tokens: 4096,
        tls_verification_disabled: false,
    }
)]
#[case::allow_string_is_not_the_literal_true(
    "general_settings: {allow_client_side_credentials: 'true'}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        default_max_tokens: 4096,
        tls_verification_disabled: false,
    }
)]
#[case::allow_null_takes_the_default(
    "general_settings: {allow_client_side_credentials: null}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        default_max_tokens: 4096,
        tls_verification_disabled: false,
    }
)]
#[case::default_max_tokens_environment_override(
    "",
    &[("DEFAULT_MAX_TOKENS", "2048")],
    Loaded::Settings {
        allow_client_side_credentials: false,
        default_max_tokens: 2048,
        tls_verification_disabled: false,
    }
)]
#[case::default_max_tokens_empty_environment(
    "",
    &[("DEFAULT_MAX_TOKENS", "")],
    Loaded::Settings {
        allow_client_side_credentials: false,
        default_max_tokens: 4096,
        tls_verification_disabled: false,
    }
)]
#[case::default_max_tokens_environment_variables_table(
    "environment_variables:\n  DEFAULT_MAX_TOKENS: \"3072\"\n",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        default_max_tokens: 4096,
        tls_verification_disabled: false,
    }
)]
#[case::ssl_verify_false_disables_tls_verification(
    "litellm_settings: {ssl_verify: false}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        default_max_tokens: 4096,
        tls_verification_disabled: true,
    }
)]
#[case::invalid_default_max_tokens_is_rejected(
    "",
    &[("DEFAULT_MAX_TOKENS", "4k")],
    Loaded::Rejected
)]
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
        Loaded::Settings {
            allow_client_side_credentials,
            default_max_tokens,
            tls_verification_disabled,
        } => {
            let config = result.expect("the advisor reads only known keys");
            assert_eq!(
                config
                    .sections
                    .request_body_safety
                    .allow_client_side_credentials,
                allow_client_side_credentials
            );
            assert_eq!(
                config.litellm_settings.default_max_tokens,
                default_max_tokens
            );
            assert_eq!(
                config.litellm_settings.ssl_verify == Some(VerifySetting::Bool(false)),
                tls_verification_disabled
            );
        }
    }
}

// every messages-advisor seed loads through B002's decoder with an injected environment
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/messages-advisor-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([("DEFAULT_MAX_TOKENS".to_owned(), "2048".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert_eq!(config.litellm_settings.default_max_tokens, 2048);
}
