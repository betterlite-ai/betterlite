#![cfg(test)]

use crate::loader::{ConfigError, ConfigLoader};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret;
use std::collections::BTreeMap;

#[rstest]
#[case::absent(None, "admin", None, "default_user_id", false)]
#[case::empty(Some(""), "", Some(""), "", true)]
#[case::configured(Some("alice"), "alice", Some("alice"), "alice", true)]
fn credential_empty_precedence(
    #[case] value: Option<&str>,
    #[case] username: &str,
    #[case] password: Option<&str>,
    #[case] owner: &str,
    #[case] database: bool,
) {
    let lookup = value.map_or_else(BTreeMap::new, |text| {
        [
            "UI_USERNAME",
            "UI_PASSWORD",
            "PROXY_ADMIN_ID",
            "DATABASE_URL",
        ]
        .map(|key| (key.to_owned(), text.to_owned()))
        .into_iter()
        .collect()
    });
    let settings = ConfigLoader { lookup }
        .load("")
        .unwrap()
        .sections
        .password_login;
    assert_eq!(settings.username, username);
    assert_eq!(
        settings.password.as_ref().map(ExposeSecret::expose_secret),
        password
    );
    assert_eq!(settings.admin_id, owner);
    assert_eq!(settings.database_configured, database);
}

#[rstest]
#[case::enabled(" TRUE ", Some(true))]
#[case::disabled("FALSE", Some(false))]
#[case::unknown("yes", None)]
#[case::empty("", None)]
fn experimental_boolean_values(#[case] value: &str, #[case] expected: Option<bool>) {
    let lookup = BTreeMap::from([("EXPERIMENTAL_UI_LOGIN".to_owned(), value.to_owned())]);
    let settings = ConfigLoader { lookup }
        .load("")
        .unwrap()
        .sections
        .password_login;
    assert_eq!(settings.experimental, expected);
}

#[rstest]
#[case::default("{}", Some(Decimal::ONE))]
#[case::zero("litellm_settings: {max_ui_session_budget: 0}", Some(Decimal::ZERO))]
#[case::null("litellm_settings: {max_ui_session_budget: null}", None)]
#[case::decimal(
    "litellm_settings: {max_ui_session_budget: 2.25}",
    Some(Decimal::new(225, 2))
)]
fn session_budget(#[case] yaml: &str, #[case] expected: Option<Decimal>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    assert_eq!(config.sections.password_login.budget, expected);
}

#[rstest]
#[case::default("{}", Some("Authorization"))]
#[case::null("general_settings: {litellm_key_header_name: null}", None)]
#[case::empty("general_settings: {litellm_key_header_name: ''}", Some(""))]
#[case::custom("general_settings: {litellm_key_header_name: X-Key}", Some("X-Key"))]
#[case::empty_general("general_settings: {}", Some("Authorization"))]
fn ui_projection_settings(#[case] yaml: &str, #[case] expected: Option<&str>) {
    let settings = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap()
    .sections
    .password_login;
    assert_eq!(settings.auth_header.as_deref(), expected);
}

#[rstest]
#[case::root("unknown_login_key: true", "unknown_login_key")]
#[case::general(
    "general_settings: {unknown_login_key: true}",
    "general_settings.unknown_login_key"
)]
#[case::budget_sibling(
    "litellm_settings: {max_ui_session_budget: 2.25, vendor_flag: true}",
    "litellm_settings.vendor_flag"
)]
#[case::deployment(
    "model_list: [{model_name: only, litellm_params: {model: openai/gpt-4o, max_agentic_loop: 5}}]",
    "model_list.0.litellm_params.max_agentic_loop"
)]
fn unknown_keys_remain_unsupported(#[case] yaml: &str, #[case] path: &str) {
    let error = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap_err();
    let ConfigError::Unsupported { paths } = error else {
        panic!("expected an unsupported configuration key")
    };
    assert_eq!(paths, [path]);
}
