#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::user_delete::Settings;

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }.load(source)?.sections.user_delete)
}

#[test]
fn alerting_default_empty() {
    let absent = settings("general_settings: {}", &[]).expect("an absent alerting list loads");
    assert!(absent.alerting.is_empty());
    let null = settings("general_settings:\n  alerting: null", &[])
        .expect("an explicit null takes the default");
    assert!(null.alerting.is_empty());
}

#[test]
fn email_alerting_loaded() {
    let email = settings("general_settings:\n  alerting: [email]", &[])
        .expect("an email destination loads");
    // the same test the invitation fallback runs before it schedules the email
    assert!(
        email
            .alerting
            .iter()
            .any(|destination| destination == "email")
    );
    let other = settings("general_settings:\n  alerting: [slack]", &[])
        .expect("a non-email destination loads");
    assert!(
        !other
            .alerting
            .iter()
            .any(|destination| destination == "email")
    );
    let scalar = settings("general_settings:\n  alerting: email", &[]);
    assert!(scalar.is_err(), "a bare string is not a destination list");
    let mixed = settings("general_settings:\n  alerting: [email, 1]", &[]);
    assert!(mixed.is_err(), "a numeric destination is not a string");
}

#[test]
fn alerting_env_resolution() {
    let resolved = settings(
        "general_settings:\n  alerting: [os.environ/USER_DELETE_ALERTING]",
        &[("USER_DELETE_ALERTING", "email")],
    )
    .expect("the destination reference resolves");
    assert_eq!(resolved.alerting, ["email"]);
    let empty = settings(
        "general_settings:\n  alerting: [os.environ/USER_DELETE_ALERTING]",
        &[("USER_DELETE_ALERTING", "")],
    )
    .expect("an empty environment value is a destination of its own");
    assert_eq!(empty.alerting, [""]);
    let missing = settings(
        "general_settings:\n  alerting: [os.environ/USER_DELETE_ALERTING]",
        &[],
    );
    assert!(
        missing.is_err(),
        "a missing environment variable stops the load"
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/user-delete-*")] path: PathBuf) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup: BTreeMap<String, String> =
        BTreeMap::from([("USER_DELETE_ALERTING".to_owned(), "email".to_owned())]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert!(
        !config.sections.user_delete.alerting.is_empty(),
        "general_settings.alerting must keep its destinations"
    );
}
