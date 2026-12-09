#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the default precedence reads as one sequence of assertions"
)]

use std::collections::BTreeMap;

use rust_decimal::Decimal;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::team_create::{
    SETTINGS_PATH, Settings, TeamDefaultSettings, effective_max_budget,
};
use crate::types::Config;

fn loaded(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap()
}

fn loaded_with(source: &str, lookup: BTreeMap<String, String>) -> Config {
    ConfigLoader { lookup }.load(source).unwrap()
}

fn failed(source: &str) -> ConfigError {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap_err()
}

fn money(text: &str) -> Decimal {
    text.parse::<Decimal>().unwrap()
}

#[test]
fn team_defaults_precedence() {
    let config = loaded(
        "\
litellm_settings:
  default_team_params:
    max_budget: 25.5
  default_team_settings:
    - team_id: legacy-team
      max_budget: 99
",
    );
    let params = config.sections.team_limits.default_team_params.as_ref();
    let legacy = &config.sections.team_create;
    assert_eq!(effective_max_budget(params, legacy), Some(money("25.5")));

    let legacy_only = loaded(
        "\
litellm_settings:
  default_team_settings:
    - team_id: legacy-team
      max_budget: 99
",
    );
    assert_eq!(
        effective_max_budget(
            legacy_only
                .sections
                .team_limits
                .default_team_params
                .as_ref(),
            &legacy_only.sections.team_create
        ),
        Some(money("99"))
    );

    // an empty parameter mapping leaves the legacy list in charge
    let no_params = loaded(
        "\
litellm_settings:
  default_team_params: {}
  default_team_settings:
    - team_id: legacy-team
      max_budget: 99
",
    );
    assert_eq!(
        effective_max_budget(
            no_params.sections.team_limits.default_team_params.as_ref(),
            &no_params.sections.team_create
        ),
        Some(money("99"))
    );

    let neither = loaded("litellm_settings: {}\n");
    assert_eq!(
        effective_max_budget(
            neither.sections.team_limits.default_team_params.as_ref(),
            &neither.sections.team_create
        ),
        None
    );
}

#[test]
fn explicit_null_budget_duration() {
    let config = loaded(
        "\
litellm_settings:
  default_team_params:
    max_budget: 10
    budget_duration: null
",
    );
    let params = config
        .sections
        .team_limits
        .default_team_params
        .as_ref()
        .unwrap();
    assert_eq!(params.budget_duration, None);
    assert_eq!(params.max_budget, Some(money("10")));

    // a written duration still loads, so the default applies when the request omits it
    let written = loaded(
        "\
litellm_settings:
  default_team_params:
    budget_duration: 30d
",
    );
    let written_params = written
        .sections
        .team_limits
        .default_team_params
        .as_ref()
        .unwrap();
    assert_eq!(written_params.budget_duration.as_deref(), Some("30d"));
}

#[test]
fn ignored_legacy_defaults() {
    // only max_budget travels from the legacy list; every other entry key is ignored
    let config = loaded(
        "\
litellm_settings:
  default_team_settings:
    - team_id: first-team
      team_alias: ignored-alias
      tpm_limit: 10
      max_budget: 5
",
    );
    assert_eq!(
        settings_of(&config),
        Settings {
            default_team_settings: vec![TeamDefaultSettings {
                team_id: "first-team".to_owned(),
                max_budget: Some(money("5")),
            }],
        }
    );

    // an entry without max_budget contributes nothing, and only the first entry is read
    let no_amount = loaded(
        "\
litellm_settings:
  default_team_settings:
    - team_id: first-team
    - team_id: second-team
      max_budget: 7
",
    );
    assert_eq!(
        effective_max_budget(
            no_amount.sections.team_limits.default_team_params.as_ref(),
            &no_amount.sections.team_create
        ),
        None
    );

    let empty = loaded("litellm_settings:\n  default_team_settings: []\n");
    assert_eq!(empty.sections.team_create, Settings::default());
    assert_eq!(
        effective_max_budget(
            empty.sections.team_limits.default_team_params.as_ref(),
            &empty.sections.team_create
        ),
        None
    );

    let absent = loaded("litellm_settings: {}\n");
    assert_eq!(absent.sections.team_create, Settings::default());
}

fn settings_of(config: &Config) -> Settings {
    config.sections.team_create.clone()
}

#[test]
fn creator_admin_opt_out() {
    let disabled = loaded(
        "\
general_settings:
  disable_auto_add_proxy_admin_to_teams: true
",
    );
    assert!(disabled.sections.team_limits.disable_admin_auto_add);

    let default = loaded("general_settings: {}\n");
    assert!(!default.sections.team_limits.disable_admin_auto_add);

    // only the literal boolean disables the proxy admin
    let lookalike = loaded(
        "\
general_settings:
  disable_auto_add_proxy_admin_to_teams: 1
",
    );
    assert!(!lookalike.sections.team_limits.disable_admin_auto_add);
}

#[test]
fn audit_setting_precedence() {
    let explicit = loaded(
        "\
litellm_settings:
  store_audit_logs: false
",
    );
    assert!(
        !explicit
            .sections
            .audit_events
            .is_audit_logging_enabled(None)
    );

    let mut lookup = BTreeMap::new();
    lookup.insert("LITELLM_STORE_AUDIT_LOGS".to_owned(), "true".to_owned());
    let from_env = loaded_with("litellm_settings: {}\n", lookup.clone());
    assert!(
        from_env
            .sections
            .audit_events
            .is_audit_logging_enabled(None)
    );

    let explicit_wins = loaded_with(
        "\
litellm_settings:
  store_audit_logs: false
",
        lookup,
    );
    assert!(
        !explicit_wins
            .sections
            .audit_events
            .is_audit_logging_enabled(None)
    );

    // the source default is on when neither the setting nor the environment says otherwise
    let default = loaded("litellm_settings: {}\n");
    assert!(default.sections.audit_events.is_audit_logging_enabled(None));
}

#[test]
fn legacy_entry_without_team_id_is_rejected() {
    let error = failed(
        "\
litellm_settings:
  default_team_settings:
    - max_budget: 5
",
    );
    let ConfigError::Yaml { source } = error else {
        panic!("the invalid legacy entry fails the config load as YAML");
    };
    let message = source.to_string();
    assert!(message.contains(SETTINGS_PATH));
    assert!(message.contains(
        "team_id missing from default_team_settings at index=0\npassed in value=the entry's keys are ['max_budget']"
    ));
}

#[test]
fn legacy_entry_that_is_not_a_mapping_is_rejected() {
    let error = failed(
        "\
litellm_settings:
  default_team_settings:
    - just-a-string
",
    );
    let ConfigError::Yaml { source } = error else {
        panic!("the invalid legacy entry fails the config load as YAML");
    };
    assert!(source.to_string().contains(
        "team_id missing from default_team_settings at index=0\npassed in value=a string"
    ));
}

#[test]
fn legacy_values_resolve_environment_references() {
    let mut lookup = BTreeMap::new();
    lookup.insert("TEAM_ID".to_owned(), "environment-team".to_owned());
    lookup.insert("TEAM_BUDGET".to_owned(), "12.5".to_owned());
    let config = loaded_with(
        "\
litellm_settings:
  default_team_settings:
    - team_id: os.environ/TEAM_ID
      max_budget: os.environ/TEAM_BUDGET
",
        lookup,
    );
    assert_eq!(
        config.sections.team_create.default_team_settings,
        vec![TeamDefaultSettings {
            team_id: "environment-team".to_owned(),
            max_budget: Some(money("12.5")),
        }]
    );
}

#[test]
fn empty_environment_budget_counts_as_unset() {
    let mut lookup = BTreeMap::new();
    lookup.insert("TEAM_ID".to_owned(), String::new());
    lookup.insert("TEAM_BUDGET".to_owned(), String::new());
    let config = loaded_with(
        "\
litellm_settings:
  default_team_settings:
    - team_id: os.environ/TEAM_ID
      max_budget: os.environ/TEAM_BUDGET
",
        lookup,
    );
    // an empty team_id stays the empty string; an empty amount is unset, as for every numeric setting
    assert_eq!(
        config.sections.team_create.default_team_settings,
        vec![TeamDefaultSettings {
            team_id: String::new(),
            max_budget: None,
        }]
    );
}
