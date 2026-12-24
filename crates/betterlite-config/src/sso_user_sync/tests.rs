#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;
use serde_json::Number;

use crate::sections::Section;

use super::{Raw, Settings};

fn load(yaml: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let (raw, ignored) = <Raw as Section>::parse(yaml).expect("the configuration parses");
    assert!(ignored.is_empty(), "unexpected unknown keys: {ignored:?}");
    raw.convert(&lookup).expect("the configuration converts")
}

#[test]
fn loads_user_defaults_absent() {
    let settings = load("{}", &[]);
    assert_eq!(settings, Settings::default());
}

#[test]
fn loads_user_defaults() {
    let settings = load(
        "litellm_settings:\n  default_internal_user_params:\n    models: [gpt-4o]\n    max_budget: 5.5\n  max_internal_user_budget: 12.5\n  internal_user_budget_duration: 30d\n",
        &[],
    );
    let defaults = settings
        .default_internal_user_params
        .expect("the configured defaults");
    assert_eq!(
        defaults.values.get("models"),
        Some(&JsonData::Array(vec![JsonData::String(
            "gpt-4o".to_owned()
        )]))
    );
    assert_eq!(
        defaults.values.get("max_budget"),
        Some(&JsonData::Number(Number::from_f64(5.5).unwrap()))
    );
    assert_eq!(
        settings.max_internal_user_budget,
        Some(Number::from_f64(12.5).unwrap())
    );
    assert_eq!(
        settings.internal_user_budget_duration.as_deref(),
        Some("30d")
    );
    assert_eq!(settings.proxy_admin_id, None);
}

#[test]
fn loads_user_defaults_from_environment() {
    let settings = load(
        "litellm_settings:\n  max_internal_user_budget: os.environ/INTERNAL_BUDGET\n",
        &[("INTERNAL_BUDGET", "2.5")],
    );
    assert_eq!(
        settings.max_internal_user_budget,
        Some(Number::from_f64(2.5).unwrap())
    );
}

#[rstest]
#[case::set(&[("PROXY_ADMIN_ID", "admin-1")], Some("admin-1"))]
#[case::empty(&[("PROXY_ADMIN_ID", "")], None)]
#[case::absent(&[], None)]
fn loads_user_defaults_proxy_admin_id(
    #[case] environment: &[(&str, &str)],
    #[case] expected: Option<&str>,
) {
    let settings = load("{}", environment);
    assert_eq!(settings.proxy_admin_id.as_deref(), expected);
}

#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/sso-user-sync-*")] path: PathBuf,
) {
    let yaml = fs::read_to_string(path).expect("every corpus seed is readable");
    let settings = load(&yaml, &[]);
    assert!(settings.default_internal_user_params.is_some());
}
