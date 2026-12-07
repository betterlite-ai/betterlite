#![cfg(test)]

use std::collections::BTreeMap;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::team_limits::AVAILABLE_TEAMS_PATH;
use crate::sections::team_state::{AvailableTeams, AvailableTeamsDefect, Settings};

fn load_with(source: &str, lookup: BTreeMap<String, String>) -> Settings {
    let config = ConfigLoader { lookup }.load(source).unwrap();
    config.sections.team_state
}

fn failed(source: &str) -> ConfigError {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap_err()
}

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

// the production loader resolves an os.environ/ value in the record before the section reads it
#[test]
fn loads_available_teams() {
    let settings = load_with(
        "\
litellm_settings:
  default_internal_user_params:
    user_role: os.environ/B1208_USER_ROLE
    available_teams:
      - team-alpha
      - team-beta
",
        environment(&[("B1208_USER_ROLE", "internal_user")]),
    );
    assert_eq!(
        settings.available_teams,
        AvailableTeams::Configured(vec!["team-alpha".to_owned(), "team-beta".to_owned()])
    );
}

// an absent key and an absent record both keep the pinned default of None, which returns [] without a user read
#[test]
fn absent_available_teams() {
    let without_key = load_with(
        "litellm_settings:\n  default_internal_user_params:\n    user_role: internal_user\n",
        BTreeMap::new(),
    );
    assert_eq!(without_key.available_teams, AvailableTeams::Absent);
    let without_record = load_with("litellm_settings: {}\n", BTreeMap::new());
    assert_eq!(without_record.available_teams, AvailableTeams::Absent);
    let null_record = load_with(
        "litellm_settings:\n  default_internal_user_params: null\n",
        BTreeMap::new(),
    );
    assert_eq!(null_record.available_teams, AvailableTeams::Absent);
    let null_value = load_with(
        "litellm_settings:\n  default_internal_user_params:\n    available_teams: null\n",
        BTreeMap::new(),
    );
    assert_eq!(null_value.available_teams, AvailableTeams::Absent);
}

// an empty list is a configured value, and a wrong-typed value stays a load success carrying the read error
#[test]
fn empty_available_teams() {
    let settings = load_with(
        "litellm_settings:\n  default_internal_user_params:\n    available_teams: []\n",
        BTreeMap::new(),
    );
    assert_eq!(
        settings.available_teams,
        AvailableTeams::Configured(Vec::new())
    );
    let text = load_with(
        "litellm_settings:\n  default_internal_user_params:\n    available_teams: everywhere\n",
        BTreeMap::new(),
    );
    let AvailableTeams::Invalid(defect) = text.available_teams else {
        panic!("a non-list available_teams carries the typed cause");
    };
    assert_eq!(defect, AvailableTeamsDefect::NotAListOfStrings);
    assert!(defect.to_string().contains(AVAILABLE_TEAMS_PATH));
    let entry = load_with(
        "litellm_settings:\n  default_internal_user_params:\n    available_teams:\n      - team-alpha\n      - 7\n",
        BTreeMap::new(),
    );
    let AvailableTeams::Invalid(entry_defect) = entry.available_teams else {
        panic!("a non-string entry carries the typed cause");
    };
    assert_eq!(entry_defect, AvailableTeamsDefect::NotAListOfStrings);
}

// this section's view must stay visible to the loader's unknown-key rule; a flattened view hid every ignored key
#[test]
fn an_unknown_litellm_settings_key_stays_unsupported() {
    let error = failed("litellm_settings:\n  vendor_flag: true\n");
    let ConfigError::Unsupported { paths } = error else {
        panic!("the unknown key must stay unsupported");
    };
    assert_eq!(paths, ["litellm_settings.vendor_flag".to_owned()]);
}

// a null litellm_settings block takes the defaults through the real parser, as docs/compatibility.md says
#[test]
fn a_null_litellm_settings_block_keeps_the_defaults() {
    let settings = load_with("litellm_settings: null\n", BTreeMap::new());
    assert_eq!(settings.available_teams, AvailableTeams::Absent);
}
