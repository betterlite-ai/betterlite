#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use rstest::rstest;

use crate::loader::ConfigLoader;
use crate::types::{Config, LoadedDocument};

fn load(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("a valid config")
}

fn object_keys(object: &ConfigObject) -> Vec<&str> {
    object.keys().map(String::as_str).collect()
}

fn text(value: &str) -> ConfigValue {
    ConfigValue::Text(value.to_owned())
}

fn deployment_params(config: &Config, index: usize) -> &ConfigObject {
    let Some(ConfigValue::List(entries)) = config.document.values.get("model_list") else {
        panic!("model_list stays a list");
    };
    let Some(ConfigValue::Object(deployment)) = entries.get(index) else {
        panic!("the deployment stays an object");
    };
    let Some(ConfigValue::Object(params)) = deployment.get("litellm_params") else {
        panic!("litellm_params stays an object");
    };
    params
}

#[test]
fn the_document_holds_the_top_level_map_and_general_settings() {
    let config = load(
        "general_settings:\n  master_key: oracle-master\n  enforce_fallback_model_access: true\nlitellm_settings:\n  drop_params: true\n",
    );
    let general_settings = ConfigObject::from([
        (
            String::from("master_key"),
            ConfigValue::Text(String::from("oracle-master")),
        ),
        (
            String::from("enforce_fallback_model_access"),
            ConfigValue::Bool(true),
        ),
    ]);
    assert_eq!(
        config.document.values.get("general_settings"),
        Some(&ConfigValue::Object(general_settings.clone()))
    );
    assert_eq!(config.document.general_settings, general_settings);
    assert_eq!(
        config.document.values.get("litellm_settings"),
        Some(&ConfigValue::Object(ConfigObject::from([(
            String::from("drop_params"),
            ConfigValue::Bool(true),
        )])))
    );
}

#[test]
fn a_reference_stays_literal_in_the_document_copy() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([(
            String::from("B4171_MASTER_KEY"),
            String::from("resolved-master"),
        )]),
    }
    .load("general_settings:\n  master_key: os.environ/B4171_MASTER_KEY\n")
    .expect("a valid config");
    assert_eq!(
        config.document.general_settings.get("master_key"),
        Some(&ConfigValue::Text(String::from(
            "os.environ/B4171_MASTER_KEY"
        )))
    );
}

#[test]
fn nested_objects_keep_the_file_key_order() {
    let config = load(
        "litellm_settings:\n  num_retries: 3\n  drop_params: true\ngeneral_settings:\n  master_key: oracle-master\n  enforce_fallback_model_access: true\n",
    );
    assert_eq!(
        object_keys(&config.document.values),
        ["litellm_settings", "general_settings"]
    );
    let Some(ConfigValue::Object(litellm_settings)) =
        config.document.values.get("litellm_settings")
    else {
        panic!("litellm_settings stays an object");
    };
    assert_eq!(
        object_keys(litellm_settings),
        ["num_retries", "drop_params"]
    );
    let Some(ConfigValue::Object(general_settings)) =
        config.document.values.get("general_settings")
    else {
        panic!("general_settings stays an object");
    };
    assert_eq!(
        object_keys(general_settings),
        ["master_key", "enforce_fallback_model_access"]
    );
}

#[test]
fn document_preserves_signed_and_float_values() {
    let document = LoadedDocument::from_source("negative: -3\nfraction: 1.5\n")
        .expect("scalar values are valid YAML");
    assert!(
        matches!(document.values.get("negative"), Some(ConfigValue::Number(number)) if number.as_i64() == Some(-3))
    );
    assert!(
        matches!(document.values.get("fraction"), Some(ConfigValue::Number(number)) if number.as_f64() == Some(1.5_f64))
    );
}

#[test]
fn merge_keys_follow_pyyaml_order() {
    let config = load(
        "model_list:\n  - model_name: base\n    litellm_params: &base\n      api_key: base-key\n      api_base: https://base.example\n      model: openai/gpt-4o\n  - model_name: merged\n    litellm_params:\n      <<: *base\n      api_version: \"2024-01-01\"\n      api_key: own-key\n",
    );
    let params = deployment_params(&config, 1);
    assert_eq!(
        object_keys(params),
        ["api_key", "api_base", "model", "api_version"]
    );
    assert_eq!(params.get("api_key"), Some(&text("own-key")));
    assert_eq!(params.get("api_base"), Some(&text("https://base.example")));
    assert_eq!(params.get("model"), Some(&text("openai/gpt-4o")));
    assert_eq!(params.get("api_version"), Some(&text("2024-01-01")));
}

#[test]
fn merge_keys_apply_in_document_order() {
    let config = load(
        "model_list:\n  - model_name: creds\n    litellm_params: &creds\n      api_key: creds-key\n      api_base: https://creds.example\n  - model_name: limits\n    litellm_params: &limits\n      timeout: \"30\"\n      api_key: limits-key\n  - model_name: merged\n    litellm_params:\n      <<: *creds\n      <<: *limits\n      model: openai/gpt-4o\n      api_base: https://own.example\n",
    );
    let params = deployment_params(&config, 2);
    assert_eq!(
        object_keys(params),
        ["api_key", "api_base", "timeout", "model"]
    );
    assert_eq!(params.get("api_key"), Some(&text("limits-key")));
    assert_eq!(params.get("api_base"), Some(&text("https://own.example")));
    assert_eq!(params.get("timeout"), Some(&text("30")));
    assert_eq!(params.get("model"), Some(&text("openai/gpt-4o")));
}

#[test]
fn merge_lists_take_later_entries_first() {
    let config = load(
        "model_list:\n  - model_name: first\n    litellm_params: &first\n      api_key: first-key\n      api_base: https://first.example\n      model: openai/gpt-4o\n  - model_name: second\n    litellm_params: &second\n      timeout: \"30\"\n      api_base: https://second.example\n  - model_name: merged\n    litellm_params:\n      <<: [*first, *second]\n",
    );
    let params = deployment_params(&config, 2);
    assert_eq!(
        object_keys(params),
        ["timeout", "api_base", "api_key", "model"]
    );
    assert_eq!(params.get("timeout"), Some(&text("30")));
    assert_eq!(params.get("api_base"), Some(&text("https://first.example")));
}

#[test]
fn quoted_merge_key_stays_an_ordinary_key() {
    let document = LoadedDocument::from_source(
        "litellm_params:\n  \"<<\":\n    api_key: nested-key\n  model: openai/gpt-4o\n",
    )
    .expect("a quoted merge key is an ordinary key");
    let Some(ConfigValue::Object(params)) = document.values.get("litellm_params") else {
        panic!("litellm_params stays an object");
    };
    assert_eq!(object_keys(params), ["<<", "model"]);
    let nested = ConfigObject::from([("api_key".to_owned(), text("nested-key"))]);
    assert_eq!(params.get("<<"), Some(&ConfigValue::Object(nested)));
    assert_eq!(params.get("model"), Some(&text("openai/gpt-4o")));
}

#[test]
fn tagged_merge_keys_follow_their_tag() {
    let merged = load(
        "model_list:\n  - model_name: base\n    litellm_params: &base\n      api_key: base-key\n  - model_name: merged\n    litellm_params:\n      !!merge \"<<\": *base\n      model: openai/gpt-4o\n",
    );
    let params = deployment_params(&merged, 1);
    assert_eq!(object_keys(params), ["api_key", "model"]);
    assert_eq!(params.get("api_key"), Some(&text("base-key")));
    let literal = LoadedDocument::from_source(
        "litellm_params:\n  !!str <<:\n    api_key: nested-key\n  model: openai/gpt-4o\n",
    )
    .expect("a string-tagged merge spelling stays an ordinary key");
    let Some(ConfigValue::Object(literal_params)) = literal.values.get("litellm_params") else {
        panic!("litellm_params stays an object");
    };
    assert_eq!(object_keys(literal_params), ["<<", "model"]);
}

#[rstest]
#[case::scalar("model_list:\n  - model_name: bad\n    litellm_params:\n      <<: literal\n")]
#[case::list_entry(
    "model_list:\n  - model_name: bad\n    litellm_params:\n      <<:\n        - literal\n"
)]
#[case::null("model_list:\n  - model_name: bad\n    litellm_params:\n      <<:\n")]
fn a_merge_value_must_be_a_mapping_or_a_list_of_mappings(#[case] source: &str) {
    let error =
        LoadedDocument::from_source(source).expect_err("an invalid merge value is rejected");
    assert_eq!(error.category(), "yaml", "{source}");
}

#[test]
fn the_document_debug_prints_only_its_type_name() {
    let config = load("general_settings:\n  master_key: oracle-master\n");
    assert_eq!(format!("{:?}", config.document), "LoadedDocument");
}

#[test]
fn a_document_without_general_settings_leaves_an_empty_map() {
    let config = load("litellm_settings:\n  drop_params: true\n");
    assert!(config.document.values.contains_key("litellm_settings"));
    assert!(config.document.general_settings.is_empty());
}

#[test]
fn a_missing_general_settings_value_leaves_an_empty_map() {
    let config = load("general_settings:\nlitellm_settings:\n  drop_params: true\n");
    assert!(config.document.values.contains_key("general_settings"));
    assert!(config.document.general_settings.is_empty());
}

#[test]
fn an_empty_document_loads_empty_maps() {
    let config = load("");
    assert!(config.document.values.is_empty());
    assert!(config.document.general_settings.is_empty());
}
