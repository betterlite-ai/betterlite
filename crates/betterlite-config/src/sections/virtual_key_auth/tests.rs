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
#[case::absent("{}", false)]
#[case::null("general_settings:\n  allow_user_auth: null", false)]
#[case::off("general_settings:\n  allow_user_auth: false", false)]
#[case::on("general_settings:\n  allow_user_auth: true", true)]
fn allow_user_auth_default_false_exact_true(#[case] source: &str, #[case] expected: bool) {
    assert_eq!(
        load(source).sections.virtual_key_auth.allow_user_auth,
        expected
    );
}

#[test]
fn header_name_default_none() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    assert!(
        loader
            .load("{}")
            .unwrap()
            .sections
            .auth_headers
            .custom_key_header_name
            .is_none()
    );
    assert_eq!(
        loader
            .load("general_settings:\n  litellm_key_header_name: custom")
            .unwrap()
            .sections
            .auth_headers
            .custom_key_header_name
            .as_deref(),
        Some("custom")
    );
}

#[rstest]
#[case::absent("{}", false)]
#[case::null("litellm_settings:\n  enable_post_custom_auth_checks: null", false)]
#[case::off("litellm_settings:\n  enable_post_custom_auth_checks: false", false)]
#[case::on("litellm_settings:\n  enable_post_custom_auth_checks: true", true)]
fn post_checks_default_false(#[case] source: &str, #[case] expected: bool) {
    assert_eq!(load(source).sections.virtual_key_auth.post_checks, expected);
}

#[rstest]
#[case::named("general_settings:\n  custom_auth: example.auth")]
#[case::before_environment(include_str!("../../../tests/fixtures/litellm/pass_through_config.yaml"))]
fn uninstalled_backend_rejected(#[case] source: &str) {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("uninstalled hooks must fail before resolving unrelated environment settings");
    };
    assert_eq!(paths, vec!["general_settings.custom_auth".to_owned()]);
}

#[rstest]
#[case::disabled(false)]
#[case::enabled(true)]
fn flags_resolve_environment(#[case] enabled: bool) {
    let configured = ConfigLoader {
        lookup: BTreeMap::from([("B052_AUTH_FLAG".to_owned(), enabled.to_string())]),
    }
    .load("general_settings:\n  allow_user_auth: os.environ/B052_AUTH_FLAG\nlitellm_settings:\n  enable_post_custom_auth_checks: os.environ/B052_AUTH_FLAG")
    .unwrap();
    assert_eq!(
        configured.sections.virtual_key_auth.allow_user_auth,
        enabled
    );
    assert_eq!(configured.sections.virtual_key_auth.post_checks, enabled);
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/virtual-key-auth-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let settings = load(&source).sections.virtual_key_auth;
    assert!(settings.allow_user_auth);
    assert!(settings.post_checks);
}
