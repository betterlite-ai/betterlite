#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;
use rust_decimal::Decimal;
use tempfile::NamedTempFile;
use tracing::subscriber::with_default;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::default_user_teams::{
    DefaultTeam, DefaultTeamRecord, DefaultTeamRole, Settings, TEAMS_PATH, Teams,
};

fn load(source: &str) -> Settings {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap()
    .sections
    .default_user_teams
}

fn load_with(source: &str, lookup: BTreeMap<String, String>) -> Settings {
    ConfigLoader { lookup }
        .load(source)
        .unwrap()
        .sections
        .default_user_teams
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

fn budget(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn id(team_id: &str) -> DefaultTeam {
    DefaultTeam::Id(team_id.to_owned())
}

fn record(team_id: &str) -> DefaultTeamRecord {
    DefaultTeamRecord {
        team_id: team_id.to_owned(),
        max_budget_in_team: None,
        user_role: DefaultTeamRole::User,
    }
}

// litellm.default_internal_user_params defaults to None, so no settings at all leave the teams unset
#[test]
fn settings_absent() {
    assert_eq!(load("").teams, Teams::Absent);
    assert_eq!(load("litellm_settings: {}\n").teams, Teams::Absent);
    assert_eq!(
        load("litellm_settings:\n  default_internal_user_params: null\n").teams,
        Teams::Absent
    );
    let without_key =
        load("litellm_settings:\n  default_internal_user_params:\n    user_role: internal_user\n");
    assert_eq!(without_key.teams, Teams::Absent);
    assert_eq!(without_key.teams.check(), None);
}

// teams null is absent, and an empty list, string or mapping is configured but empty, never None
#[rstest]
#[case::null(
    "litellm_settings:\n  default_internal_user_params:\n    teams: null\n",
    Teams::Absent
)]
#[case::empty_list(
    "litellm_settings:\n  default_internal_user_params:\n    teams: []\n",
    Teams::Configured(Vec::new())
)]
#[case::empty_string(
    "litellm_settings:\n  default_internal_user_params:\n    teams: \"\"\n",
    Teams::Configured(Vec::new())
)]
#[case::empty_mapping(
    "litellm_settings:\n  default_internal_user_params:\n    teams: {}\n",
    Teams::Configured(Vec::new())
)]
fn teams_null_and_empty(#[case] source: &str, #[case] expected: Teams) {
    let settings = load(source);
    assert_eq!(settings.teams, expected);
    match &settings.teams {
        Teams::Absent => assert_eq!(settings.teams.check(), None),
        Teams::Configured(teams) => assert_eq!(settings.teams.check(), Some(teams.as_slice())),
        Teams::Invalid(_) => panic!("a null or empty teams value never logs and drops"),
    }
}

// strings pass through in order, keeping duplicate ids and empty ids exactly as written
#[test]
fn default_team_strings_preserve_duplicates() {
    let settings = load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team-alpha\n      - team-beta\n      - team-alpha\n      - \"\"\n",
    );
    assert_eq!(
        settings.teams,
        Teams::Configured(vec![
            id("team-alpha"),
            id("team-beta"),
            id("team-alpha"),
            id(""),
        ])
    );
    assert_eq!(
        settings.teams.check(),
        Some([id("team-alpha"), id("team-beta"), id("team-alpha"), id(""),].as_slice())
    );
}

// dicts become NewUserRequestTeam records: the budget defaults to None (an explicit 0 is kept), the role only to "user" when absent
#[test]
fn default_team_records_role_and_zero_budget() {
    let lookup = environment(&[("B1226_DEFAULT_TEAM_ID", "team-from-env")]);
    let settings = load_with(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: team-admin\n        user_role: admin\n        max_budget_in_team: 0\n      - team_id: team-plain\n        user_role: user\n      - team_id: team-null-budget\n        max_budget_in_team: null\n      - team_id: os.environ/B1226_DEFAULT_TEAM_ID\n        max_budget_in_team: \"8.25\"\n",
        lookup,
    );
    let Teams::Configured(teams) = settings.teams else {
        panic!("the records must configure the default teams");
    };
    assert_eq!(
        teams,
        vec![
            DefaultTeam::Record(DefaultTeamRecord {
                team_id: "team-admin".to_owned(),
                max_budget_in_team: Some(Decimal::ZERO),
                user_role: DefaultTeamRole::Admin,
            }),
            DefaultTeam::Record(record("team-plain")),
            DefaultTeam::Record(record("team-null-budget")),
            DefaultTeam::Record(DefaultTeamRecord {
                team_id: "team-from-env".to_owned(),
                max_budget_in_team: Some(budget("8.25")),
                user_role: DefaultTeamRole::User,
            }),
        ]
    );
}

// a mixed or unsupported list is logged at ERROR with the teams value and reads as None; no record is validated on the way
#[test]
fn mixed_entries_error_and_drop() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let settings = load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team-alpha\n      - team_id: team-beta\n",
    );
    let checked = with_default(subscriber, || settings.teams.check());
    assert_eq!(checked, None);
    let output = fs::read_to_string(log.path()).unwrap();
    assert!(output.contains("Invalid team type in default internal user params"));
    assert!(output.contains("team-alpha"));
    assert!(output.contains("team-beta"));
    let malformed_first = load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: null\n      - 5\n",
    );
    assert!(matches!(
        malformed_first.teams,
        Teams::Invalid(JsonData::Array(_))
    ));
    let scalars = load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - 1\n      - true\n",
    );
    assert!(matches!(scalars.teams, Teams::Invalid(_)));
}

// homogeneous dicts build records, so a bad team_id or role fails the load instead of being dropped
#[rstest]
#[case::null_team_id(
    "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: null\n",
    "teams[0].team_id"
)]
#[case::missing_team_id(
    "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - user_role: admin\n",
    "teams[0].team_id"
)]
#[case::integer_team_id(
    "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: 5\n",
    "teams[0].team_id"
)]
#[case::null_role(
    "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: team-a\n        user_role: null\n",
    "teams[0].user_role"
)]
#[case::unknown_role(
    "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: team-a\n        user_role: viewer\n",
    "teams[0].user_role"
)]
#[case::budget_not_a_number(
    "litellm_settings:\n  default_internal_user_params:\n    teams:\n      - team_id: team-a\n        max_budget_in_team: not-a-number\n",
    "teams[0].max_budget_in_team"
)]
fn malformed_record_fails(#[case] source: &str, #[case] field: &str) {
    let error = failed(source);
    let message = error.to_string();
    assert!(message.contains(TEAMS_PATH), "{message}");
    assert!(message.contains(field), "{message}");
}

// the source iterates teams without checking it is a list: a string yields characters and a mapping yields its keys
#[test]
fn string_and_mapping_iteration() {
    let text = load("litellm_settings:\n  default_internal_user_params:\n    teams: abc\n");
    assert_eq!(
        text.teams,
        Teams::Configured(vec![id("a"), id("b"), id("c")])
    );
    let mapping = load(
        "litellm_settings:\n  default_internal_user_params:\n    teams:\n      team-b: [1, 2]\n      team-a: ignored\n",
    );
    // the shared record keeps object keys sorted, so a mapping iterates in sorted order
    assert_eq!(
        mapping.teams,
        Teams::Configured(vec![id("team-a"), id("team-b")])
    );
}

// a noniterable teams value raises TypeError in the source, so the config load fails instead of dropping it
#[rstest]
#[case::integer("5")]
#[case::boolean("true")]
#[case::float("1.5")]
fn noniterable_teams_fails(#[case] value: &str) {
    let error = failed(&format!(
        "litellm_settings:\n  default_internal_user_params:\n    teams: {value}\n"
    ));
    let message = error.to_string();
    assert!(message.contains(TEAMS_PATH), "{message}");
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/default-user-teams-*")] path: PathBuf,
) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup = environment(&[
        ("B1226_DEFAULT_TEAM_ID", "team-from-env"),
        ("B1226_DEFAULT_USER_ROLE", "internal_user"),
    ]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    let settings = config.sections.default_user_teams;
    let Teams::Configured(teams) = settings.teams else {
        panic!("the seed configures default teams");
    };
    assert_eq!(
        teams,
        vec![
            DefaultTeam::Record(DefaultTeamRecord {
                team_id: "team-alpha".to_owned(),
                max_budget_in_team: Some(budget("25.5")),
                user_role: DefaultTeamRole::Admin,
            }),
            DefaultTeam::Record(DefaultTeamRecord {
                team_id: "team-from-env".to_owned(),
                max_budget_in_team: Some(Decimal::ZERO),
                user_role: DefaultTeamRole::User,
            }),
        ]
    );
    let params = config
        .sections
        .auth_user_lookup
        .default_internal_user_params
        .expect("the default user params are configured");
    assert_eq!(
        params.values.get("user_role"),
        Some(&JsonData::String("internal_user".to_owned()))
    );
}
