#![cfg(test)]

use super::{Access, Policy};
use crate::loader::ConfigLoader;
use rstest::rstest;
use rust_decimal::Decimal;
use std::collections::BTreeMap;

#[test]
fn loads_browser_session_policy() {
    let source = include_str!("../../fuzz/corpus/config_yaml/sso-browser-session-group.yaml");
    let loader = ConfigLoader {
        lookup: BTreeMap::from([
            (
                "ALLOWED_EMAIL_DOMAINS".to_owned(),
                "x.org, y.org".to_owned(),
            ),
            ("GENERIC_USER_ROLE_ATTRIBUTE".to_owned(), "title".to_owned()),
            ("EXPERIMENTAL_UI_LOGIN".to_owned(), "true".to_owned()),
            ("LITELLM_UI_SESSION_DURATION".to_owned(), "2h".to_owned()),
        ]),
    };
    let config = loader.load(source).unwrap();
    let policy = Policy::load(&config, &loader.lookup).unwrap();
    assert_eq!(policy.domains.unwrap(), ["x.org", " y.org"]);
    assert_eq!(policy.role_attribute, "title");
    assert_eq!(policy.access, Access::Group(Some("engineering".to_owned())));
    assert_eq!(config.sections.password_login.experimental, Some(true));
    assert_eq!(
        config.sections.password_login.auth_header.as_deref(),
        Some("X-Login")
    );
    assert_eq!(
        config.sections.password_login.budget,
        Some(Decimal::from(4_i32))
    );
    assert_eq!(config.sections.ui_session_token.duration, "2h");
}

#[rstest]
#[case::absent("{}", Access::All)]
#[case::null("general_settings: {ui_access_mode: null}", Access::All)]
#[case::admin("general_settings: {ui_access_mode: admin_only}", Access::Admin)]
#[case::text(
    "general_settings: {ui_access_mode: restricted_sso_group}",
    Access::All
)]
#[case::other("general_settings: {ui_access_mode: {type: other}}", Access::All)]
#[case::missing(
    "general_settings: {ui_access_mode: {type: restricted_sso_group}}",
    Access::Group(None)
)]
#[case::reference("general_settings: {ui_access_mode: {type: restricted_sso_group, restricted_sso_group: os.environ/GROUP}}", Access::Group(Some("ops".to_owned())))]
fn loads_browser_session_policy_defaults(#[case] source: &str, #[case] access: Access) {
    let loader = ConfigLoader {
        lookup: BTreeMap::from([
            ("GROUP".to_owned(), "ops".to_owned()),
            ("ALLOWED_EMAIL_DOMAINS".to_owned(), String::new()),
        ]),
    };
    let config = loader.load(source).unwrap();
    let policy = Policy::load(&config, &loader.lookup).unwrap();
    assert_eq!(policy.access, access);
    assert_eq!(policy.domains, None);
    assert_eq!(policy.role_attribute, "role");
    assert_eq!(config.sections.password_login.experimental, None);
    assert_eq!(
        config.sections.password_login.auth_header.as_deref(),
        Some("Authorization")
    );
    assert_eq!(config.sections.password_login.budget, Some(Decimal::ONE));
    assert_eq!(config.sections.ui_session_token.duration, "24h");
}
