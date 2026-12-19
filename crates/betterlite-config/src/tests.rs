#![cfg(test)]
use super::loader::{ConfigError, ConfigLoader};
use super::types::RoutingStrategy;
use secrecy::ExposeSecret;
use std::collections::{BTreeMap, BTreeSet};

mod bedrock_request_policy_config;
mod coordination_redis_settings;
mod gemini_live_settings;
mod mistral_options;
mod mistral_resources;
mod provider_base_config;
mod vertex_batch_download_settings;
mod vertex_file_read_settings;
mod vertex_gcs_settings;
mod vertex_rag_settings;
mod xai_identity;
mod xai_oauth;

fn map_loader(values: BTreeMap<String, String>) -> ConfigLoader<BTreeMap<String, String>> {
    ConfigLoader { lookup: values }
}
#[test]
fn loads_repeated_deployments_in_file_order() {
    let config = map_loader(BTreeMap::new())
        .load(
            "model_list:\n  - model_name: same\n    litellm_params:\n      model: first\n  - model_name: same\n    litellm_params:\n      model: second\n",
        )
        .unwrap();

    assert_eq!(config.model_list.len(), 2);
    assert_eq!(config.model_list[0].model_name, "same");
    assert_eq!(
        config.model_list[0].litellm_params.model.as_deref(),
        Some("first")
    );
    assert_eq!(
        config.model_list[1].litellm_params.model.as_deref(),
        Some("second")
    );
}
#[test]
fn loads_general_router_and_model_info() {
    let mut values = BTreeMap::new();
    values.insert("MASTER".to_owned(), "master-secret".to_owned());
    let config = map_loader(values)
        .load(
            "model_list:\n  - model_name: same\n    litellm_params:\n      model: first\n    model_info:\n      id: model-id\ngeneral_settings:\n  master_key: os.environ/MASTER\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 2\n  timeout: 5\n  allowed_fails: 3\n  cooldown_time: 10\nlitellm_settings:\n  num_retries: 4\n  request_timeout: 6\n  drop_params: true\n",
        )
        .unwrap();

    assert_eq!(
        config.model_list[0].model_info.id.as_deref(),
        Some("model-id")
    );
    assert!(config.general_settings.master_key.is_some());
    assert_eq!(
        config.router_settings.routing_strategy,
        Some(RoutingStrategy::SimpleShuffle)
    );
    assert_eq!(config.router_settings.num_retries, Some(2));
    assert_eq!(config.litellm_settings.num_retries, Some(4));
    map_loader(BTreeMap::new())
        .load("router_settings:\n  routing_strategy: unsupported\n")
        .unwrap_err();
    let environment = map_loader(BTreeMap::new())
        .load("environment_variables:\n  REGION: eu\n")
        .unwrap();
    assert!(environment.environment_variables.contains_key("REGION"));
}
#[test]
fn resolves_environment_values_from_map() {
    let mut values = BTreeMap::new();
    values.insert("OPENAI_KEY".to_owned(), "secret-value".to_owned());
    values.insert("REQUEST_TIMEOUT".to_owned(), "12.5".to_owned());
    let config = map_loader(values)
        .load(
            "model_list:\n  - model_name: x\n    litellm_params:\n      model: openai/x\n      api_key: os.environ/OPENAI_KEY\n      timeout: os.environ/REQUEST_TIMEOUT\n",
        )
        .unwrap();

    assert_eq!(
        config.model_list[0]
            .litellm_params
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("secret-value")
    );
    assert_eq!(config.model_list[0].litellm_params.timeout, Some(12.5_f64));
}
#[test]
fn debug_does_not_expose_secrets() {
    let mut values = BTreeMap::new();
    values.insert("API_KEY".to_owned(), "api-secret".to_owned());
    values.insert("MASTER_KEY".to_owned(), "master-secret".to_owned());
    values.insert("REDIS_PASSWORD".to_owned(), "redis-secret".to_owned());
    let config = map_loader(values)
        .load(
            "model_list:\n  - model_name: x\n    litellm_params:\n      model: openai/x\n      api_key: os.environ/API_KEY\ngeneral_settings:\n  master_key: os.environ/MASTER_KEY\nenvironment_variables:\n  REDIS_PASSWORD: os.environ/REDIS_PASSWORD\n",
        )
        .unwrap();
    let debug = format!("{config:?}");

    assert!(!debug.contains("api-secret"));
    assert!(!debug.contains("master-secret"));
    assert!(!debug.contains("redis-secret"));
}

#[test]
fn rejects_boolean_in_numeric_field_as_invalid_scalar() {
    assert!(
        matches!(map_loader(BTreeMap::new()).load("model_list:\n  - model_name: x\n    litellm_params:\n      timeout: true\n"), Err(ConfigError::InvalidScalar { path, value: true }) if path == "model_list.0.litellm_params.timeout")
    );
}

#[rstest::rstest]
#[case::known_to_a_section(
    "litellm_settings.foo litellm_settings.bar | model_list litellm_settings.bar",
    "litellm_settings.bar"
)]
#[case::stub_section_knows_nothing(
    "litellm_settings.foo | litellm_settings model_list",
    "litellm_settings.foo"
)]
#[case::nested_key_under_unknown_parent(
    "litellm_settings.cache_params | model_list litellm_settings.cache_params.ttl",
    "litellm_settings.cache_params.ttl"
)]
#[case::outermost_path_only("a a.b | a", "a")]
#[case::nothing_ignored(" | model_list", "")]
fn a_key_is_unknown_only_when_every_view_ignores_it(#[case] views: &str, #[case] unknown: &str) {
    let sets: Vec<BTreeSet<String>> = views
        .split('|')
        .map(|view| view.split_whitespace().map(str::to_owned).collect())
        .collect();
    let expected: Vec<&str> = unknown.split_whitespace().collect();
    assert_eq!(super::loader::unknown_paths(&sets), expected);
}

#[rstest::rstest]
#[case::absent("{}", Vec::<String>::new())]
#[case::null("{access_groups: null}", Vec::<String>::new())]
#[case::empty("{access_groups: []}", Vec::<String>::new())]
#[case::groups("{access_groups: [files, '', files]}", vec![String::from("files"), String::new(), String::from("files")])]
fn model_info_access_groups_keep_declared_values(
    #[case] info: &str,
    #[case] expected: Vec<String>,
) {
    let source = format!("model_list:\n  - model_name: chat\n    model_info: {info}\n");
    let config = map_loader(BTreeMap::new()).load(&source).unwrap();
    assert_eq!(config.model_list[0].model_info.access_groups, expected);
}

#[rstest::rstest]
#[case::scalar("files")]
#[case::mapping("{files: chat}")]
#[case::item("[null]")]
fn model_info_access_groups_reject_wrong_types(#[case] groups: &str) {
    let source =
        format!("model_list:\n  - model_name: chat\n    model_info: {{access_groups: {groups}}}\n");
    let error = map_loader(BTreeMap::new()).load(&source).unwrap_err();
    assert!(matches!(error, ConfigError::Yaml { .. }));
}

#[test]
fn model_info_access_groups_resolve_environment_entries() {
    let source = "model_list:\n  - model_name: chat\n    model_info: {access_groups: [os.environ/FILES_GROUP]}\n";
    let values = BTreeMap::from([(String::from("FILES_GROUP"), String::from("files"))]);
    let config = map_loader(values).load(source).unwrap();
    assert_eq!(config.model_list[0].model_info.access_groups, ["files"]);
    let error = map_loader(BTreeMap::new()).load(source).unwrap_err();
    assert!(
        matches!(error, ConfigError::MissingEnvironment { path, variable }
        if path == "model_list.0.model_info.access_groups.0" && variable == "FILES_GROUP")
    );
}

#[rstest::rstest]
#[case::absent("{}", "ModelInfo { id: None }")]
#[case::groups(
    "{access_groups: [files]}",
    r#"ModelInfo { id: None, access_groups: ["files"] }"#
)]
fn model_info_debug_shows_configured_groups(#[case] info: &str, #[case] expected: &str) {
    let source = format!("model_list:\n  - model_name: chat\n    model_info: {info}\n");
    let config = map_loader(BTreeMap::new()).load(&source).unwrap();
    assert_eq!(format!("{:?}", config.model_list[0].model_info), expected);
}
