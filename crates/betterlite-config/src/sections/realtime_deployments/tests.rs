#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::realtime_deployments::Settings;

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.realtime_deployments)
}

#[test]
fn reads_each_deployments_realtime_protocol_in_file_order() {
    let source = "\
model_list:
  - model_name: realtime-v1
    litellm_params:
      model: azure/gpt-realtime-20250828-standard
      realtime_protocol: GA
  - model_name: openai-realtime
    litellm_params:
      model: openai/gpt-4o-realtime-preview
      realtime_protocol: beta
  - model_name: realtime-beta
    litellm_params:
      model: azure/gpt-realtime-20250828-standard
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments,
        [Some("GA".to_owned()), Some("beta".to_owned()), None]
    );
}

#[test]
fn resolves_an_environment_reference() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: azure/probe\n      realtime_protocol: os.environ/REALTIME_PROTOCOL\n";
    let loaded = settings(source, &[("REALTIME_PROTOCOL", "GA")]).unwrap();
    assert_eq!(loaded.deployments, [Some("GA".to_owned())]);
    match settings(source, &[]) {
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "REALTIME_PROTOCOL");
            assert_eq!(path, "model_list.0.litellm_params.realtime_protocol");
        }
        other => panic!("a missing variable should fail the load, got {other:?}"),
    }
}

#[test]
fn a_null_protocol_is_none() {
    let source = "\
model_list:
  - model_name: nulled
    litellm_params:
      model: azure/probe
      realtime_protocol: null
  - model_name: unset
    litellm_params:
      model: azure/probe
  - model_name: bare
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(loaded.deployments, [None, None, None]);
}

#[rstest]
#[case::absent("router_settings: {}\n")]
#[case::empty("model_list: []\n")]
fn a_config_without_deployments_has_an_empty_list(#[case] source: &str) {
    let loaded = settings(source, &[]).unwrap();
    assert!(loaded.deployments.is_empty());
}

#[test]
fn an_empty_protocol_is_kept_as_configured() {
    let source = "model_list:\n  - model_name: probe\n    litellm_params:\n      model: azure/probe\n      realtime_protocol: \"\"\n";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(loaded.deployments, [Some(String::new())]);
}

#[rstest]
#[case::integer("1")]
#[case::flag("true")]
#[case::list("[GA]")]
#[case::mapping("{value: GA}")]
fn a_protocol_that_is_not_a_string_names_its_path(#[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: probe\n    litellm_params:\n      model: azure/probe\n      realtime_protocol: {value}\n"
    );
    match settings(&source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.0.litellm_params.realtime_protocol");
        }
        other => panic!("a non-string protocol should be an invalid scalar, got {other:?}"),
    }
}

#[test]
fn a_wrong_type_on_a_later_deployment_names_its_index() {
    let source = "\
model_list:
  - model_name: first
    litellm_params:
      model: azure/first
      realtime_protocol: GA
  - model_name: second
    litellm_params:
      model: azure/second
      realtime_protocol: 1
";
    match settings(source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.1.litellm_params.realtime_protocol");
        }
        other => panic!("a non-string protocol should be an invalid scalar, got {other:?}"),
    }
}

#[test]
fn a_deployment_protocol_set_to_ga_loads_without_the_unsupported_error() {
    let source = "\
model_list:
  - model_name: realtime-v1
    litellm_params:
      model: azure/gpt-realtime-20250828-standard
      api_version: \"2025-08-28\"
      realtime_protocol: GA
";
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let loader = ConfigLoader { lookup };
    let config = match loader.load(source) {
        Ok(config) => config,
        Err(ConfigError::Unsupported { paths }) => {
            panic!("a deployment realtime_protocol should be a known key, got {paths:?}")
        }
        Err(error) => panic!("a deployment realtime_protocol should load, got {error}"),
    };
    assert_eq!(
        config.sections.realtime_deployments.deployments,
        [Some("GA".to_owned())]
    );
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/realtime-deployments-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every realtime-deployments seed loads");
    let expected = match path.file_name().and_then(OsStr::to_str) {
        Some("realtime-deployments-azure-ga.yaml") => vec![Some("GA".to_owned()), None],
        Some("realtime-deployments-null.yaml") => {
            vec![None, None, Some("beta".to_owned())]
        }
        Some(other) => panic!("unexpected realtime-deployments seed {other}"),
        None => panic!("every corpus seed has a file name"),
    };
    assert_eq!(config.sections.realtime_deployments.deployments, expected);
}
