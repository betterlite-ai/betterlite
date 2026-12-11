#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use betterlite_models::decisions::Json;
use betterlite_models::token_rates::deployment::DeploymentPricing;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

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
    assert_eq!(loaded.deployments, vec![DeploymentPricing::default(); 3]);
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
fn a_long_fractional_price_keeps_every_digit() {
    let source = "\
model_list:
  - model_name: precise
    litellm_params:
      model: openai/precise
      input_cost_per_token: 0.1234567890123456789
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(
        loaded.deployments[0].input_token,
        Some(money("0.1234567890123456789"))
    );
}

#[rstest]
#[case::explicit_int("!!int 5")]
#[case::explicit_float("!!float 1e-6")]
fn a_tagged_price_stops_the_load(#[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: tagged\n    litellm_params:\n      model: openai/tagged\n      cost_per_second: {value}\n"
    );
    assert!(matches!(
        settings(&source, &[]),
        Err(ConfigError::Yaml { .. })
    ));
}

#[rstest]
#[case::hex("0x10")]
#[case::octal_prefix("0o10")]
#[case::binary("0b10")]
fn a_radix_price_names_its_path(#[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: radix\n    litellm_params:\n      model: openai/radix\n      cost_per_second: {value}\n"
    );
    match settings(&source, &[]) {
        Err(ConfigError::InvalidScalar { path, .. }) => {
            assert_eq!(path, "model_list.0.litellm_params.cost_per_second");
        }
        other => panic!("a radix price should be an invalid scalar, got {other:?}"),
    }
}

#[test]
fn a_leading_zero_integer_reads_as_decimal_text() {
    let source = "\
model_list:
  - model_name: leading-zero
    litellm_params:
      model: openai/leading-zero
      cost_per_second: 010
";
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(loaded.deployments[0].per_second, Some(money("10")));
}

#[test]
fn a_tiered_pricing_table_is_kept_with_every_tier() {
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
    let Some(Json::List(tiers)) = &loaded.deployments[0].tiered_pricing else {
        panic!("tiered_pricing is kept as its list of tables");
    };
    assert_eq!(tiers.len(), 1);
    let Json::Object(tier) = &tiers[0] else {
        panic!("a tier is kept as a mapping");
    };
    assert_eq!(tier.len(), 3);
    assert_eq!(
        tier.get("input_cost_per_token"),
        Some(&Json::Number(
            Number::from_f64(0.000003_f64).expect("a tier price is finite")
        ))
    );
    assert_eq!(
        tier.get("output_cost_per_token"),
        Some(&Json::Number(
            Number::from_f64(0.000006_f64).expect("a tier price is finite")
        ))
    );
    assert_eq!(
        tier.get("range"),
        Some(&Json::List(vec![
            Json::Number(Number::from(0_u64)),
            Json::Number(Number::from(128_000_u64)),
        ]))
    );
}

#[test]
fn a_search_context_query_table_is_kept_as_a_mapping() {
    let source = "\
model_list:
  - model_name: search
    litellm_params:
      model: openai/search
      search_context_cost_per_query:
        search_context_size_low: 0.005
        search_context_size_high: 0.01
";
    let loaded = settings(source, &[]).unwrap();
    let Some(Json::Object(prices)) = &loaded.deployments[0].search_context_query else {
        panic!("search_context_cost_per_query is kept as its mapping");
    };
    assert_eq!(prices.len(), 2);
    assert_eq!(
        prices.get("search_context_size_low"),
        Some(&Json::Number(
            Number::from_f64(0.005_f64).expect("a size price is finite")
        ))
    );
    assert_eq!(
        prices.get("search_context_size_high"),
        Some(&Json::Number(
            Number::from_f64(0.01_f64).expect("a size price is finite")
        ))
    );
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
