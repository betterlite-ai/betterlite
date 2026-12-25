#![cfg(test)]

use std::collections::BTreeMap;

use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::sections::passthrough_websocket::Settings;

fn load(yaml: &str) -> Settings {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .expect("the config loads");
    config.sections.passthrough_websocket
}

#[rstest]
#[case::missing("general_settings: {}\n", false)]
#[case::absent_general_settings("model_list: []\n", false)]
#[case::yaml_true(
    "general_settings:\n  enable_openai_websocket_passthrough: true\n",
    true
)]
#[case::yaml_false(
    "general_settings:\n  enable_openai_websocket_passthrough: false\n",
    false
)]
#[case::string_true(
    "general_settings:\n  enable_openai_websocket_passthrough: \"true\"\n",
    true
)]
#[case::string_upper_true(
    "general_settings:\n  enable_openai_websocket_passthrough: TRUE\n",
    true
)]
#[case::string_padded_true(
    "general_settings:\n  enable_openai_websocket_passthrough: \" true \"\n",
    true
)]
#[case::string_false(
    "general_settings:\n  enable_openai_websocket_passthrough: \"false\"\n",
    false
)]
#[case::number_one("general_settings:\n  enable_openai_websocket_passthrough: 1\n", false)]
#[case::string_one(
    "general_settings:\n  enable_openai_websocket_passthrough: \"1\"\n",
    false
)]
#[case::other_text(
    "general_settings:\n  enable_openai_websocket_passthrough: \"yes\"\n",
    false
)]
#[case::yaml_yes_is_a_boolean(
    "general_settings:\n  enable_openai_websocket_passthrough: yes\n",
    true
)]
#[case::null_value(
    "general_settings:\n  enable_openai_websocket_passthrough: null\n",
    false
)]
fn ws_switch_reads_the_setting(#[case] yaml: &str, #[case] expected: bool) {
    assert_eq!(
        load(yaml).enable_websocket_passthrough,
        expected,
        "enable_openai_websocket_passthrough for {yaml:?}"
    );
}

#[test]
fn ws_switch_defaults_off() {
    assert!(!Settings::default().enable_websocket_passthrough);
}
