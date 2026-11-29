#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_env::EnvError;
use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::ui_discovery::Settings;

fn load(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(ConfigLoader { lookup }.load(source)?.sections.ui_discovery)
}

fn flags(settings: &Settings) -> [bool; 3] {
    [
        settings.auto_redirect_ui_login_to_sso.0,
        settings.admin_ui_disabled.0,
        settings.mcp_stdio_enabled.0,
    ]
}

#[test]
fn defaults_are_false() {
    let settings = load("{}", &[]).unwrap();
    assert_eq!(flags(&settings), [false, false, false]);
}

#[rstest]
#[case::auto_redirect_true("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "true", [true, false, false])]
#[case::auto_redirect_false("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "false", [false, false, false])]
#[case::auto_redirect_empty("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "", [false, false, false])]
#[case::auto_redirect_upper_case("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "TRUE", [true, false, false])]
#[case::admin_ui_true("DISABLE_ADMIN_UI", "true", [false, true, false])]
#[case::admin_ui_false("DISABLE_ADMIN_UI", "false", [false, false, false])]
#[case::admin_ui_empty("DISABLE_ADMIN_UI", "", [false, false, false])]
#[case::mcp_stdio_true("LITELLM_ENABLE_MCP_STDIO", "true", [false, false, true])]
#[case::mcp_stdio_false("LITELLM_ENABLE_MCP_STDIO", "false", [false, false, false])]
#[case::mcp_stdio_empty("LITELLM_ENABLE_MCP_STDIO", "", [false, false, false])]
fn environment_flags(#[case] name: &str, #[case] text: &str, #[case] expected: [bool; 3]) {
    let settings = load("{}", &[(name, text)]).unwrap();
    assert_eq!(flags(&settings), expected);
}

#[rstest]
#[case::true_key("general_settings: {auto_redirect_ui_login_to_sso: true}", true)]
#[case::false_key("general_settings: {auto_redirect_ui_login_to_sso: false}", false)]
#[case::absent_key("{}", false)]
#[case::null_key("general_settings: {auto_redirect_ui_login_to_sso: null}", false)]
#[case::string_key("general_settings: {auto_redirect_ui_login_to_sso: \"true\"}", false)]
fn general_settings_key(#[case] source: &str, #[case] enabled: bool) {
    let settings = load(source, &[]).unwrap();
    assert_eq!(settings.auto_redirect_ui_login_to_sso.0, enabled);
}

#[rstest]
#[case::environment_only(&[("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "true")], "{}", true)]
#[case::key_only(
    &[],
    "general_settings: {auto_redirect_ui_login_to_sso: true}",
    true
)]
#[case::environment_true_key_false(
    &[("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "true")],
    "general_settings: {auto_redirect_ui_login_to_sso: false}",
    true
)]
#[case::environment_false_key_true(
    &[("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "false")],
    "general_settings: {auto_redirect_ui_login_to_sso: true}",
    true
)]
#[case::both_false(
    &[("AUTO_REDIRECT_UI_LOGIN_TO_SSO", "false")],
    "general_settings: {auto_redirect_ui_login_to_sso: false}",
    false
)]
fn auto_redirect_either_source(
    #[case] environment: &[(&str, &str)],
    #[case] source: &str,
    #[case] enabled: bool,
) {
    let settings = load(source, environment).unwrap();
    assert_eq!(settings.auto_redirect_ui_login_to_sso.0, enabled);
}

#[rstest]
#[case::auto_redirect("AUTO_REDIRECT_UI_LOGIN_TO_SSO")]
#[case::admin_ui("DISABLE_ADMIN_UI")]
#[case::mcp_stdio("LITELLM_ENABLE_MCP_STDIO")]
fn invalid_bool_names_the_variable(#[case] name: &str) {
    let error = load("{}", &[(name, "maybe")]).unwrap_err();
    assert!(matches!(
        error,
        ConfigError::Environment {
            source: EnvError::Bool { name: reported }
        } if reported == name
    ));
}
