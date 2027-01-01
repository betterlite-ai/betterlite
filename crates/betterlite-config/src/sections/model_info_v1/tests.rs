#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use super::{Deployment, Settings};
use crate::loader::{ConfigError, ConfigLoader};

fn loaded(source: &str) -> bool {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap()
    .sections
    .model_info_v1
    .infer_model_from_keys
}

fn lookup_of(environment: &[(&str, &str)]) -> BTreeMap<String, String> {
    environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn settings_of(source: &str, environment: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    Ok(ConfigLoader {
        lookup: lookup_of(environment),
    }
    .load(source)?
    .sections
    .model_info_v1)
}

fn deployments(source: &str, environment: &[(&str, &str)]) -> Result<Vec<Deployment>, ConfigError> {
    Ok(settings_of(source, environment)?.deployments)
}

#[rstest]
#[case::absent("model_list: []\n", false)]
#[case::true_value("general_settings:\n  infer_model_from_keys: true\n", true)]
#[case::false_value("general_settings:\n  infer_model_from_keys: false\n", false)]
#[case::null("general_settings:\n  infer_model_from_keys: null\n", false)]
#[case::other_general_settings(
    "general_settings:\n  background_health_checks: true\n  infer_model_from_keys: true\n",
    true
)]
fn loads_infer_model_from_keys(#[case] source: &str, #[case] expected: bool) {
    assert_eq!(loaded(source), expected);
}

#[test]
fn infer_model_from_keys_default_false() {
    assert!(!loaded("model_list: []\n"));
    assert!(!loaded("general_settings: {}\n"));
}

#[test]
fn deployments_follow_the_model_list_order() {
    let source = "
model_list:
  - model_name: first
  - model_name: second
    litellm_params: {litellm_credential_name: cred-b}
  - model_name: third
    litellm_params: {litellm_credential_name: \"\"}
";
    assert_eq!(
        deployments(source, &[]).unwrap(),
        vec![
            Deployment::default(),
            Deployment {
                litellm_credential_name: Some("cred-b".to_owned()),
                ..Deployment::default()
            },
            Deployment {
                litellm_credential_name: Some(String::new()),
                ..Deployment::default()
            },
        ]
    );
}

#[test]
fn credential_name_reads_the_environment() {
    let source = "
model_list:
  - model_name: first
    litellm_params: {litellm_credential_name: os.environ/CREDENTIAL}
";
    let rows = deployments(source, &[("CREDENTIAL", "from-env")]).unwrap();
    assert_eq!(rows[0].litellm_credential_name.as_deref(), Some("from-env"));
}

#[test]
fn credential_name_missing_from_the_environment_fails() {
    let source = "
model_list:
  - model_name: first
    litellm_params: {litellm_credential_name: os.environ/CREDENTIAL}
";
    let error = deployments(source, &[]).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::MissingEnvironment { variable, path }
            if variable == "CREDENTIAL"
                && path == "model_list.0.litellm_params.litellm_credential_name"
    ));
}

#[test]
fn model_info_keys_follow_the_model_list_order() {
    let source = "
model_list:
  - model_name: first
    model_info: {team_id: team-a, team_public_model_name: public-a, discoverable: false, base_model: gpt-4o}
  - model_name: second
    model_info: {team_id: \"\", discoverable: true}
  - model_name: third
";
    let rows = deployments(source, &[]).unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].team_id.as_deref(), Some("team-a"));
    assert_eq!(rows[0].team_public_model_name.as_deref(), Some("public-a"));
    assert_eq!(rows[0].discoverable, Some(false));
    assert_eq!(rows[0].base_model.as_deref(), Some("gpt-4o"));
    assert_eq!(rows[1].team_id.as_deref(), Some(""));
    assert!(rows[1].team_public_model_name.is_none());
    assert_eq!(rows[1].discoverable, Some(true));
    assert!(rows[1].base_model.is_none());
    assert_eq!(rows[2], Deployment::default());
}

#[test]
fn model_listing_metadata_follows_each_deployment() {
    let source = "
model_list:
  - model_name: chat
    litellm_params: {model: openai/first}
    model_info: {id: first, blocked: true, display_name: Chat}
  - model_name: chat
    litellm_params: {model: openai/second}
    model_info: {id: second, blocked: false, display_name: ''}
  - model_name: other
    model_info: {blocked: null, display_name: null}
";
    let rows = deployments(source, &[]).unwrap();
    assert!(rows[0].blocked);
    assert_eq!(rows[0].display_name.as_deref(), Some("Chat"));
    assert!(!rows[1].blocked);
    assert_eq!(rows[1].display_name.as_deref(), Some(""));
    assert_eq!(rows[2], Deployment::default());
}

// _check_for_os_environ_vars resolves every os.environ reference in the config before the Router is built
#[test]
fn model_info_text_reads_the_environment() {
    let source = "
model_list:
  - model_name: first
    model_info:
      team_id: os.environ/TEAM
      team_public_model_name: os.environ/PUBLIC
      base_model: os.environ/BASE
      display_name: os.environ/DISPLAY
";
    let environment = [
        ("TEAM", "team-a"),
        ("PUBLIC", "public-a"),
        ("BASE", "gpt-4o"),
        ("DISPLAY", "Team chat"),
    ];
    let rows = deployments(source, &environment).unwrap();
    assert_eq!(rows[0].team_id.as_deref(), Some("team-a"));
    assert_eq!(rows[0].team_public_model_name.as_deref(), Some("public-a"));
    assert_eq!(rows[0].base_model.as_deref(), Some("gpt-4o"));
    assert_eq!(rows[0].display_name.as_deref(), Some("Team chat"));
}

#[rstest]
#[case::team("team_id")]
#[case::display_name("display_name")]
#[case::blocked("blocked")]
#[case::discoverable("discoverable")]
fn model_info_missing_from_the_environment_fails(#[case] key: &str) {
    let source = format!(
        "model_list:\n  - model_name: first\n    model_info: {{{key}: os.environ/MISSING}}\n"
    );
    let error = deployments(&source, &[]).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::MissingEnvironment { variable, path }
            if variable == "MISSING" && path == &format!("model_list.0.model_info.{key}")
    ));
}

#[rstest]
#[case::true_value("true", Some(true))]
#[case::yes("yes", Some(true))]
#[case::off("off", Some(false))]
#[case::empty_counts_as_unset("", None)]
fn model_info_discoverable_reads_the_environment(
    #[case] value: &str,
    #[case] expected: Option<bool>,
) {
    let source = "
model_list:
  - model_name: first
    model_info: {discoverable: os.environ/DISCOVERABLE}
";
    let rows = deployments(source, &[("DISCOVERABLE", value)]).unwrap();
    assert_eq!(rows[0].discoverable, expected);
}

#[test]
fn model_info_blocked_reads_the_environment() {
    let source = "
model_list:
  - model_name: chat
    model_info: {id: first, blocked: os.environ/PAUSE_FIRST}
  - model_name: chat
    model_info: {id: second, blocked: os.environ/PAUSE_SECOND}
  - model_name: other
    model_info: {blocked: os.environ/PAUSE_OTHER}
";
    let environment = [
        ("PAUSE_FIRST", "true"),
        ("PAUSE_SECOND", "false"),
        ("PAUSE_OTHER", ""),
    ];
    let rows = deployments(source, &environment).unwrap();
    let paused: Vec<_> = rows.iter().map(|row| row.blocked).collect();
    assert_eq!(paused, [true, false, false]);
}

#[rstest]
#[case::team_id("team_id", "[]")]
#[case::team_public_model_name("team_public_model_name", "[]")]
#[case::base_model("base_model", "{}")]
#[case::display_name("display_name", "[]")]
fn rejects_model_info_values_outside_the_declared_type(#[case] key: &str, #[case] value: &str) {
    let source =
        format!("model_list:\n  - model_name: first\n    model_info: {{{key}: {value}}}\n");
    let error = deployments(&source, &[]).unwrap_err();
    assert!(matches!(&error, ConfigError::Yaml { .. }));
}

#[rstest]
#[case::discoverable("discoverable")]
#[case::blocked("blocked")]
fn model_info_flags_reject_plain_strings(#[case] key: &str) {
    let source =
        format!("model_list:\n  - model_name: first\n    model_info: {{{key}: \"yes\"}}\n");
    let error = deployments(&source, &[]).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::InvalidScalar { path, .. }
            if path == &format!("model_list.0.model_info.{key}")
    ));
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/model-info-v1-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let settings = settings_of(&source, &[]).expect("the valid seed loads");
    assert!(settings.infer_model_from_keys);
    let overlay = path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.contains("overlay"));
    if overlay {
        assert_eq!(
            settings.deployments,
            vec![Deployment {
                litellm_credential_name: Some("cred-a".to_owned()),
                team_id: Some("team-a".to_owned()),
                team_public_model_name: Some("public-model".to_owned()),
                discoverable: Some(false),
                base_model: Some("gpt-4o".to_owned()),
                blocked: true,
                display_name: Some("Team chat".to_owned()),
            }]
        );
    }
}
