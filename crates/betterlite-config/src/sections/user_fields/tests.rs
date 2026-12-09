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
use serde::Serialize;
use serde_json::json;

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

fn data<T: Serialize>(value: T) -> JsonData {
    serde_json::from_value(serde_json::to_value(value).expect("the test value is JSON"))
        .expect("the test value is JSON")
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

fn prepared(source: &str, value: &JsonData, user_role: Option<&str>) -> BTreeMap<String, JsonData> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the settings load");
    let mut prepared_fields = object_fields(value);
    config.sections.user_fields.apply_new_user_defaults(
        &mut prepared_fields,
        user_role,
        config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .as_ref(),
    );
    prepared_fields
}

fn prepared_with_defaults(
    value: &JsonData,
    defaults: Option<&DefaultUserParams>,
    user_role: Option<&str>,
) -> BTreeMap<String, JsonData> {
    let mut prepared_fields = object_fields(value);
    Settings::default().apply_new_user_defaults(&mut prepared_fields, user_role, defaults);
    prepared_fields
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
        &data(json!({"user_id": "user-1", "models": [], "user_email": null})),
        None,
    );
    assert_eq!(
        prepared_fields,
        object_fields(&data(json!({
            "user_id": "user-1",
            "models": ["gpt-4o"],
            "user_email": "default@example.com",
            "max_budget": 5.5,
        })))
    );
    // a non-empty models list and an applied max_budget are kept
    let kept = prepared(
        PARAMS,
        &data(json!({"user_id": "user-1", "models": ["kept"], "max_budget": 1.0})),
        None,
    );
    assert_eq!(
        kept,
        object_fields(&data(json!({
            "user_id": "user-1",
            "models": ["kept"],
            "user_email": "default@example.com",
            "max_budget": 1.0,
        })))
    );
    // a written null is the same as an absent key
    let nulled = prepared(
        PARAMS,
        &data(json!({"user_id": "user-1", "models": null})),
        Some("internal_user_viewer"),
    );
    assert_eq!(
        nulled.get("models"),
        Some(&JsonData::Array(vec![JsonData::String(
            "gpt-4o".to_owned()
        )]))
    );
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
";
    let input = data(json!({
        "user_id": "user-1",
        "max_budget": 0,
        "budget_duration": "",
        "user_email": "",
        "tpm_limit": 0,
        "metadata": false,
        "available_teams": ["own-team"],
    }));
    assert_eq!(prepared(source, &input, None), object_fields(&input));
    // a null value is replaced, and available_teams is never written from the defaults
    let nulled = prepared(source, &data(json!({"tpm_limit": null})), None);
    assert_eq!(
        nulled.get("tpm_limit"),
        Some(&JsonData::Number(serde_json::Number::from(10_u64)))
    );
    assert_eq!(nulled.get("available_teams"), None);
    // an empty default_internal_user_params is falsey in LiteLLM, so it applies nothing
    let empty = DefaultUserParams {
        values: IndexMap::new(),
    };
    let untouched = data(json!({"max_budget": 0}));
    assert_eq!(
        prepared_with_defaults(&untouched, Some(&empty), None),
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
        prepared(source, &data(json!({})), Some("internal_user")),
        object_fields(&data(json!({
            "max_budget": 20,
            "budget_duration": "1d",
            "models": ["gpt-4o"],
        })))
    );
    // explicit falsey budgets win over the globals
    assert_eq!(
        prepared(
            source,
            &data(json!({"max_budget": 0, "budget_duration": ""})),
            Some("internal_user")
        ),
        object_fields(&data(
            json!({"max_budget": 0, "budget_duration": "", "models": ["gpt-4o"]})
        ))
    );
    // null budgets take the globals
    assert_eq!(
        prepared(
            source,
            &data(json!({"max_budget": null, "budget_duration": null})),
            Some("internal_user")
        ),
        object_fields(&data(json!({
            "max_budget": 20,
            "budget_duration": "1d",
            "models": ["gpt-4o"],
        })))
    );
    // only the exact internal_user role takes the budget globals, while the params apply to every other role
    assert_eq!(
        prepared(source, &data(json!({})), Some("internal_user_viewer")),
        object_fields(&data(json!({"models": ["gpt-4o"]})))
    );
    assert_eq!(
        prepared(source, &data(json!({})), None),
        object_fields(&data(json!({"models": ["gpt-4o"]})))
    );
    assert_eq!(
        prepared(source, &data(json!({})), Some("proxy_admin")),
        object_fields(&data(json!({})))
    );
    assert_eq!(
        prepared(
            "litellm_settings: {}\n",
            &data(json!({})),
            Some("internal_user")
        ),
        object_fields(&data(json!({})))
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
            .map(|number| number.to_string()),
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
    let ConfigError::InvalidScalar { path, .. } = written else {
        panic!("a non-numeric budget is invalid");
    };
    assert_eq!(path, MAX_BUDGET_PATH);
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
    let mut prepared_fields = object_fields(&data(json!({"models": []})));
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
        object_fields(&data(json!({
            "models": ["gpt-4o"],
            "user_email": "corpus@example.com",
            "max_budget": 5.5,
            "budget_duration": "30d",
        })))
    );
}
