#![cfg(test)]

use std::collections::BTreeMap;

use super::Settings;
use crate::loader::ConfigLoader;
use crate::types::Config;

fn load(source: &str, variables: &[(&str, &str)]) -> Config {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .expect("the config loads")
}

fn settings(source: &str, variables: &[(&str, &str)]) -> Settings {
    load(source, variables).sections.auth_cached_sessions
}

fn ui_login(value: &str) -> Settings {
    settings("model_list: []", &[("EXPERIMENTAL_UI_LOGIN", value)])
}

#[test]
fn ui_login_absent_attempts() {
    let absent = settings("model_list: []", &[]);
    assert_eq!(absent.experimental_ui_login, None);
    assert!(!matches!(absent.experimental_ui_login, Some(false)));
}

#[test]
fn ui_login_false_skips() {
    let disabled = ui_login("false");
    assert_eq!(disabled.experimental_ui_login, Some(false));
    assert!(matches!(disabled.experimental_ui_login, Some(false)));
}

#[test]
fn ui_login_true_attempts() {
    let enabled = ui_login("true");
    assert_eq!(enabled.experimental_ui_login, Some(true));
    assert!(!matches!(enabled.experimental_ui_login, Some(false)));
}

#[test]
fn ui_login_secret_bool_conversion() {
    // get_secret_bool trims and folds case before reading true or false
    assert_eq!(ui_login(" TRUE ").experimental_ui_login, Some(true));
    assert_eq!(ui_login("False").experimental_ui_login, Some(false));
    // any other text is unset, and an unset value still attempts decryption
    let unknown = ui_login("yes");
    assert_eq!(unknown.experimental_ui_login, None);
    assert!(!matches!(unknown.experimental_ui_login, Some(false)));
    assert_eq!(ui_login("1").experimental_ui_login, None);
    assert_eq!(ui_login("").experimental_ui_login, None);
}

#[test]
fn default_budget_id_loads() {
    // the cached-session slot passes this typed value as its default end-user budget
    let configured = load(
        "litellm_settings:\n  max_end_user_budget_id: budget-global",
        &[],
    );
    assert_eq!(
        configured
            .sections
            .auth_end_users
            .max_end_user_budget_id
            .as_deref(),
        Some("budget-global")
    );
    // an os.environ reference resolves through the same production loader
    let referenced = load(
        "litellm_settings:\n  max_end_user_budget_id: os.environ/END_USER_BUDGET",
        &[("END_USER_BUDGET", "budget-env")],
    );
    assert_eq!(
        referenced
            .sections
            .auth_end_users
            .max_end_user_budget_id
            .as_deref(),
        Some("budget-env")
    );
    // the pinned default is no default budget row at all
    let absent = load("model_list: []", &[]);
    assert_eq!(absent.sections.auth_end_users.max_end_user_budget_id, None);
}
