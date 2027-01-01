#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::nested::{HoursUtc, Weekday};
use betterlite_models::token_rates::deployment::DeploymentPricing;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::Number;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::deployment_pricing_params::{OffPeakWindow, Settings};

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
fn configured_image_rates() {
    let source = "
model_list:
  - model_name: plain
  - model_name: images
    model_info:
      input_cost_per_image: 0.02
      output_cost_per_image: os.environ/IMAGE_PRICE
      input_cost_per_pixel: 0.000001
      output_cost_per_pixel: 0.000002
      input_cost_per_image_token: 0.000003
      output_cost_per_image_token: 0.000004
      output_cost_per_image_512: 0.05
      output_cost_per_image_1024: 0.10
      output_cost_per_image_1536: 0.15
  - model_name: free
    model_info: {output_cost_per_image: 0.16}
    litellm_params: {output_cost_per_image: 0}
";
    let price = "0.1600000000000000001";
    let loaded = settings(source, &[("IMAGE_PRICE", price)]).unwrap();
    assert_eq!(loaded.deployments[1], DeploymentPricing::default());
    let configured = |index| loaded.configured_prices(index, None).unwrap().params;
    assert_eq!(configured(0), DeploymentPricing::default());
    let image = configured(1);
    assert_eq!(image.input_image, Some(money("0.02")));
    assert_eq!(image.output_image, Some(money(price)));
    assert_eq!(image.input_pixel, Some(money("0.000001")));
    assert_eq!(image.output_pixel, Some(money("0.000002")));
    assert_eq!(image.input_image_token, Some(money("0.000003")));
    assert_eq!(image.output_image_token, Some(money("0.000004")));
    assert_eq!(image.output_image_512, Some(money("0.05")));
    assert_eq!(image.output_image_1024, Some(money("0.10")));
    assert_eq!(image.output_image_1536, Some(money("0.15")));
    assert_eq!(configured(2).output_image, Some(Decimal::ZERO));
}

#[rstest]
#[case::text("output_cost_per_image", "expensive")]
#[case::list("output_cost_per_image_1024", "[1]")]
#[case::object("input_cost_per_pixel", "{rate: 1}")]
fn invalid_image_rate(#[case] key: &str, #[case] value: &str) {
    let source = format!(
        "model_list:\n  - model_name: plain\n  - model_name: images\n    model_info: {{{key}: {value}}}\n"
    );
    let error = settings(&source, &[]).unwrap_err();
    let ConfigError::InvalidScalar { path, .. } = error else {
        panic!("expected an invalid price, got {error:?}");
    };
    assert_eq!(path, format!("model_list.1.model_info.{key}"));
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
#[case::hex("0x10")]
#[case::octal_prefix("0o10")]
#[case::binary("0b10")]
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
      input_cost_per_token: 0.0000015
      tiered_pricing:
        - input_cost_per_token: 0.000003
          output_cost_per_token: 0.000006
          range: [0, 128000]
";
    let loaded = settings(source, &[]).unwrap();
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
            Number::from_f64(0.000_003_f64).expect("a tier price is finite")
        ))
    );
    assert_eq!(
        tier.get("output_cost_per_token"),
        Some(&Json::Number(
            Number::from_f64(0.000_006_f64).expect("a tier price is finite")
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

#[test]
fn an_unknown_litellm_params_key_stays_unsupported() {
    let source = "\
model_list:
  - model_name: priced
    litellm_params:
      model: openai/priced
      input_cost_per_token: 0.0000015
      not_a_price: 5
";
    match settings(source, &[]) {
        Err(ConfigError::Unsupported { paths }) => {
            assert_eq!(paths, ["model_list.0.litellm_params.not_a_price"]);
        }
        other => panic!("an unknown litellm_params key should stay unsupported, got {other:?}"),
    }
}

#[test]
fn keeps_off_peak_rates_on_their_own_deployment() {
    let source =
        include_str!("../../../fuzz/corpus/config_yaml/deployment-pricing-params-off-peak.yaml");
    let loaded = settings(source, &[]).unwrap();
    assert_eq!(loaded.off_peak.len(), 3);
    assert_eq!(loaded.off_peak[0], None);
    assert_eq!(loaded.off_peak[2], None);
    let schedule = loaded.off_peak[1].as_ref().unwrap();
    assert_eq!(
        schedule.hours_utc,
        Some(HoursUtc::One("00:00-00:00".to_owned()))
    );
    assert_eq!(schedule.weekday_timezone.as_deref(), Some("Asia/Tokyo"));
    assert_eq!(
        schedule.windows.as_deref().unwrap(),
        [OffPeakWindow {
            hours_utc: Some(HoursUtc::Many(vec![
                "22:00-00:00".to_owned(),
                "01:00-03:00".to_owned()
            ])),
            weekdays: Some(vec![Weekday::Saturday, Weekday::Sunday]),
        }]
    );
    assert_eq!(schedule.input_cost_per_token, Some(money("0.0000001")));
    assert_eq!(schedule.output_cost_per_token, Some(money("0.0000002")));
    assert_eq!(schedule.cache_read_input_token_cost, Some(Decimal::ZERO));
    assert_eq!(
        schedule.cache_create_token,
        Some(money("0.0000001234567890123456789"))
    );
    assert_eq!(schedule.output_reasoning_token, Some(money("0.000001")));
    assert_eq!(loaded.deployments[1].output_token, Some(money("0.0000006")));
    let prices = loaded.configured_prices(1, None).unwrap();
    assert!(prices.inherits_base_rates());
    let encoded = serde_json::to_string(&prices).unwrap();
    assert!(encoded.contains("cache_read_input_token_cost"));
}

#[test]
fn configured_prices_keep_the_schedule_and_prefer_parameter_rates() {
    let source = "
model_list:
  - model_name: plain
  - model_name: scheduled
    model_info: {off_peak_pricing: {hours_utc: '00:00-00:00', input_cost_per_token: 0.0000001}}
    litellm_params: {input_cost_per_token: 0}
";
    let loaded = settings(source, &[]).unwrap();
    let declared = Some(money("0.000001"));
    let plain = loaded.configured_prices(0, declared).unwrap();
    assert_eq!(plain.params.input_token, declared);
    assert!(!plain.inherits_base_rates());
    let scheduled = loaded.configured_prices(1, declared).unwrap();
    assert_eq!(scheduled.params.input_token, Some(Decimal::ZERO));
    let encoded = serde_json::to_vec(&scheduled).unwrap();
    let fields = serde_json::from_slice::<JsonObject>(&encoded).unwrap();
    assert_eq!(fields.len(), 2);
    assert!(fields.contains_key("input_cost_per_token"));
    let Json::Object(block) = &fields["off_peak_pricing"] else {
        panic!("a schedule must remain nested under off_peak_pricing");
    };
    assert_eq!(
        block.get("hours_utc"),
        Some(&Json::Text("00:00-00:00".to_owned()))
    );
    assert!(!block.contains_key("cache_read_input_token_cost"));
    assert!(!block.contains_key("windows"));
    let empty = loaded.configured_prices(0, None).unwrap();
    assert_eq!(serde_json::to_string(&empty).unwrap(), "{}");
    assert!(!empty.inherits_base_rates());
    assert!(loaded.configured_prices(2, declared).is_none());
}

#[rstest]
#[case::schedule_only("{}", true)]
#[case::zero_input("{input_cost_per_token: 0}", false)]
#[case::input_duration("{input_cost_per_second: 0.0008}", false)]
#[case::duration("{cost_per_second: 0.001}", false)]
#[case::tier(
    "{tiered_pricing: [{range: [0, 1000], input_cost_per_token: 0.002}]}",
    false
)]
#[case::output_only("{output_cost_per_token: 0.002}", true)]
fn scheduled_prices_inherit_only_missing_base_rates(#[case] params: &str, #[case] inherit: bool) {
    let source = format!(
        "model_list:\n  - model_name: scheduled\n    model_info:\n      off_peak_pricing: {{hours_utc: '00:00-00:00', input_cost_per_token: 0.0001}}\n    litellm_params: {params}\n"
    );
    let loaded = settings(&source, &[]).unwrap();
    let prices = loaded.configured_prices(0, None).unwrap();
    assert_eq!(prices.inherits_base_rates(), inherit);
    let with_input = loaded.configured_prices(0, Some(Decimal::ZERO)).unwrap();
    assert!(!with_input.inherits_base_rates());
}

#[test]
fn resolves_off_peak_rates_from_the_environment() {
    let source = "
model_list:
  - model_name: scheduled
    model_info:
      off_peak_pricing:
        input_cost_per_token: os.environ/NIGHT_PRICE
        output_cost_per_token: null
        windows: null
";
    let loaded = settings(source, &[("NIGHT_PRICE", "0.0000002")]).unwrap();
    let schedule = loaded.off_peak[0].as_ref().unwrap();
    assert_eq!(schedule.input_cost_per_token, Some(money("0.0000002")));
    assert_eq!(schedule.output_cost_per_token, None);
    assert_eq!(schedule.hours_utc, None);
    assert_eq!(schedule.windows, None);
    match settings(source, &[]) {
        Err(ConfigError::MissingEnvironment { variable, path }) => {
            assert_eq!(variable, "NIGHT_PRICE");
            assert_eq!(
                path,
                "model_list.0.model_info.off_peak_pricing.input_cost_per_token"
            );
        }
        other => panic!("missing deployment price should name its path, got {other:?}"),
    }
}

#[test]
fn nonmatching_windows_keep_the_standard_rate() {
    let source = "
model_list:
  - model_name: standard
    litellm_params: {input_cost_per_token: 0.000001}
    model_info:
      off_peak_pricing:
        input_cost_per_token: 0
        windows:
          - {}
          - {hours_utc: os.environ/HOURS, weekdays: [8, Someday]}
";
    let loaded = settings(source, &[("HOURS", "00:00-00:00")]).unwrap();
    let prices = loaded.configured_prices(0, None).unwrap();
    assert_eq!(prices.params.input_token, Some(money("0.000001")));
    let schedule = prices.off_peak_pricing.unwrap();
    assert_eq!(schedule.input_cost_per_token, Some(Decimal::ZERO));
    assert_eq!(
        serde_json::to_string(&schedule.windows).unwrap(),
        r#"[{},{"hours_utc":"00:00-00:00","weekdays":[]}]"#
    );
}

#[test]
fn resolves_hours_and_timezone_in_flat_and_weekday_windows() {
    let source = "
model_list:
  - model_name: scheduled
    model_info:
      off_peak_pricing:
        hours_utc: os.environ/NIGHT
        weekday_timezone: os.environ/ZONE
        windows:
          - hours_utc: [os.environ/NIGHT, '13:00-14:00']
            weekdays: [8, Monday, Someday]
";
    let hours = "01:00-04:00";
    let variables = [("NIGHT", hours), ("ZONE", "Asia/Seoul")];
    let loaded = settings(source, &variables).unwrap();
    let schedule = loaded.off_peak[0].as_ref().unwrap();
    assert_eq!(schedule.hours_utc, Some(HoursUtc::One(hours.to_owned())));
    assert_eq!(schedule.weekday_timezone.as_deref(), Some("Asia/Seoul"));
    let window = &schedule.windows.as_deref().unwrap()[0];
    assert_eq!(window.weekdays, Some(vec![Weekday::Monday]));
    assert_eq!(
        window.hours_utc,
        Some(HoursUtc::Many(vec![
            hours.to_owned(),
            "13:00-14:00".to_owned()
        ]))
    );
}

#[rstest]
#[case::params(
    "litellm_params: {off_peak_pricing: {}}",
    "litellm_params.off_peak_pricing"
)]
#[case::info("model_info: {off_peak_prices: {}}", "model_info.off_peak_prices")]
fn unrecognized_price_keys_stay_unsupported(#[case] row: &str, #[case] field: &str) {
    let source = format!("model_list:\n  - model_name: priced\n    {row}\n");
    match settings(&source, &[]) {
        Err(ConfigError::Unsupported { paths }) => {
            assert_eq!(paths, [format!("model_list.0.{field}")]);
        }
        other => panic!("unexpected price key should stay unsupported, got {other:?}"),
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
    let prices = config.sections.deployment_pricing_params;
    let loaded = prices.deployments;
    match path.file_name().and_then(OsStr::to_str) {
        Some("deployment-pricing-params-off-peak.yaml") => {
            let schedule = prices.off_peak[1].as_ref().unwrap();
            assert_eq!(schedule.input_cost_per_token, Some(money("0.0000001")));
            assert_eq!(loaded[1].output_token, Some(money("0.0000006")));
        }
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
