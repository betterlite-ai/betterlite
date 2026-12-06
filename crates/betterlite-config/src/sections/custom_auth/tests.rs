#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::types::Config;

fn load(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
}

#[rstest]
#[case::absent("{}")]
#[case::null("general_settings:\n  custom_auth: null")]
fn callable_settings_default_none(#[case] source: &str) {
    assert_eq!(load(source).sections.custom_auth.callable, None);
}

#[test]
fn configured_hook_must_load() {
    let source = "general_settings:\n  custom_auth: custom_auth_basic.user_api_key_auth";
    assert_eq!(
        load(source).sections.custom_auth.callable.as_deref(),
        Some("custom_auth_basic.user_api_key_auth")
    );
}

#[rstest]
#[case::both_absent("{}", false, false)]
#[case::post_only(
    "litellm_settings:\n  enable_post_custom_auth_checks: true",
    true,
    false
)]
#[case::common_only(
    "general_settings:\n  custom_auth_run_common_checks: true",
    false,
    true
)]
#[case::both(
    "general_settings:\n  custom_auth_run_common_checks: true\nlitellm_settings:\n  enable_post_custom_auth_checks: true",
    true,
    true
)]
fn post_and_common_flags_independent_defaults_false(
    #[case] source: &str,
    #[case] post_checks: bool,
    #[case] run_common_checks: bool,
) {
    let config = load(source);
    assert_eq!(config.sections.virtual_key_auth.post_checks, post_checks);
    assert_eq!(
        config.sections.custom_auth.run_common_checks,
        run_common_checks
    );
}

#[rstest]
#[case::words("general_settings:\n  custom_auth_run_common_checks: maybe")]
#[case::quoted_bool("general_settings:\n  custom_auth_run_common_checks: \"true\"")]
fn invalid_bool_rejected(#[case] source: &str) {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap_err();
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("a boolean setting must reject text that is not an environment reference");
    };
    assert_eq!(path, "general_settings.custom_auth_run_common_checks");
}

#[test]
fn environment_flag_reads_the_reference() {
    let source = "general_settings:\n  custom_auth_run_common_checks: os.environ/CUSTOM_AUTH_RUN_COMMON_CHECKS";
    let enabled = ConfigLoader {
        lookup: BTreeMap::from([(
            "CUSTOM_AUTH_RUN_COMMON_CHECKS".to_owned(),
            "true".to_owned(),
        )]),
    }
    .load(source)
    .unwrap();
    assert!(enabled.sections.custom_auth.run_common_checks);
    let disabled = ConfigLoader {
        lookup: BTreeMap::from([(
            "CUSTOM_AUTH_RUN_COMMON_CHECKS".to_owned(),
            "false".to_owned(),
        )]),
    }
    .load(source)
    .unwrap();
    assert!(!disabled.sections.custom_auth.run_common_checks);
    let unset = ConfigLoader {
        lookup: BTreeMap::from([("CUSTOM_AUTH_RUN_COMMON_CHECKS".to_owned(), String::new())]),
    }
    .load(source)
    .unwrap();
    assert!(!unset.sections.custom_auth.run_common_checks);
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/custom-auth-*")] path: PathBuf) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let settings = load(&source).sections.custom_auth;
    assert_eq!(
        settings.callable.as_deref(),
        Some("custom_auth_example.user_api_key_auth")
    );
    assert!(settings.run_common_checks);
}
