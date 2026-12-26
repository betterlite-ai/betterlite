#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use rstest::rstest;
use serde_json::json;

use super::set_litellm_setting;

fn config(text: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(text).unwrap()
}

#[rstest]
#[case::missing(
    r#"{"model_list":[]}"#,
    r#"{"model_list":[],"litellm_settings":{"public_agent_groups":["a-1"]}}"#
)]
#[case::null(
    r#"{"litellm_settings":null}"#,
    r#"{"litellm_settings":{"public_agent_groups":["a-1"]}}"#
)]
#[case::kept_keys(
    r#"{"litellm_settings":{"drop_params":true,"public_agent_groups":["old"]}}"#,
    r#"{"litellm_settings":{"drop_params":true,"public_agent_groups":["a-1"]}}"#
)]
fn the_key_lands_in_the_litellm_settings_section(#[case] before: &str, #[case] after: &str) {
    let mut values = config(before);
    set_litellm_setting(&mut values, "public_agent_groups", json!(["a-1"])).unwrap();
    assert_eq!(values, config(after));
}

#[test]
fn a_section_that_is_not_an_object_names_what_it_found() {
    let mut values = config(r#"{"litellm_settings":5}"#);
    let failure = set_litellm_setting(&mut values, "public_agent_groups", json!([])).unwrap_err();
    assert_eq!(
        failure.to_string(),
        "litellm_settings must be an object, got 5"
    );
}
