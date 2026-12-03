use std::collections::BTreeMap;

use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::types::Config;
use rstest::rstest;

use super::super::settings::AdvisorSettings;

fn load_config(environment: &[(&str, &str)], source: &str) -> Result<Config, ConfigError> {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(source)
}

enum Loaded {
    Settings {
        allow_client_side_credentials: bool,
        tls_verification_disabled: bool,
        user_url_validation: bool,
        default_max_tokens: i64,
    },
    Rejected,
}

#[rstest]
#[case::unset_defaults("", &[], Loaded::Settings {
    allow_client_side_credentials: false,
    tls_verification_disabled: false,
    user_url_validation: true,
    default_max_tokens: 4096,
})]
#[case::allow_true(
    "general_settings: {allow_client_side_credentials: true}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: true,
        tls_verification_disabled: false,
        user_url_validation: true,
        default_max_tokens: 4096,
    }
)]
#[case::allow_false(
    "general_settings: {allow_client_side_credentials: false}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        tls_verification_disabled: false,
        user_url_validation: true,
        default_max_tokens: 4096,
    }
)]
#[case::allow_string_is_not_the_literal_true(
    "general_settings: {allow_client_side_credentials: 'true'}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        tls_verification_disabled: false,
        user_url_validation: true,
        default_max_tokens: 4096,
    }
)]
#[case::allow_null_takes_the_default(
    "general_settings: {allow_client_side_credentials: null}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        tls_verification_disabled: false,
        user_url_validation: true,
        default_max_tokens: 4096,
    }
)]
#[case::default_max_tokens_environment_override(
    "",
    &[("DEFAULT_MAX_TOKENS", "2048")],
    Loaded::Settings {
        allow_client_side_credentials: false,
        tls_verification_disabled: false,
        user_url_validation: true,
        default_max_tokens: 2048,
    }
)]
#[case::default_max_tokens_empty_environment(
    "",
    &[("DEFAULT_MAX_TOKENS", "")],
    Loaded::Settings {
        allow_client_side_credentials: false,
        tls_verification_disabled: false,
        user_url_validation: true,
        default_max_tokens: 4096,
    }
)]
#[case::default_max_tokens_environment_variables_table(
    "environment_variables:\n  DEFAULT_MAX_TOKENS: \"3072\"\n",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        tls_verification_disabled: false,
        user_url_validation: true,
        default_max_tokens: 4096,
    }
)]
#[case::ssl_verify_false_disables_tls_verification(
    "litellm_settings: {ssl_verify: false}",
    &[],
    Loaded::Settings {
        allow_client_side_credentials: false,
        tls_verification_disabled: true,
        user_url_validation: true,
        default_max_tokens: 4096,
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
    let loaded = load_config(environment, source);
    match expected {
        Loaded::Rejected => {
            let Err(error) = loaded else {
                panic!("a value that is not an integer fails the load")
            };
            assert!(error.to_string().contains("DEFAULT_MAX_TOKENS"), "{error}");
        }
        Loaded::Settings {
            allow_client_side_credentials,
            tls_verification_disabled,
            user_url_validation,
            default_max_tokens,
        } => {
            let config = loaded.expect("both keys are supported");
            let settings = AdvisorSettings::from_config(&config);
            assert_eq!(
                settings.allow_client_side_credentials,
                allow_client_side_credentials
            );
            assert_eq!(
                settings.tls_verification_disabled.0,
                tls_verification_disabled
            );
            assert_eq!(settings.user_url_validation, user_url_validation);
            assert_eq!(
                config.litellm_settings.default_max_tokens,
                default_max_tokens
            );
        }
    }
}
