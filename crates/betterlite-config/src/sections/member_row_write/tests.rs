#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each name states one LiteLLM behavior and asserts it end to end"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::member_row_write::{DURATION_PATH, INTERNAL_USER_ROLE, MAX_BUDGET_PATH};
use crate::sections::member_row_write::{InternalUserDefaults, Settings};

fn settings(source: &str) -> Settings {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the settings load")
    .sections
    .member_row_write
}

fn defaults_with(
    source: &str,
    lookup: BTreeMap<String, String>,
    user_id: &str,
    supplied_email: Option<&str>,
) -> Result<InternalUserDefaults, ConfigError> {
    let config = ConfigLoader { lookup }.load(source)?;
    config.sections.member_row_write.internal_user_defaults(
        config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .as_ref(),
        user_id,
        supplied_email,
    )
}

fn defaults(source: &str, user_id: &str, supplied_email: Option<&str>) -> InternalUserDefaults {
    defaults_with(source, BTreeMap::new(), user_id, supplied_email).expect("the defaults resolve")
}

fn money(text: &str) -> Decimal {
    text.parse::<Decimal>().expect("the test amount")
}

fn object_fields(defaults: &InternalUserDefaults) -> BTreeMap<String, JsonData> {
    defaults.fields().expect("the defaults serialize")
}

#[test]
fn defaults_absent() {
    let resolved = defaults("litellm_settings: {}\n", "user-1", None);
    assert_eq!(
        resolved,
        InternalUserDefaults {
            user_id: "user-1".to_owned(),
            user_email: None,
            models: Vec::new(),
            max_budget: None,
            budget_duration: None,
        }
    );
    let fields = object_fields(&resolved);
    assert_eq!(
        fields.get("user_id"),
        Some(&JsonData::String("user-1".to_owned()))
    );
    assert_eq!(fields.get("models"), Some(&JsonData::Array(Vec::new())));
    assert_eq!(
        fields.get("user_role"),
        Some(&JsonData::String(INTERNAL_USER_ROLE.to_owned()))
    );
    assert_eq!(fields.len(), 3);
    assert_eq!(settings("litellm_settings: {}\n"), Settings::default());
}

#[test]
fn per_user_key_overrides_global() {
    let source = "\
litellm_settings:
  max_internal_user_budget: 20
  internal_user_budget_duration: 1d
  default_internal_user_params:
    models:
      - gpt-4o
      - claude
    max_budget: 5.5
    budget_duration: 30d
    user_email: default@example.com
";
    let loaded = settings(source);
    assert_eq!(loaded.max_internal_user_budget, Some(money("20")));
    assert_eq!(loaded.internal_user_budget_duration.as_deref(), Some("1d"));
    let resolved = defaults(source, "user-1", None);
    assert_eq!(
        resolved.models,
        vec!["gpt-4o".to_owned(), "claude".to_owned()]
    );
    assert_eq!(resolved.max_budget, Some(money("5.5")));
    assert_eq!(resolved.budget_duration.as_deref(), Some("30d"));
    assert_eq!(resolved.user_email.as_deref(), Some("default@example.com"));
    let fields = object_fields(&resolved);
    assert!(fields.contains_key("max_budget"));
    assert!(fields.contains_key("user_email"));
    assert_eq!(
        fields.get("models"),
        Some(&JsonData::Array(vec![
            JsonData::String("gpt-4o".to_owned()),
            JsonData::String("claude".to_owned()),
        ]))
    );
}

#[test]
fn explicit_null_suppresses_global() {
    let suppressed = "\
litellm_settings:
  max_internal_user_budget: 20
  internal_user_budget_duration: 1d
  default_internal_user_params:
    max_budget: null
    budget_duration: null
";
    let resolved = defaults(suppressed, "user-1", None);
    assert_eq!(resolved.max_budget, None);
    assert_eq!(resolved.budget_duration, None);
    // an absent per-user key takes the global, so only null suppresses it
    let absent = "\
litellm_settings:
  max_internal_user_budget: 20
  internal_user_budget_duration: 1d
  default_internal_user_params:
    models:
      - gpt-4o
";
    let global = defaults(absent, "user-1", None);
    assert_eq!(global.max_budget, Some(money("20")));
    assert_eq!(global.budget_duration.as_deref(), Some("1d"));
    let no_params = "\
litellm_settings:
  max_internal_user_budget: 20
  internal_user_budget_duration: 1d
  default_internal_user_params: null
";
    let nulled = defaults(no_params, "user-1", None);
    assert_eq!(nulled.max_budget, Some(money("20")));
    assert_eq!(nulled.budget_duration.as_deref(), Some("1d"));
}

#[test]
fn falsey_models_and_email() {
    let empty_list = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    models: []\n",
        "user-1",
        None,
    );
    assert!(empty_list.models.is_empty());
    let null_models = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    models: null\n",
        "user-1",
        None,
    );
    assert!(null_models.models.is_empty());
    let false_models = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    models: false\n",
        "user-1",
        None,
    );
    assert!(false_models.models.is_empty());
    let zero_models = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    models: 0\n",
        "user-1",
        None,
    );
    assert!(zero_models.models.is_empty());
    let blank_models = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    models: \"\"\n",
        "user-1",
        None,
    );
    assert!(blank_models.models.is_empty());
    // a configured empty email is kept: None or "" is ""
    let blank_email = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    user_email: \"\"\n",
        "user-1",
        None,
    );
    assert_eq!(blank_email.user_email.as_deref(), Some(""));
    let fields = object_fields(&blank_email);
    assert_eq!(
        fields.get("user_email"),
        Some(&JsonData::String(String::new()))
    );
    // a supplied email wins even over a configured one, and an empty one falls back
    let supplied = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    user_email: default@example.com\n",
        "user-1",
        Some("supplied@example.com"),
    );
    assert_eq!(supplied.user_email.as_deref(), Some("supplied@example.com"));
    let empty_supplied = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    user_email: default@example.com\n",
        "user-1",
        Some(""),
    );
    assert_eq!(
        empty_supplied.user_email.as_deref(),
        Some("default@example.com")
    );
    let null_email = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    user_email: null\n",
        "user-1",
        None,
    );
    assert_eq!(null_email.user_email, None);
}

#[test]
fn zero_budget_preserved() {
    let per_user = defaults(
        "litellm_settings:\n  default_internal_user_params:\n    max_budget: 0\n",
        "user-1",
        None,
    );
    assert_eq!(per_user.max_budget, Some(Decimal::ZERO));
    let global = defaults(
        "litellm_settings:\n  max_internal_user_budget: 0\n",
        "user-1",
        None,
    );
    assert_eq!(global.max_budget, Some(Decimal::ZERO));
    let fields = object_fields(&per_user);
    let zero = serde_json::Number::from_f64(0.0_f64).expect("zero is a JSON number");
    assert_eq!(fields.get("max_budget"), Some(&JsonData::Number(zero)));
}

#[test]
fn identity_role_not_overridden() {
    let source = "\
litellm_settings:
  default_internal_user_params:
    user_id: configured-user
    user_role: proxy_admin
";
    let resolved = defaults(source, "supplied-user", None);
    assert_eq!(resolved.user_id, "supplied-user");
    let fields = object_fields(&resolved);
    assert_eq!(
        fields.get("user_id"),
        Some(&JsonData::String("supplied-user".to_owned()))
    );
    assert_eq!(
        fields.get("user_role"),
        Some(&JsonData::String("internal_user".to_owned()))
    );
    assert_eq!(fields.len(), 3);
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
    assert_eq!(loaded.max_internal_user_budget, Some(money("40.5")));
    assert_eq!(loaded.internal_user_budget_duration.as_deref(), Some("30d"));
    let resolved = defaults_with(source, lookup.clone(), "user-1", None).expect("the env resolves");
    assert_eq!(resolved.max_budget, Some(money("40.5")));
    assert_eq!(resolved.budget_duration.as_deref(), Some("30d"));
    // an os.environ reference to an empty value counts as unset
    let empty_source = "\
litellm_settings:
  max_internal_user_budget: os.environ/USER_EMPTY
  internal_user_budget_duration: os.environ/USER_EMPTY
";
    let empty = settings_with(empty_source, lookup);
    assert_eq!(empty.max_internal_user_budget, None);
    assert_eq!(empty.internal_user_budget_duration, None);
    // a written empty duration is kept; only an empty os.environ reference counts as unset
    let written_empty = settings_with(
        "litellm_settings:\n  internal_user_budget_duration: \"\"\n",
        BTreeMap::new(),
    );
    assert_eq!(
        written_empty.internal_user_budget_duration.as_deref(),
        Some("")
    );
}

fn settings_with(source: &str, lookup: BTreeMap<String, String>) -> Settings {
    ConfigLoader { lookup }
        .load(source)
        .expect("the settings load")
        .sections
        .member_row_write
}

#[test]
fn missing_environment_fails_the_load() {
    let error = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings:\n  max_internal_user_budget: os.environ/USER_MISSING\n")
    .expect_err("a missing variable is reported at load");
    let ConfigError::MissingEnvironment { path, .. } = error else {
        panic!("a missing variable is its own error");
    };
    assert_eq!(path, MAX_BUDGET_PATH);
    let written = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings:\n  max_internal_user_budget: not-a-number\n")
    .expect_err("a non-numeric budget is reported at load");
    assert!(matches!(written, ConfigError::InvalidScalar { .. }));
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
}

#[test]
fn invalid_param_values_name_the_field() {
    let scalar_models = defaults_with(
        "litellm_settings:\n  default_internal_user_params:\n    models: gpt-4o\n",
        BTreeMap::new(),
        "user-1",
        None,
    )
    .expect_err("models must be a list");
    let ConfigError::InvalidScalar { path, .. } = scalar_models else {
        panic!("a scalar models value is invalid");
    };
    assert_eq!(path, "litellm_settings.default_internal_user_params.models");
    let numeric_models = defaults_with(
        "litellm_settings:\n  default_internal_user_params:\n    models: 5\n",
        BTreeMap::new(),
        "user-1",
        None,
    )
    .expect_err("a nonzero scalar models value is invalid");
    assert!(matches!(numeric_models, ConfigError::InvalidScalar { .. }));
    let number_entry = defaults_with(
        "litellm_settings:\n  default_internal_user_params:\n    models:\n      - gpt-4o\n      - 7\n",
        BTreeMap::new(),
        "user-1",
        None,
    )
    .expect_err("every model must be text");
    assert!(matches!(number_entry, ConfigError::InvalidScalar { .. }));
    let numeric_duration = defaults_with(
        "litellm_settings:\n  default_internal_user_params:\n    budget_duration: 5\n",
        BTreeMap::new(),
        "user-1",
        None,
    )
    .expect_err("a duration must be text");
    let ConfigError::InvalidScalar {
        path: duration_path,
        ..
    } = numeric_duration
    else {
        panic!("a numeric duration is invalid");
    };
    assert_eq!(
        duration_path,
        "litellm_settings.default_internal_user_params.budget_duration"
    );
    let numeric_email = defaults_with(
        "litellm_settings:\n  default_internal_user_params:\n    user_email: 5\n",
        BTreeMap::new(),
        "user-1",
        None,
    )
    .expect_err("an email must be text");
    let ConfigError::InvalidScalar {
        path: email_path, ..
    } = numeric_email
    else {
        panic!("a numeric email is invalid");
    };
    assert_eq!(
        email_path,
        "litellm_settings.default_internal_user_params.user_email"
    );
    // a supplied email short-circuits the configured value, even an invalid one
    let short_circuited = defaults_with(
        "litellm_settings:\n  default_internal_user_params:\n    user_email: 5\n",
        BTreeMap::new(),
        "user-1",
        Some("supplied@example.com"),
    )
    .expect("the configured email is never read");
    assert_eq!(
        short_circuited.user_email.as_deref(),
        Some("supplied@example.com")
    );
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/member-row-write-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let lookup = BTreeMap::from([
        ("USER_BUDGET".to_owned(), "40.5".to_owned()),
        ("USER_WINDOW".to_owned(), "30d".to_owned()),
    ]);
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every corpus seed loads");
    let resolved = config
        .sections
        .member_row_write
        .internal_user_defaults(
            config
                .sections
                .auth_user_lookup
                .default_internal_user_params
                .as_ref(),
            "corpus-user",
            None,
        )
        .expect("every corpus seed resolves");
    assert_eq!(resolved.user_id, "corpus-user");
    assert_eq!(resolved.models, vec!["gpt-4o".to_owned()]);
    assert_eq!(resolved.max_budget, Some(money("40.5")));
    assert_eq!(resolved.budget_duration.as_deref(), Some("30d"));
    assert_eq!(resolved.user_email.as_deref(), Some("corpus@example.com"));
}
