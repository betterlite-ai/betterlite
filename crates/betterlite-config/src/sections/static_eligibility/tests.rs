#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::static_eligibility::Settings;

fn settings(source: &str, lookup: BTreeMap<String, String>) -> Result<Settings, ConfigError> {
    let config = ConfigLoader { lookup }.load(source)?;
    Ok(config.sections.static_eligibility.clone())
}

#[test]
fn static_eligibility_enable_pre_call_checks_loads() {
    let absent = settings("router_settings: {}\n", BTreeMap::new()).unwrap();
    assert_eq!(absent, Settings::default());
    let off = settings(
        "router_settings:\n  enable_pre_call_checks: false\n",
        BTreeMap::new(),
    )
    .unwrap();
    assert!(!off.enable_pre_call_checks);
    let on = settings(
        "router_settings:\n  enable_pre_call_checks: true\n",
        BTreeMap::new(),
    )
    .unwrap();
    assert!(on.enable_pre_call_checks);
}

#[test]
fn static_eligibility_defaults_when_router_settings_are_absent() {
    assert!(
        !settings("model_list: []\n", BTreeMap::new())
            .unwrap()
            .enable_pre_call_checks
    );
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
        settings(
            source,
            BTreeMap::from([("PRE_CALL_CHECKS".to_owned(), value.to_owned())])
        )
        .unwrap()
        .enable_pre_call_checks,
        expected
    );
}

#[test]
fn static_eligibility_enable_pre_call_checks_reports_the_environment() {
    let source = "router_settings:\n  enable_pre_call_checks: os.environ/PRE_CALL_CHECKS\n";
    let missing = settings(source, BTreeMap::new()).unwrap_err();
    assert!(matches!(
        &missing,
        ConfigError::MissingEnvironment { variable, .. } if variable == "PRE_CALL_CHECKS"
    ));
    let unreadable = settings(
        source,
        BTreeMap::from([("PRE_CALL_CHECKS".to_owned(), "sometimes".to_owned())]),
    )
    .unwrap_err();
    assert!(matches!(unreadable, ConfigError::Environment { .. }));
    assert_eq!(
        unreadable.to_string(),
        "environment variable PRE_CALL_CHECKS must be a bool"
    );
}

#[test]
fn static_eligibility_deployment_regions_default_to_empty() {
    assert_eq!(
        settings("router_settings: {}\n", BTreeMap::new())
            .unwrap()
            .deployment_regions,
        Vec::new()
    );
    assert_eq!(
        settings("model_list: []\n", BTreeMap::new())
            .unwrap()
            .deployment_regions,
        Vec::new()
    );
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
    let loaded = settings(source, BTreeMap::new())
        .unwrap()
        .deployment_regions;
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
    let loaded = settings(
        source,
        BTreeMap::from([("MODEL_REGION".to_owned(), "eu".to_owned())]),
    )
    .unwrap()
    .deployment_regions;
    assert_eq!(loaded, vec![Some("eu".to_owned())]);
    let missing = settings(source, BTreeMap::new()).unwrap_err();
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
    let error = settings(&source, BTreeMap::new()).unwrap_err();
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
