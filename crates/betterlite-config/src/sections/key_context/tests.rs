#![cfg(test)]

use std::collections::BTreeMap;

use super::Settings;
use crate::loader::ConfigLoader;

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.key_context)
        .map_err(|error| error.to_string())
}

#[test]
fn global_budget_id_defaults_none() {
    let absent = settings("model_list: []", &[]).expect("an absent section loads");
    assert_eq!(absent, Settings::default());
    assert_eq!(absent.max_end_user_budget_id, None);
    let null = settings("litellm_settings:\n  max_end_user_budget_id: null", &[])
        .expect("null is the default");
    assert_eq!(null.max_end_user_budget_id, None);
}

#[test]
fn configured_global_budget_id_reaches_lookup() {
    let configured = settings(
        "litellm_settings:\n  max_end_user_budget_id: budget-global",
        &[],
    )
    .expect("the budget loads");
    assert_eq!(
        configured.max_end_user_budget_id.as_deref(),
        Some("budget-global")
    );
    let from_environment = settings(
        "litellm_settings:\n  max_end_user_budget_id: os.environ/END_USER_BUDGET",
        &[("END_USER_BUDGET", "budget-env")],
    )
    .expect("the reference resolves");
    assert_eq!(
        from_environment.max_end_user_budget_id.as_deref(),
        Some("budget-env")
    );
}

#[test]
fn empty_global_budget_id_is_not_none() {
    // a literal "" is the configured value, so the default-budget lookup still runs with an empty id
    let literal = settings("litellm_settings:\n  max_end_user_budget_id: ''", &[])
        .expect("an empty text loads");
    assert_eq!(literal.max_end_user_budget_id.as_deref(), Some(""));
    // an empty environment variable counts as unset instead
    let from_environment = settings(
        "litellm_settings:\n  max_end_user_budget_id: os.environ/END_USER_BUDGET",
        &[("END_USER_BUDGET", "")],
    )
    .expect("an empty reference is unset");
    assert_eq!(from_environment.max_end_user_budget_id, None);
}
