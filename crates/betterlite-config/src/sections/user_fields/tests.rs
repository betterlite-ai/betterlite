#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use indexmap::IndexMap;
use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::auth_user_lookup::DefaultUserParams;
use crate::sections::user_fields::{DURATION_PATH, MAX_BUDGET_PATH, Settings};

fn settings(source: &str) -> Settings {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the settings load")
    .sections
    .user_fields
}

fn settings_with(source: &str, lookup: BTreeMap<String, String>) -> Settings {
    ConfigLoader { lookup }
        .load(source)
        .expect("the settings load")
        .sections
        .user_fields
}

fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

fn texts(values: &[&str]) -> JsonData {
    JsonData::Array(values.iter().map(|value| text(value)).collect())
}

fn number(value: f64) -> JsonData {
    JsonData::Number(serde_json::Number::from_f64(value).unwrap())
}

fn integer(value: u64) -> JsonData {
    JsonData::Number(serde_json::Number::from(value))
}

fn json_object(entries: &[(&str, JsonData)]) -> JsonData {
    JsonData::Object(
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), value.clone()))
            .collect(),
    )
}

fn object_fields(value: &JsonData) -> BTreeMap<String, JsonData> {
    match value {
        JsonData::Object(fields) => fields.clone(),
        JsonData::Null
        | JsonData::Bool(_)
        | JsonData::Number(_)
        | JsonData::String(_)
        | JsonData::Array(_) => panic!("the test value is a JSON object"),
    }
}

fn prepared_with(
    settings: &Settings,
    defaults: Option<&DefaultUserParams>,
    value: &JsonData,
    user_role: Option<&str>,
) -> BTreeMap<String, JsonData> {
    let mut prepared_fields = object_fields(value);
    settings.apply_new_user_defaults(&mut prepared_fields, user_role, defaults);
    prepared_fields
}

fn prepared(source: &str, value: &JsonData, user_role: Option<&str>) -> BTreeMap<String, JsonData> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the settings load");
    prepared_with(
        &config.sections.user_fields,
        config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .as_ref(),
        value,
        user_role,
    )
}

const PARAMS: &str = "\
litellm_settings:
  default_internal_user_params:
    models: [gpt-4o]
    user_email: default@example.com
    max_budget: 5.5
";

#[test]
fn settings_default_to_none() {
    assert_eq!(settings("litellm_settings: {}\n"), Settings::default());
    let empty = settings("litellm_settings:\n  default_internal_user_params: null\n");
    assert_eq!(empty.max_internal_user_budget, None);
    assert_eq!(empty.internal_user_budget_duration, None);
}

#[test]
fn defaults_null_and_empty_models() {
    let prepared_fields = prepared(
        PARAMS,
        &json_object(&[
            ("user_id", text("user-1")),
            ("models", JsonData::Array(Vec::new())),
            ("user_email", JsonData::Null),
        ]),
        None,
    );
    assert_eq!(
        prepared_fields,
        object_fields(&json_object(&[
            ("user_id", text("user-1")),
            ("models", texts(&["gpt-4o"])),
            ("user_email", text("default@example.com")),
            ("max_budget", number(5.5)),
        ]))
    );
    // a non-empty models list and an applied max_budget are kept
    let kept = prepared(
        PARAMS,
        &json_object(&[
            ("user_id", text("user-1")),
            ("models", texts(&["kept"])),
            ("max_budget", number(1.0)),
        ]),
        None,
    );
    assert_eq!(
        kept,
        object_fields(&json_object(&[
            ("user_id", text("user-1")),
            ("models", texts(&["kept"])),
            ("user_email", text("default@example.com")),
            ("max_budget", number(1.0)),
        ]))
    );
    // a written null is the same as an absent key
    let nulled = prepared(
        PARAMS,
        &json_object(&[("user_id", text("user-1")), ("models", JsonData::Null)]),
        Some("internal_user_viewer"),
    );
    assert_eq!(nulled.get("models"), Some(&texts(&["gpt-4o"])));
}

#[test]
fn defaults_preserve_falsey() {
    let source = "\
litellm_settings:
  default_internal_user_params:
    max_budget: 5.5
    budget_duration: 30d
    user_email: default@example.com
    tpm_limit: 10
    metadata: {tier: default}
    available_teams: [team-a]
    tags: [default-tag]
";
    let input = json_object(&[
        ("user_id", text("user-1")),
        ("max_budget", integer(0)),
        ("budget_duration", text("")),
        ("user_email", text("")),
        ("tpm_limit", integer(0)),
        ("metadata", JsonData::Bool(false)),
        ("available_teams", texts(&["own-team"])),
        ("tags", JsonData::Array(Vec::new())),
    ]);
    // an empty list is filled only for models; another key keeps its empty array
    assert_eq!(prepared(source, &input, None), object_fields(&input));
    // a null value is replaced, and available_teams is never written from the defaults
    let nulled = prepared(source, &json_object(&[("tpm_limit", JsonData::Null)]), None);
    assert_eq!(nulled.get("tpm_limit"), Some(&integer(10)));
    assert_eq!(nulled.get("available_teams"), None);
    // an empty default_internal_user_params is falsey in LiteLLM, so it applies nothing
    let empty = DefaultUserParams {
        values: IndexMap::new(),
    };
    let untouched = json_object(&[("max_budget", integer(0))]);
    assert_eq!(
        prepared_with(&Settings::default(), Some(&empty), &untouched, None),
        object_fields(&untouched)
    );
}

#[test]
fn internal_role_budget_defaults() {
    let source = "\
litellm_settings:
  max_internal_user_budget: 20.0
  internal_user_budget_duration: 1d
  default_internal_user_params:
    models: [gpt-4o]
";
    assert_eq!(
        prepared(source, &json_object(&[]), Some("internal_user")),
        object_fields(&json_object(&[
            ("max_budget", integer(20)),
            ("budget_duration", text("1d")),
            ("models", texts(&["gpt-4o"])),
        ]))
    );
    // explicit falsey budgets win over the globals
    assert_eq!(
        prepared(
            source,
            &json_object(&[("max_budget", integer(0)), ("budget_duration", text("")),]),
            Some("internal_user")
        ),
        object_fields(&json_object(&[
            ("max_budget", integer(0)),
            ("budget_duration", text("")),
            ("models", texts(&["gpt-4o"])),
        ]))
    );
    // null budgets take the globals
    assert_eq!(
        prepared(
            source,
            &json_object(&[
                ("max_budget", JsonData::Null),
                ("budget_duration", JsonData::Null),
            ]),
            Some("internal_user")
        ),
        object_fields(&json_object(&[
            ("max_budget", integer(20)),
            ("budget_duration", text("1d")),
            ("models", texts(&["gpt-4o"])),
        ]))
    );
    // only the exact internal_user role takes the budget globals, while the params apply to every other role
    assert_eq!(
        prepared(source, &json_object(&[]), Some("internal_user_viewer")),
        object_fields(&json_object(&[("models", texts(&["gpt-4o"]))]))
    );
    assert_eq!(
        prepared(source, &json_object(&[]), None),
        object_fields(&json_object(&[("models", texts(&["gpt-4o"]))]))
    );
    assert_eq!(
        prepared(source, &json_object(&[]), Some("proxy_admin")),
        object_fields(&json_object(&[]))
    );
    assert_eq!(
        prepared(
            "litellm_settings: {}\n",
            &json_object(&[]),
            Some("internal_user")
        ),
        object_fields(&json_object(&[]))
    );
}

#[test]
fn env_resolved_settings() {
    let lookup = BTreeMap::from([
        ("USER_BUDGET".to_owned(), "40.5".to_owned()),
        ("USER_WINDOW".to_owned(), "30d".to_owned()),
        ("USER_EMPTY".to_owned(), String::new()),
    ]);
    let source = "\
litellm_settings:
  max_internal_user_budget: os.environ/USER_BUDGET
  internal_user_budget_duration: os.environ/USER_WINDOW
";
    let loaded = settings_with(source, lookup.clone());
    assert_eq!(
        loaded
            .max_internal_user_budget
            .as_ref()
            .map(ToString::to_string),
        Some("40.5".to_owned())
    );
    assert_eq!(loaded.internal_user_budget_duration.as_deref(), Some("30d"));
    // an os.environ reference to an empty value counts as unset, while a written empty duration is kept
    let empty_source = "\
litellm_settings:
  max_internal_user_budget: os.environ/USER_EMPTY
  internal_user_budget_duration: os.environ/USER_EMPTY
";
    let empty = settings_with(empty_source, lookup);
    assert_eq!(empty.max_internal_user_budget, None);
    assert_eq!(empty.internal_user_budget_duration, None);
    let written = settings_with(
        "litellm_settings:\n  internal_user_budget_duration: \"\"\n",
        BTreeMap::new(),
    );
    assert_eq!(written.internal_user_budget_duration.as_deref(), Some(""));
}

#[test]
fn missing_environment_and_invalid_budget_fail_the_load() {
    let missing = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings:\n  max_internal_user_budget: os.environ/USER_MISSING\n")
    .expect_err("a missing variable is reported at load");
    let ConfigError::MissingEnvironment { path, .. } = missing else {
        panic!("a missing variable is its own error");
    };
    assert_eq!(path, MAX_BUDGET_PATH);
    let duration = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings:\n  internal_user_budget_duration: os.environ/USER_MISSING\n")
    .expect_err("a missing variable is reported at load");
    let ConfigError::MissingEnvironment {
        path: duration_path,
        ..
    } = duration
    else {
        panic!("a missing variable is its own error");
    };
    assert_eq!(duration_path, DURATION_PATH);
    let written = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings:\n  max_internal_user_budget: not-a-number\n")
    .expect_err("a non-numeric budget is reported at load");
    let ConfigError::InvalidScalar {
        path: invalid_path, ..
    } = written
    else {
        panic!("a non-numeric budget is invalid");
    };
    assert_eq!(invalid_path, MAX_BUDGET_PATH);
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(#[files("fuzz/corpus/config_yaml/user-fields-*")] path: PathBuf) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([
        ("USER_BUDGET".to_owned(), "40.5".to_owned()),
        ("USER_WINDOW".to_owned(), "30d".to_owned()),
    ]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    let mut prepared_fields =
        object_fields(&json_object(&[("models", JsonData::Array(Vec::new()))]));
    config.sections.user_fields.apply_new_user_defaults(
        &mut prepared_fields,
        Some("internal_user"),
        config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .as_ref(),
    );
    assert_eq!(
        prepared_fields,
        object_fields(&json_object(&[
            ("models", texts(&["gpt-4o"])),
            ("user_email", text("corpus@example.com")),
            ("max_budget", number(5.5)),
            ("budget_duration", text("30d")),
        ]))
    );
}
