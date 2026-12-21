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
    .static_eligibility
    .enable_pre_call_checks
}

fn loaded_from(source: &str, environment: &[(&str, &str)]) -> Result<bool, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .static_eligibility
        .enable_pre_call_checks)
}

fn regions(source: &str) -> Result<Vec<Option<String>>, ConfigError> {
    regions_from(source, &[])
}

fn regions_from(
    source: &str,
    environment: &[(&str, &str)],
) -> Result<Vec<Option<String>>, ConfigError> {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    Ok(ConfigLoader { lookup }
        .load(source)?
        .sections
        .static_eligibility
        .deployment_regions)
}

#[rstest]
#[case::absent("router_settings: {}\n", false)]
#[case::off("router_settings:\n  enable_pre_call_checks: false\n", false)]
#[case::on("router_settings:\n  enable_pre_call_checks: true\n", true)]
fn static_eligibility_enable_pre_call_checks_loads(#[case] source: &str, #[case] expected: bool) {
    assert_eq!(loaded(source), expected);
}

#[test]
fn static_eligibility_defaults_when_router_settings_are_absent() {
    assert!(!loaded("model_list: []\n"));
}

#[rstest]
#[case::on("on", true)]
#[case::one("1", true)]
#[case::off("off", false)]
#[case::zero("0", false)]
#[case::empty_counts_as_unset("", false)]
fn static_eligibility_enable_pre_call_checks_reads_the_environment(
    #[case] value: &str,
    #[case] expected: bool,
) {
    let source = "router_settings:\n  enable_pre_call_checks: os.environ/PRE_CALL_CHECKS\n";
    assert_eq!(
        loaded_from(source, &[("PRE_CALL_CHECKS", value)]).unwrap(),
        expected
    );
}

#[test]
fn static_eligibility_enable_pre_call_checks_reports_the_environment() {
    let source = "router_settings:\n  enable_pre_call_checks: os.environ/PRE_CALL_CHECKS\n";
    let missing = loaded_from(source, &[]).unwrap_err();
    assert!(matches!(
        &missing,
        ConfigError::MissingEnvironment { variable, .. } if variable == "PRE_CALL_CHECKS"
    ));
    let unreadable = loaded_from(source, &[("PRE_CALL_CHECKS", "sometimes")]).unwrap_err();
    assert!(matches!(unreadable, ConfigError::Environment { .. }));
    assert_eq!(
        unreadable.to_string(),
        "environment variable PRE_CALL_CHECKS must be a bool"
    );
}

#[test]
fn static_eligibility_deployment_regions_default_to_empty() {
    assert_eq!(regions("router_settings: {}\n").unwrap(), Vec::new());
    assert_eq!(regions("model_list: []\n").unwrap(), Vec::new());
}

#[test]
fn static_eligibility_deployment_regions_load_in_file_order() {
    let source = "model_list:
  - model_name: first
    litellm_params:
      model: openai/gpt-4o
      region_name: eu
  - model_name: absent
    litellm_params:
      model: openai/gpt-4o
  - model_name: nulled
    litellm_params:
      model: openai/gpt-4o
      region_name: null
  - model_name: second
    litellm_params:
      model: openai/gpt-4o
      region_name: us
";
    let loaded = regions(source).unwrap();
    assert_eq!(
        loaded.iter().map(Option::as_deref).collect::<Vec<_>>(),
        [Some("eu"), None, None, Some("us")]
    );
}

#[test]
fn static_eligibility_deployment_regions_resolve_the_environment() {
    let source = "model_list:
  - model_name: env
    litellm_params:
      region_name: os.environ/MODEL_REGION
";
    let loaded = regions_from(source, &[("MODEL_REGION", "eu")]).unwrap();
    assert_eq!(loaded, vec![Some("eu".to_owned())]);
    let missing = regions_from(source, &[]).unwrap_err();
    assert!(matches!(
        &missing,
        ConfigError::MissingEnvironment { variable, path }
            if variable == "MODEL_REGION"
                && path == "model_list.0.litellm_params.region_name"
    ));
}

#[rstest]
#[case::integer("1")]
#[case::boolean("true")]
#[case::float("1.5")]
#[case::list("[eu]")]
#[case::map("{name: eu}")]
fn static_eligibility_deployment_regions_report_other_types(#[case] value: &str) {
    let source = format!(
        "model_list:
  - model_name: first
    litellm_params:
      model: openai/gpt-4o
      region_name: eu
  - model_name: second
    litellm_params:
      region_name: {value}
"
    );
    let error = regions(&source).unwrap_err();
    assert!(matches!(
        &error,
        ConfigError::InvalidScalar { path, .. }
            if path == "model_list.1.litellm_params.region_name"
    ));
    assert_eq!(
        error.to_string(),
        "invalid scalar at model_list.1.litellm_params.region_name"
    );
}
