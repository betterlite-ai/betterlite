#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deepinfra_settings::{DEFAULT_MINIMUM_TEMPERATURE, Settings};
use rstest::rstest;

fn settings(source: &str, environment: &[(&str, &str)]) -> Settings {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }
        .load(source)
        .expect("the config loads")
        .sections
        .deepinfra_settings
}

#[rstest]
#[case::unset("", DEFAULT_MINIMUM_TEMPERATURE)]
#[case::value("0.5", 0.5_f64)]
#[case::integer_text("2", 2.0_f64)]
#[case::padded("  0.25  ", 0.25_f64)]
#[case::empty("", DEFAULT_MINIMUM_TEMPERATURE)]
fn deepinfra_minimum_temperature_reads_the_environment(#[case] text: &str, #[case] expected: f64) {
    let loaded = settings("", &[("MIN_NON_ZERO_TEMPERATURE", text)]);
    assert_eq!(
        loaded.min_non_zero_temperature.to_bits(),
        expected.to_bits()
    );
}

#[test]
fn deepinfra_minimum_temperature_rejects_a_non_number() {
    let lookup = BTreeMap::from([(
        String::from("MIN_NON_ZERO_TEMPERATURE"),
        String::from("warm"),
    )]);
    let error = ConfigLoader { lookup }
        .load("")
        .expect_err("a non-number is rejected");
    assert_eq!(
        error.to_string(),
        "environment variable MIN_NON_ZERO_TEMPERATURE must be a number"
    );
}

#[rstest]
#[case::default("", &[], false)]
#[case::yaml_on("litellm_settings:\n  drop_params: true\n", &[], true)]
#[case::yaml_off("litellm_settings:\n  drop_params: false\n", &[], false)]
#[case::environment_on("", &[("LITELLM_DROP_PARAMS", "yes")], true)]
#[case::environment_off("", &[("LITELLM_DROP_PARAMS", "0")], false)]
#[case::empty_environment("", &[("LITELLM_DROP_PARAMS", "")], false)]
#[case::yaml_wins_over_environment(
    "litellm_settings:\n  drop_params: false\n",
    &[("LITELLM_DROP_PARAMS", "true")],
    false
)]
fn deepinfra_drop_params_defaults_to_false(
    #[case] source: &str,
    #[case] environment: &[(&str, &str)],
    #[case] expected: bool,
) {
    assert_eq!(settings(source, environment).drop_params, expected);
}
