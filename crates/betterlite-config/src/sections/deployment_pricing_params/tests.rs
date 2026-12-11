#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use betterlite_models::token_rates::deployment::DeploymentPricing;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::deployment_pricing_params::Settings;

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.deployment_pricing_params)
}

fn money(text: &str) -> Decimal {
    text.parse::<Decimal>().expect("a fixture price parses")
}

#[test]
fn reads_each_deployments_prices_in_file_order() {
    let source = "\
model_list:
  - model_name: sagemaker
    litellm_params:
      model: sagemaker/berri-benchmarking-Llama-2-70b-chat-hf-4
      cost_per_second: 0.000420
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      input_cost_per_token: 0.0000015
      output_cost_per_token: 0.000006
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(loaded.deployments.len(), 2);
    assert_eq!(loaded.deployments[0].per_second, Some(money("0.00042")));
    assert_eq!(loaded.deployments[0].input_token, None);
    assert_eq!(loaded.deployments[1].input_token, Some(money("0.0000015")));
    assert_eq!(loaded.deployments[1].output_token, Some(money("0.000006")));
}

#[test]
fn reads_a_numeric_string_and_an_environment_reference() {
    let source = "\
model_list:
  - model_name: string-priced
    litellm_params:
      model: openai/string-priced
      input_cost_per_token: \"0.00000015\"
  - model_name: env-priced
    litellm_params:
      model: openai/env-priced
      output_cost_per_token: os.environ/OUTPUT_PRICE
";
    let loaded = settings(source, &[("OUTPUT_PRICE", "0.0000050")]).unwrap();
    assert_eq!(loaded.deployments[0].input_token, Some(money("0.00000015")));
    assert_eq!(loaded.deployments[1].output_token, Some(money("0.000005")));
    match settings(source, &[]) {
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "OUTPUT_PRICE");
            assert_eq!(path, "model_list.1.litellm_params.output_cost_per_token");
        }
        other => panic!("a missing price variable should fail the load, got {other:?}"),
    }
}

#[test]
fn a_null_or_absent_price_is_none() {
    let source = "\
model_list:
  - model_name: nulled
    litellm_params:
      model: openai/nulled
      cost_per_second: null
  - model_name: unset
    litellm_params:
      model: openai/unset
  - model_name: bare
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(loaded.deployments, [DeploymentPricing::default(); 3]);
}

#[rstest]
#[case::absent("router_settings: {}\n")]
#[case::empty("model_list: []\n")]
fn a_config_without_deployments_has_an_empty_list(#[case] source: &str) {
    let loaded = settings(source, &[]).unwrap();
    assert!(loaded.deployments.is_empty());
}

#[rstest]
#[case::word("expensive")]
#[case::list("[1]")]
#[case::mapping("{amount: 1}")]
#[case::flag("true")]
fn a_price_that_is_not_a_number_names_its_path(#[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: first\n    litellm_params:\n      model: openai/first\n      cost_per_second: 0.000420\n  - model_name: second\n    litellm_params:\n      model: openai/second\n      cost_per_second: {value}\n"
    );
    match settings(&source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.1.litellm_params.cost_per_second");
        }
        other => panic!("a non-number price should be an invalid scalar, got {other:?}"),
    }
}

#[test]
fn a_tiered_pricing_table_is_claimed_and_the_prices_still_read() {
    let source = "\
model_list:
  - model_name: tiered
    litellm_params:
      model: openai/gpt-4o
      input_cost_per_token: 0.0000015
      tiered_pricing:
        - input_cost_per_token: 0.000003
          output_cost_per_token: 0.000006
          range: [0, 128000]
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(loaded.deployments.len(), 1);
    assert_eq!(loaded.deployments[0].input_token, Some(money("0.0000015")));
}

#[test]
fn the_shipped_sagemaker_deployment_loads_without_the_unsupported_error() {
    let source = "\
model_list:
  - model_name: sagemaker-completion-model
    litellm_params:
      model: sagemaker/berri-benchmarking-Llama-2-70b-chat-hf-4
      cost_per_second: 0.000420
";
    match settings(source, &[]) {
        Ok(loaded) => {
            assert_eq!(loaded.deployments.len(), 1);
            assert_eq!(loaded.deployments[0].per_second, Some(money("0.00042")));
        }
        Err(ConfigError::Unsupported { paths }) => {
            panic!("a deployment cost_per_second should be a known key, got {paths:?}");
        }
        Err(error) => panic!("a deployment cost_per_second should load, got {error}"),
    }
}

// this corpus replay runs under the gate's replays_the_config_yaml_corpus filter, as the sibling modules' replays do
#[rstest]
fn replays_the_config_yaml_corpus(
    #[files("fuzz/corpus/config_yaml/deployment-pricing-params-*")] path: PathBuf,
) {
    let source = fs::read_to_string(&path).expect("every corpus seed is readable");
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }
        .load(&source)
        .expect("every deployment-pricing-params seed loads");
    let loaded = config.sections.deployment_pricing_params.deployments;
    match path.file_name().and_then(OsStr::to_str) {
        Some("deployment-pricing-params-null.yaml") => {
            assert_eq!(loaded.len(), 3);
            assert_eq!(loaded[0], DeploymentPricing::default());
            assert_eq!(loaded[1].output_token, Some(money("0.000006")));
            assert_eq!(loaded[2], DeploymentPricing::default());
        }
        Some("deployment-pricing-params-sagemaker.yaml") => {
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0].per_second, Some(money("0.00042")));
        }
        Some(other) => panic!("unexpected deployment-pricing-params seed {other}"),
        None => panic!("every corpus seed has a file name"),
    }
}
