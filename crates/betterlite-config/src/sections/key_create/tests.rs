#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::key_create::{DefaultKeyGenerateParams, Settings};

const KEY: &str = "litellm_settings.default_key_generate_params";

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }.load(source)?.sections.key_create)
}

fn amount(text: &str) -> Decimal {
    text.parse().unwrap()
}

#[test]
fn loads_settings() {
    let source = "\
litellm_settings:
  default_key_generate_params:
    max_budget: os.environ/KEY_CREATE_BUDGET
    user_id: os.environ/KEY_CREATE_USER
    team_id: team-a
    max_parallel_requests: 8
    tpm_limit: os.environ/KEY_CREATE_TPM
    rpm_limit: -1
    budget_duration: 1mo
    duration: 30d
    models: [gpt-4o-mini]
    metadata:
      owner: platform
    object_permission:
      mcp_servers: [github]";
    let loaded = settings(
        source,
        &[
            ("KEY_CREATE_BUDGET", "250.50"),
            ("KEY_CREATE_USER", "alice"),
            ("KEY_CREATE_TPM", "100000"),
        ],
    )
    .expect("every configured default loads");
    let params = loaded
        .default_key_generate_params
        .expect("the section keeps the configured params");
    assert_eq!(params.max_budget, Some(amount("250.50")));
    assert_eq!(params.user_id.as_deref(), Some("alice"));
    assert_eq!(params.team_id.as_deref(), Some("team-a"));
    assert_eq!(params.max_parallel_requests, Some(8));
    assert_eq!(params.tpm_limit, Some(100_000));
    assert_eq!(params.rpm_limit, Some(-1));
    assert_eq!(params.budget_duration.as_deref(), Some("1mo"));
    assert_eq!(params.duration.as_deref(), Some("30d"));
    assert_eq!(
        params.models,
        Some(vec![JsonData::String("gpt-4o-mini".to_owned())])
    );
    assert_eq!(
        params.metadata,
        Some(BTreeMap::from([(
            "owner".to_owned(),
            JsonData::String("platform".to_owned())
        )]))
    );
    assert_eq!(
        params.object_permission,
        Some(BTreeMap::from([(
            "mcp_servers".to_owned(),
            JsonData::Array(vec![JsonData::String("github".to_owned())])
        )]))
    );
}

#[test]
fn defaults_and_precedence() {
    let absent = settings("litellm_settings: {}", &[]).expect("an empty section loads");
    assert_eq!(absent.default_key_generate_params, None);
    let null = settings(
        "litellm_settings:\n  default_key_generate_params: null",
        &[],
    )
    .expect("an explicit null loads");
    assert_eq!(null.default_key_generate_params, None);
    // an empty environment value is unset, so the ceiling keeps the model's own None
    let empty = settings(
        "litellm_settings:\n  default_key_generate_params:\n    max_budget: os.environ/KEY_CREATE_BUDGET\n    user_id: stored-user",
        &[("KEY_CREATE_BUDGET", "")],
    )
    .expect("an empty environment value loads");
    let params = empty.default_key_generate_params.expect("the keys stay");
    assert_eq!(params.max_budget, None);
    assert_eq!(params.user_id.as_deref(), Some("stored-user"));
    assert!(DefaultKeyGenerateParams::default().models.is_none());
}

#[test]
fn explicit_null_budget_duration() {
    let source = "\
litellm_settings:
  default_key_generate_params:
    budget_duration: null
    duration: null";
    let loaded = settings(source, &[]).expect("a null duration loads as no default");
    let params = loaded
        .default_key_generate_params
        .expect("the section stays");
    assert_eq!(params.budget_duration, None);
    assert_eq!(params.duration, None);
}

#[test]
fn invalid_minimum_stops_startup() {
    let error = settings(
        "litellm_settings: {}",
        &[("MINIMUM_CUSTOM_KEY_LENGTH", "sixteen")],
    )
    .expect_err("a malformed minimum key length stops the load");
    assert!(
        error.to_string().contains("MINIMUM_CUSTOM_KEY_LENGTH"),
        "{error}"
    );
    let lookup: BTreeMap<String, String> =
        BTreeMap::from([("MINIMUM_CUSTOM_KEY_LENGTH".to_owned(), "0".to_owned())]);
    let loaded = ConfigLoader { lookup }
        .load("litellm_settings: {}")
        .unwrap();
    assert_eq!(
        loaded
            .sections
            .auth_context_sources
            .minimum_custom_key_length,
        0
    );
    let lookup: BTreeMap<String, String> =
        BTreeMap::from([("MINIMUM_CUSTOM_KEY_LENGTH".to_owned(), "-5".to_owned())]);
    let loaded = ConfigLoader { lookup }
        .load("litellm_settings: {}")
        .unwrap();
    assert_eq!(
        loaded
            .sections
            .auth_context_sources
            .minimum_custom_key_length,
        -5
    );
}

#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/key-create-*")] path: PathBuf) {
    let source = fs::read_to_string(path).expect("every corpus seed is readable");
    let lookup: BTreeMap<String, String> = BTreeMap::from([
        ("KEY_CREATE_BUDGET".to_owned(), "12.5".to_owned()),
        ("KEY_CREATE_USER".to_owned(), "corpus-user".to_owned()),
        ("KEY_CREATE_DURATION".to_owned(), "7d".to_owned()),
    ]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    assert!(
        config
            .sections
            .key_create
            .default_key_generate_params
            .is_some(),
        "{} must keep the nested key",
        KEY
    );
}
