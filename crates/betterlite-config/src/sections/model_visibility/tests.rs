#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};

use super::Settings;

const HEALTHY_SOURCE: &str =
    "general_settings:\n  model_list_healthy_only: os.environ/LISTING_FLAG\n";
const TEAM_SOURCE: &str =
    "general_settings:\n  use_team_public_model_name: os.environ/LISTING_FLAG\n";

fn load_visibility(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .model_visibility)
}

#[test]
fn visibility_defaults_keep_team_public_names() {
    let settings = Settings::default();
    assert!(!settings.model_list_healthy_only);
    assert!(settings.use_team_public_model_name);
}

#[rstest]
#[case::absent("model_list: []\n", false, true)]
#[case::healthy_true("general_settings:\n  model_list_healthy_only: true\n", true, true)]
#[case::healthy_false("general_settings:\n  model_list_healthy_only: false\n", false, true)]
#[case::team_true("general_settings:\n  use_team_public_model_name: true\n", false, true)]
#[case::team_false(
    "general_settings:\n  use_team_public_model_name: false\n",
    false,
    false
)]
#[case::quoted_true(
    "general_settings:\n  model_list_healthy_only: \"true\"\n",
    false,
    true
)]
#[case::quoted_team_false(
    "general_settings:\n  use_team_public_model_name: \"false\"\n",
    false,
    true
)]
#[case::number("general_settings:\n  model_list_healthy_only: 1\n", false, true)]
#[case::team_number("general_settings:\n  use_team_public_model_name: 0\n", false, true)]
#[case::null("general_settings:\n  model_list_healthy_only: null\n", false, true)]
#[case::list("general_settings:\n  model_list_healthy_only: [true]\n", false, true)]
#[case::mapping(
    "general_settings:\n  use_team_public_model_name: {enabled: true}\n",
    false,
    true
)]
#[case::both(
    "general_settings:\n  model_list_healthy_only: true\n  use_team_public_model_name: false\n",
    true,
    false
)]
#[case::other_general_settings(
    "general_settings:\n  background_health_checks: true\n  use_team_public_model_name: false\n",
    false,
    false
)]
fn loads_visibility_flags(#[case] source: &str, #[case] healthy: bool, #[case] team: bool) {
    let settings = load_visibility(source, &[]).unwrap();
    assert_eq!(settings.model_list_healthy_only, healthy, "{source}");
    assert_eq!(settings.use_team_public_model_name, team, "{source}");
}

#[rstest]
#[case::healthy_on("model_list_healthy_only", "true", true)]
#[case::healthy_one("model_list_healthy_only", "1", true)]
#[case::healthy_yes("model_list_healthy_only", "yes", true)]
#[case::healthy_off("model_list_healthy_only", "false", false)]
#[case::healthy_zero("model_list_healthy_only", "0", false)]
#[case::healthy_empty("model_list_healthy_only", "", false)]
#[case::team_on("use_team_public_model_name", "true", true)]
#[case::team_one("use_team_public_model_name", "1", true)]
#[case::team_yes("use_team_public_model_name", "yes", true)]
#[case::team_off("use_team_public_model_name", "false", false)]
#[case::team_zero("use_team_public_model_name", "0", false)]
#[case::team_empty("use_team_public_model_name", "", true)]
fn reads_visibility_flags_from_environment(
    #[case] setting: &str,
    #[case] value: &str,
    #[case] expected: bool,
) {
    let source = format!("general_settings:\n  {setting}: os.environ/LISTING_FLAG\n");
    let settings = load_visibility(&source, &[("LISTING_FLAG", value)]).unwrap();
    let actual = match setting {
        "model_list_healthy_only" => settings.model_list_healthy_only,
        "use_team_public_model_name" => settings.use_team_public_model_name,
        other => panic!("unexpected setting {other}"),
    };
    assert_eq!(actual, expected);
}

#[test]
fn visibility_flags_report_environment_errors() {
    let healthy_missing = load_visibility(HEALTHY_SOURCE, &[]).unwrap_err();
    assert!(matches!(
        &healthy_missing,
        ConfigError::MissingEnvironment { variable, path }
            if variable == "LISTING_FLAG"
                && path == "general_settings.model_list_healthy_only"
    ));
    let team_missing = load_visibility(TEAM_SOURCE, &[]).unwrap_err();
    assert!(matches!(
        &team_missing,
        ConfigError::MissingEnvironment { variable, path }
            if variable == "LISTING_FLAG"
                && path == "general_settings.use_team_public_model_name"
    ));
    let invalid = [("LISTING_FLAG", "sometimes")];
    let healthy_invalid = load_visibility(HEALTHY_SOURCE, &invalid).unwrap_err();
    assert_eq!(
        healthy_invalid.to_string(),
        "environment variable LISTING_FLAG must be a bool"
    );
    let team_invalid = load_visibility(TEAM_SOURCE, &invalid).unwrap_err();
    assert_eq!(
        team_invalid.to_string(),
        "environment variable LISTING_FLAG must be a bool"
    );
}
