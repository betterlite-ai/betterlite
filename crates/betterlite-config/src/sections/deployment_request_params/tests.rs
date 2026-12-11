#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::deployment_request_params::{DeploymentRequestParams, Settings};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.deployment_request_params)
}

fn effort(value: &str) -> DeploymentRequestParams {
    DeploymentRequestParams {
        reasoning_effort: Some(value.to_owned()),
    }
}

#[test]
fn reads_each_deployments_reasoning_effort_in_file_order() {
    let source = "\
model_list:
  - model_name: low
    litellm_params:
      model: openai/gpt-5-low
      reasoning_effort: low
  - model_name: luna
    litellm_params:
      model: openai/gpt-6-luna
      reasoning_effort: none
  - model_name: high
    litellm_params:
      model: openai/gpt-5-high
      reasoning_effort: high
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments,
        [effort("low"), effort("none"), effort("high")]
    );
}

#[test]
fn resolves_an_environment_reference() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      reasoning_effort: os.environ/REASONING_EFFORT\n";
    let loaded = settings(source, &[("REASONING_EFFORT", "medium")]).unwrap();
    assert_eq!(loaded.deployments, [effort("medium")]);
    match settings(source, &[]) {
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "REASONING_EFFORT");
            assert_eq!(path, "model_list.0.litellm_params.reasoning_effort");
        }
        other => panic!("a missing variable should fail the load, got {other:?}"),
    }
}

#[test]
fn a_null_or_absent_effort_is_none() {
    let source = "\
model_list:
  - model_name: nulled
    litellm_params:
      model: openai/nulled
      reasoning_effort: null
  - model_name: unset
    litellm_params:
      model: openai/unset
  - model_name: bare
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments,
        [
            DeploymentRequestParams::default(),
            DeploymentRequestParams::default(),
            DeploymentRequestParams::default()
        ]
    );
}

#[rstest]
#[case::absent("router_settings: {}\n")]
#[case::empty("model_list: []\n")]
fn a_config_without_deployments_has_an_empty_list(#[case] source: &str) {
    let loaded = settings(source, &[]).unwrap();
    assert!(loaded.deployments.is_empty());
}

#[test]
fn an_empty_effort_is_kept_as_configured() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      reasoning_effort: \"\"\n";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments,
        [DeploymentRequestParams {
            reasoning_effort: Some(String::new())
        }]
    );
}

#[rstest]
#[case::integer("1")]
#[case::flag("true")]
#[case::list("[low]")]
#[case::mapping("{value: low}")]
fn an_effort_that_is_not_a_string_names_its_path(#[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: probe\n    litellm_params:\n      model: openai/probe\n      reasoning_effort: {value}\n"
    );
    match settings(&source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.0.litellm_params.reasoning_effort");
        }
        other => panic!("a non-string effort should be an invalid scalar, got {other:?}"),
    }
}

#[test]
fn a_wrong_type_on_a_later_deployment_names_its_index() {
    let source = "\
model_list:
  - model_name: first
    litellm_params:
      model: openai/first
      reasoning_effort: low
  - model_name: second
    litellm_params:
      model: openai/second
      reasoning_effort: 1
";
    match settings(source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.1.litellm_params.reasoning_effort");
        }
        other => panic!("a non-string effort should be an invalid scalar, got {other:?}"),
    }
}

#[test]
fn a_shipped_gpt_6_luna_deployment_loads_without_the_unsupported_error() {
    let source = "\
model_list:
  - model_name: gpt-6-luna
    litellm_params:
      model: openai/gpt-6-luna
      reasoning_effort: none
      api_key: os.environ/OPENAI_API_KEY
";
    let lookup = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-test".to_owned())]);
    let loader = ConfigLoader { lookup };
    let config = match loader.load(source) {
        Ok(config) => config,
        Err(ConfigError::Unsupported { paths }) => {
            panic!("a deployment reasoning_effort should be a known key, got {paths:?}")
        }
        Err(error) => panic!("a deployment reasoning_effort should load, got {error}"),
    };
    assert_eq!(
        config.sections.deployment_request_params.deployments,
        [effort("none")]
    );
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/deployment-request-params-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every deployment-request-params seed loads");
    let loaded = config.sections.deployment_request_params.deployments;
    match path.file_name().and_then(OsStr::to_str) {
        Some("deployment-request-params-efforts.yaml") => {
            assert_eq!(loaded, [effort("low"), effort("none"), effort("high")]);
        }
        Some("deployment-request-params-null.yaml") => {
            assert_eq!(
                loaded,
                [
                    DeploymentRequestParams::default(),
                    DeploymentRequestParams::default(),
                    DeploymentRequestParams::default()
                ]
            );
        }
        Some(other) => panic!("unexpected deployment-request-params seed {other}"),
        None => panic!("every corpus seed has a file name"),
    }
}
