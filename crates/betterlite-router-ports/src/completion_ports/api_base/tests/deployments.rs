#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use rstest::rstest;

use super::deployment_base;

const CONFIG: &str = "
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_base: https://east.example/v1
    model_info:
      id: east
  - model_name: chat
    litellm_params:
      model: openai/gpt-4o
      api_base: https://west.example/v1
    model_info:
      id: west
";

// Both completion and outage lookups must distinguish siblings with the same provider model.
#[rstest]
#[case::east("east", "https://east.example/v1")]
#[case::west("west", "https://west.example/v1")]
fn api_base(#[case] id: &str, #[case] expected: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    assert_eq!(deployment_base(&config, id).as_deref(), Some(expected));
}
