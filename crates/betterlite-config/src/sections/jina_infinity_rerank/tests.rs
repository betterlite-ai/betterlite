#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::jina_infinity_rerank::Settings;

const GLOBAL_KEY: &str = "litellm_settings:\n  infinity_key: global\n";

fn load(variables: &[(&str, &str)], source: &str) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .jina_infinity_rerank)
}

fn revealed(key: Option<&SecretString>) -> Option<&str> {
    key.map(ExposeSecret::expose_secret)
}

#[rstest]
#[case::global(&[], GLOBAL_KEY, Some("global"))]
#[case::empty_global(&[], "litellm_settings:\n  infinity_key: ''\n", Some(""))]
#[case::referenced_global(
    &[("SECRET", "from-env")],
    "litellm_settings:\n  infinity_key: os.environ/SECRET\n",
    Some("from-env")
)]
#[case::environment_name_is_left_to_the_call(&[("INFINITY_API_KEY", "env")], GLOBAL_KEY, Some("global"))]
#[case::neither(&[("INFINITY_API_KEY", "env")], "", None)]
fn only_the_global_key_loads(
    #[case] variables: &[(&str, &str)],
    #[case] source: &str,
    #[case] global: Option<&str>,
) {
    let settings = load(variables, source).unwrap();
    assert_eq!(revealed(settings.infinity_key.as_ref()), global);
}

#[test]
fn a_missing_referenced_variable_is_an_error_naming_the_path() {
    let error = load(
        &[],
        "litellm_settings:\n  infinity_key: os.environ/ABSENT\n",
    )
    .unwrap_err();
    assert!(error.to_string().contains("litellm_settings.infinity_key"));
}
