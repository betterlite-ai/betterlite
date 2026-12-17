#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};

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
fn merge_keys_follow_pyyaml_order() {
    let config = load(
        "model_list:\n  - model_name: base\n    litellm_params: &base\n      api_key: base-key\n      api_base: https://base.example\n      model: openai/gpt-4o\n  - model_name: merged\n    litellm_params:\n      <<: *base\n      api_version: \"2024-01-01\"\n      api_key: own-key\n",
    );
    let Some(ConfigValue::List(entries)) = config.document.values.get("model_list") else {
        panic!("model_list stays a list");
    };
    let Some(ConfigValue::Object(deployment)) = entries.get(1) else {
        panic!("the merged deployment stays an object");
    };
    let Some(ConfigValue::Object(params)) = deployment.get("litellm_params") else {
        panic!("litellm_params stays an object");
    };
    assert_eq!(
        object_keys(params),
        ["api_key", "api_base", "model", "api_version"]
    );
    assert_eq!(
        params.get("api_key"),
        Some(&ConfigValue::Text("own-key".to_owned()))
    );
    assert_eq!(
        params.get("api_base"),
        Some(&ConfigValue::Text("https://base.example".to_owned()))
    );
    assert_eq!(
        params.get("model"),
        Some(&ConfigValue::Text("openai/gpt-4o".to_owned()))
    );
    assert_eq!(
        params.get("api_version"),
        Some(&ConfigValue::Text("2024-01-01".to_owned()))
    );
}

#[test]
fn merge_lists_take_later_entries_first() {
    let config = load(
        "model_list:\n  - model_name: first\n    litellm_params: &first\n      api_key: first-key\n      api_base: https://first.example\n      model: openai/gpt-4o\n  - model_name: second\n    litellm_params: &second\n      timeout: \"30\"\n      api_base: https://second.example\n  - model_name: merged\n    litellm_params:\n      <<: [*first, *second]\n",
    );
    let Some(ConfigValue::List(entries)) = config.document.values.get("model_list") else {
        panic!("model_list stays a list");
    };
    let Some(ConfigValue::Object(deployment)) = entries.get(2) else {
        panic!("the merged deployment stays an object");
    };
    let Some(ConfigValue::Object(params)) = deployment.get("litellm_params") else {
        panic!("litellm_params stays an object");
    };
    assert_eq!(
        object_keys(params),
        ["timeout", "api_base", "api_key", "model"]
    );
    assert_eq!(
        params.get("timeout"),
        Some(&ConfigValue::Text("30".to_owned()))
    );
    assert_eq!(
        params.get("api_base"),
        Some(&ConfigValue::Text("https://first.example".to_owned()))
    );
}

#[test]
fn a_merge_value_must_be_a_mapping_or_a_list_of_mappings() {
    let sources = [
        "model_list:\n  - model_name: bad\n    litellm_params:\n      <<: literal\n",
        "model_list:\n  - model_name: bad\n    litellm_params:\n      <<:\n        - literal\n",
        "model_list:\n  - model_name: bad\n    litellm_params:\n      <<:\n",
    ];
    for source in sources {
        let error = LoadedDocument::from_source(source)
            .err()
            .expect("an invalid merge value is rejected");
        assert_eq!(error.category(), "yaml", "{source}");
    }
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
