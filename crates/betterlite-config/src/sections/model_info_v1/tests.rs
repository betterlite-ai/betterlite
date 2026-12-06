#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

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

fn loaded_from(source: &str, environment: &[(&str, &str)]) -> Result<bool, ConfigError> {
    Ok(ConfigLoader {
        lookup: lookup_of(environment),
    }
    .load(source)?
    .sections
    .model_info_v1
    .infer_model_from_keys)
}

fn credentials(
    source: &str,
    environment: &[(&str, &str)],
) -> Result<Vec<Option<String>>, ConfigError> {
    Ok(ConfigLoader {
        lookup: lookup_of(environment),
    }
    .load(source)?
    .sections
    .model_info_v1
    .deployments
    .into_iter()
    .map(|deployment| deployment.litellm_credential_name)
    .collect())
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

#[rstest]
#[case::quoted_true("general_settings:\n  infer_model_from_keys: \"true\"\n")]
#[case::number("general_settings:\n  infer_model_from_keys: 1\n")]
#[case::list("general_settings:\n  infer_model_from_keys: [true]\n")]
#[case::map("general_settings:\n  infer_model_from_keys: {enabled: true}\n")]
fn rejects_values_outside_the_declared_boolean(#[case] source: &str) {
    let error = loaded_from(source, &[]).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::InvalidScalar { path, .. }
            if path == "general_settings.infer_model_from_keys"
    ));
}

#[test]
fn infer_model_from_keys_default_false() {
    assert!(!loaded("model_list: []\n"));
    assert!(!loaded("general_settings: {}\n"));
}

#[rstest]
#[case::on("true", true)]
#[case::one("1", true)]
#[case::yes("yes", true)]
#[case::off("false", false)]
#[case::zero("0", false)]
#[case::empty_counts_as_unset("", false)]
fn reads_the_flag_from_the_environment(#[case] value: &str, #[case] expected: bool) {
    let source = "general_settings:\n  infer_model_from_keys: os.environ/INFER_MODEL_FROM_KEYS\n";
    assert_eq!(
        loaded_from(source, &[("INFER_MODEL_FROM_KEYS", value)]).unwrap(),
        expected
    );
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
        credentials(source, &[]).unwrap(),
        vec![None, Some("cred-b".to_owned()), Some(String::new())]
    );
}

#[test]
fn credential_name_reads_the_environment() {
    let source = "
model_list:
  - model_name: first
    litellm_params: {litellm_credential_name: os.environ/CREDENTIAL}
";
    assert_eq!(
        credentials(source, &[("CREDENTIAL", "from-env")]).unwrap(),
        vec![Some("from-env".to_owned())]
    );
}

#[test]
fn credential_name_missing_from_the_environment_fails() {
    let source = "
model_list:
  - model_name: first
    litellm_params: {litellm_credential_name: os.environ/CREDENTIAL}
";
    let error = credentials(source, &[]).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::MissingEnvironment { variable, path }
            if variable == "CREDENTIAL"
                && path == "model_list.0.litellm_params.litellm_credential_name"
    ));
}
