#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_auth::auth_user_lookup::lookup::UserDefaultsSource as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::default_user_teams::{DefaultTeam, Teams};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;

use super::CreationDefaults;
use crate::routes::tests::state_for;

const CONFIGURED: &str = "litellm_settings:
  default_internal_user_params:
    user_alias: configured
    available_teams: [configured-team]
    teams: [configured-default]
  default_team_params:
    max_budget: 3
";

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIGURED)
    .unwrap()
}

fn stored(raw: &str) -> JsonValue {
    serde_json::from_str(raw).unwrap()
}

fn alias(defaults: &CreationDefaults) -> Option<JsonData> {
    defaults
        .users()
        .params
        .and_then(|params| params.values.get("user_alias").cloned())
}

#[test]
fn creation_defaults_start_from_the_config_file() {
    let config = config();
    let state = state_for(&config);
    let defaults = CreationDefaults::new(&config, &state.shared);
    let users = defaults.users();
    assert_eq!(
        users.params,
        config
            .sections
            .auth_user_lookup
            .default_internal_user_params
    );
    assert_eq!(
        users.available_teams,
        AvailableTeams::Configured(vec!["configured-team".to_owned()])
    );
    assert_eq!(
        users.teams.teams,
        Teams::Configured(vec![DefaultTeam::Id("configured-default".to_owned())])
    );
    assert_eq!(defaults.defaults(), users.params);
    assert_eq!(
        defaults.team_params().and_then(|params| params.max_budget),
        Some(Decimal::from(3_i32))
    );
}

// a stored litellm_settings row replaces the defaults and both views of them on the next read
#[test]
fn creation_defaults_read_the_stored_user_defaults() {
    let config = config();
    let state = state_for(&config);
    let defaults = CreationDefaults::new(&config, &state.shared);
    state.shared.config_sync.runtime_overrides.set(
        "default_internal_user_params",
        stored(r#"{"user_alias": "stored", "available_teams": ["stored-team"], "teams": ["stored-default"]}"#),
    );
    let users = defaults.users();
    assert_eq!(
        alias(&defaults),
        Some(JsonData::String("stored".to_owned()))
    );
    assert_eq!(
        users.available_teams,
        AvailableTeams::Configured(vec!["stored-team".to_owned()])
    );
    assert_eq!(
        users.teams.teams,
        Teams::Configured(vec![DefaultTeam::Id("stored-default".to_owned())])
    );
    assert_eq!(defaults.defaults(), users.params);
}

// one stored value feeds all three views, so a teams value check_if_default_team_set cannot iterate keeps all three
#[test]
fn creation_defaults_keep_all_three_views_when_one_refuses() {
    let config = config();
    let state = state_for(&config);
    let defaults = CreationDefaults::new(&config, &state.shared);
    state.shared.config_sync.runtime_overrides.set(
        "default_internal_user_params",
        stored(r#"{"user_alias": "stored", "available_teams": ["stored-team"], "teams": 5}"#),
    );
    let users = defaults.users();
    assert_eq!(
        alias(&defaults),
        Some(JsonData::String("configured".to_owned()))
    );
    assert_eq!(
        users.available_teams,
        AvailableTeams::Configured(vec!["configured-team".to_owned()])
    );
    assert_eq!(
        users.teams.teams,
        Teams::Configured(vec![DefaultTeam::Id("configured-default".to_owned())])
    );
}

#[test]
fn creation_defaults_read_the_stored_team_params() {
    let config = config();
    let state = state_for(&config);
    let defaults = CreationDefaults::new(&config, &state.shared);
    let overrides = &state.shared.config_sync.runtime_overrides;
    overrides.set("default_team_params", stored(r#"{"max_budget": 9}"#));
    assert_eq!(
        defaults.team_params().and_then(|params| params.max_budget),
        Some(Decimal::from(9_i32))
    );
    overrides.set("default_team_params", stored("[1]"));
    assert_eq!(
        defaults.team_params().and_then(|params| params.max_budget),
        Some(Decimal::from(3_i32))
    );
}

// with no config defaults and no stored row every read answers nothing
#[test]
fn creation_defaults_without_settings_answer_nothing() {
    let defaults = CreationDefaults::default();
    let users = defaults.users();
    assert!(users.params.is_none());
    assert_eq!(users.available_teams, AvailableTeams::Absent);
    assert_eq!(users.teams.teams, Teams::Absent);
    assert!(defaults.defaults().is_none());
    assert!(defaults.team_params().is_none());
}
