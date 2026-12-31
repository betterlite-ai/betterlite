#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::{ConfigError, ConfigLoader};
use crate::sections::passthrough_request_policies::Settings;

fn load(source: &str, variables: &[(&str, &str)]) -> Result<Settings, ConfigError> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.passthrough_request_policies)
}

#[test]
fn loads_the_request_timeout() {
    let settings = load(
        "general_settings:\n  pass_through_request_timeout: 45.5\n",
        &[],
    )
    .unwrap();
    assert_eq!(settings.request_timeout.to_bits(), 45.5_f64.to_bits());
}

#[rstest]
#[case::absent("general_settings: {}\n", 600.0_f64)]
#[case::empty_document("{}\n", 600.0_f64)]
#[case::explicit_null("general_settings:\n  pass_through_request_timeout: ~\n", 600.0_f64)]
#[case::integer("general_settings:\n  pass_through_request_timeout: 30\n", 30.0_f64)]
#[case::fraction(
    "general_settings:\n  pass_through_request_timeout: 12.25\n",
    12.25_f64
)]
#[case::zero("general_settings:\n  pass_through_request_timeout: 0\n", 0.0_f64)]
#[case::negative("general_settings:\n  pass_through_request_timeout: -5\n", -5.0_f64)]
#[case::quoted_number(
    "general_settings:\n  pass_through_request_timeout: \"30\"\n",
    30.0_f64
)]
fn resolves_values_and_absence(#[case] source: &str, #[case] expected: f64) {
    assert_eq!(
        load(source, &[]).unwrap().request_timeout.to_bits(),
        expected.to_bits()
    );
}

#[rstest]
#[case::environment("40.5", 40.5_f64)]
#[case::empty_environment("", 600.0_f64)]
fn resolves_an_environment_reference(#[case] variable: &str, #[case] expected: f64) {
    let source =
        "general_settings:\n  pass_through_request_timeout: os.environ/PASS_THROUGH_TIMEOUT\n";
    let settings = load(source, &[("PASS_THROUGH_TIMEOUT", variable)]).unwrap();
    assert_eq!(settings.request_timeout.to_bits(), expected.to_bits());
}

#[rstest]
#[case::boolean("general_settings:\n  pass_through_request_timeout: true\n")]
#[case::not_a_number("general_settings:\n  pass_through_request_timeout: soon\n")]
fn refuses_a_value_that_is_not_a_number(#[case] source: &str) {
    drop(load(source, &[]).unwrap_err());
}

#[test]
fn the_shipped_valid_seed_loads() {
    let source = include_str!("../../../fuzz/corpus/config_yaml/passthrough-valid.yaml");
    assert_eq!(
        load(source, &[]).unwrap().request_timeout.to_bits(),
        45.5_f64.to_bits()
    );
}

#[test]
fn the_shipped_invalid_seed_is_refused() {
    let source = include_str!("../../../fuzz/corpus/config_yaml/passthrough-invalid.yaml");
    drop(load(source, &[]).unwrap_err());
}

#[test]
fn the_default_settings_use_six_hundred_seconds() {
    assert_eq!(
        Settings::default().request_timeout.to_bits(),
        600.0_f64.to_bits()
    );
}

const AGENT_RUNTIME_KEY: &str = "general_settings:\n  disable_bedrock_agent_runtime_passthrough: ";

#[rstest]
#[case::explicit_null("~", false)]
#[case::flag_on("true", true)]
#[case::flag_off("false", false)]
#[case::text_true("\"true\"", true)]
#[case::padded_upper_text("\"  TRUE \"", true)]
#[case::text_false("\"false\"", false)]
#[case::text_yes("\"yes\"", false)]
#[case::text_one("\"1\"", false)]
#[case::text_maybe("\"maybe\"", false)]
#[case::text_no("\"no\"", false)]
#[case::empty_text("\"\"", false)]
fn reads_the_agent_runtime_flag(#[case] value: &str, #[case] expected: bool) {
    let source = format!("{AGENT_RUNTIME_KEY}{value}\n");
    assert_eq!(
        load(&source, &[]).unwrap().bedrock_agent_runtime_disabled,
        expected
    );
}

#[test]
fn an_absent_agent_runtime_flag_leaves_the_route_open() {
    assert!(
        !load("general_settings: {}\n", &[])
            .unwrap()
            .bedrock_agent_runtime_disabled
    );
}

#[rstest]
#[case::environment_true("true", true)]
#[case::environment_yes("yes", true)]
#[case::environment_false("false", false)]
#[case::empty_environment("", false)]
fn resolves_the_agent_runtime_flag_from_the_environment(
    #[case] variable: &str,
    #[case] expected: bool,
) {
    let source = format!("{AGENT_RUNTIME_KEY}os.environ/AGENT_RUNTIME_OFF\n");
    let settings = load(&source, &[("AGENT_RUNTIME_OFF", variable)]).unwrap();
    assert_eq!(settings.bedrock_agent_runtime_disabled, expected);
}

#[rstest]
#[case::number("1", "")]
#[case::list("[true]", "")]
#[case::object("{name: true}", "")]
#[case::unset_environment("os.environ/AGENT_RUNTIME_UNSET", "")]
#[case::unreadable_environment("os.environ/AGENT_RUNTIME_OFF", "maybe")]
fn refuses_an_agent_runtime_flag_it_cannot_read(#[case] value: &str, #[case] variable: &str) {
    let source = format!("{AGENT_RUNTIME_KEY}{value}\n");
    drop(load(&source, &[("AGENT_RUNTIME_OFF", variable)]).unwrap_err());
}

#[test]
fn the_default_settings_leave_the_agent_runtime_open() {
    assert!(!Settings::default().bedrock_agent_runtime_disabled);
}
