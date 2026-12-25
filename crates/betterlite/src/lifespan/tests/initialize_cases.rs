use betterlite_config::types::Config;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::banner::LITELLM_BANNER;
use crate::lifespan::LifespanError;
use crate::lifespan::config_source::{CliValues, ConfigSourceError};
use crate::lifespan::initialize::{self, CliModelConfig};

use super::{TTL_FILE_CONFIG, WORKER_OBJECT, base_harness, called, write_file};

// initialize over the base harness's inputs, so a test reads the config it leaves behind
async fn initialized(worker: &str) -> Config {
    let mut prepared = base_harness().prepare();
    let values = serde_json::from_str::<CliValues>(worker).unwrap();
    let secrets = SecretLookup::environment_only();
    initialize::run(&mut prepared.inputs, &values, &secrets)
        .await
        .unwrap();
    prepared.inputs.config
}

#[tokio::test]
async fn config_file_path_loads_the_file_for_run_proxy() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_file(&directory, "config.yaml", TTL_FILE_CONFIG);
    let mut harness = base_harness();
    harness
        .environment
        .insert("CONFIG_FILE_PATH".to_owned(), path);
    let outcome = harness.run().await;
    assert!(called(&outcome, "jwt_auth memory=42.0 redis=Some(42.0)"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn worker_config_yaml_file_is_loaded_without_a_banner() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_file(&directory, "worker.yaml", TTL_FILE_CONFIG);
    let mut harness = base_harness();
    harness.environment.insert("WORKER_CONFIG".to_owned(), path);
    let outcome = harness.run().await;
    assert!(called(&outcome, "jwt_auth memory=42.0 redis=Some(42.0)"));
    assert!(outcome.output.is_empty());
    outcome.result.unwrap();
}

#[tokio::test]
async fn worker_config_json_object_runs_initialize() {
    let mut harness = base_harness();
    harness
        .environment
        .insert("WORKER_CONFIG".to_owned(), WORKER_OBJECT.to_owned());
    let outcome = harness.run().await;
    assert!(called(
        &outcome,
        r#"install_cli_model model=Some("gpt-cli") alias=Some("cli") timeout=Some(600.0) max_tokens=None temperature=None headers=None drop=true prompt=true budget=Some(12.5)"#
    ));
    assert!(called(
        &outcome,
        r#"serve 127.0.0.1:4000 models=0 azure=Some("2024-01-01")"#
    ));
    assert!(outcome.output.contains(LITELLM_BANNER));
    assert!(outcome.output.contains("Thank you for using LiteLLM!"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn worker_config_json_config_path_loads_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_file(&directory, "worker-config-path.yaml", TTL_FILE_CONFIG);
    let mut harness = base_harness();
    harness.environment.insert(
        "WORKER_CONFIG".to_owned(),
        format!(r#"{{"config": "{path}"}}"#),
    );
    let outcome = harness.run().await;
    assert!(called(&outcome, "jwt_auth memory=42.0 redis=Some(42.0)"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn feedback_box_is_suppressed_by_the_environment_flag() {
    let mut harness = base_harness();
    harness
        .environment
        .insert("WORKER_CONFIG".to_owned(), "{}".to_owned());
    harness.environment.insert(
        "LITELLM_DONT_SHOW_FEEDBACK_BOX".to_owned(),
        "TRUE".to_owned(),
    );
    let outcome = harness.run().await;
    assert!(outcome.output.contains(LITELLM_BANNER));
    assert!(!outcome.output.contains("Thank you for using LiteLLM!"));
    outcome.result.unwrap();
}

#[tokio::test]
async fn an_unreadable_feedback_box_flag_fails_startup() {
    let mut harness = base_harness();
    harness
        .environment
        .insert("WORKER_CONFIG".to_owned(), "{}".to_owned());
    harness.environment.insert(
        "LITELLM_DONT_SHOW_FEEDBACK_BOX".to_owned(),
        "maybe".to_owned(),
    );
    let error = harness.run().await.result.unwrap_err();
    assert!(matches!(&error, LifespanError::Environment(_)));
    assert!(error.to_string().contains("LITELLM_DONT_SHOW_FEEDBACK_BOX"));
}

#[tokio::test]
async fn cli_model_config_applies_initialize_falsy_rules() {
    let mut harness = base_harness();
    harness.environment.insert(
        "WORKER_CONFIG".to_owned(),
        r#"{"model": "gpt-cli", "alias": "", "api_base": "", "temperature": 0, "max_tokens": 0, "request_timeout": 0, "max_budget": 0, "drop_params": false, "add_function_to_prompt": false}"#.to_owned(),
    );
    let outcome = harness.run().await;
    assert!(called(
        &outcome,
        r#"install_cli_model model=Some("gpt-cli") alias=None timeout=None max_tokens=None temperature=None headers=None drop=false prompt=false budget=None"#
    ));
    outcome.result.unwrap();
}

#[test]
fn cli_model_config_drops_an_empty_api_base() {
    let empty = serde_json::from_str::<CliValues>(r#"{"api_base": ""}"#).unwrap();
    assert!(
        CliModelConfig::from_values(&empty)
            .cli
            .cli_overrides
            .api_base
            .is_none()
    );
    let kept =
        serde_json::from_str::<CliValues>(r#"{"api_base": "http://localhost:11434"}"#).unwrap();
    assert_eq!(
        CliModelConfig::from_values(&kept)
            .cli
            .cli_overrides
            .api_base
            .as_deref(),
        Some("http://localhost:11434")
    );
}

#[rstest]
#[case::null(r#"{"request_timeout": null}"#, None)]
#[case::zero(r#"{"request_timeout": 0}"#, None)]
#[case::missing("{}", Some(600))]
#[case::set(r#"{"request_timeout": 30}"#, Some(30))]
fn null_request_timeout_sets_no_override(#[case] worker: &str, #[case] expected: Option<u32>) {
    let values = serde_json::from_str::<CliValues>(worker).unwrap();
    let overrides = CliModelConfig::from_values(&values).cli.cli_overrides;
    assert_eq!(overrides.request_timeout, expected.map(f64::from));
}

#[tokio::test]
async fn cli_drop_params_sets_every_section_flag() {
    let config = initialized(r#"{"drop_params": true}"#).await;
    let sections = &config.sections;
    assert!(sections.drop_params.policy.global_drop_params);
    assert!(sections.responses_parameters.drop_params);
    assert!(
        sections
            .compatible_provider_settings
            .hosted_chat
            .drop_params
    );
    assert!(sections.compatible_providers_m_z.drop_params);
    assert!(sections.hosted_chat_settings.drop_params);
    assert!(sections.deepinfra_settings.drop_params);
    assert_eq!(sections.transcription_call.drop_params, Some(true));
    let kept = initialized(r#"{"drop_params": false}"#).await;
    assert!(!kept.sections.drop_params.policy.global_drop_params);
    assert_eq!(kept.sections.transcription_call.drop_params, None);
}

#[tokio::test]
async fn cli_max_budget_wins_over_the_config_file() {
    let directory = tempfile::tempdir().unwrap();
    let file = "litellm_settings:\n  max_budget: 10\n";
    let path = write_file(&directory, "budget.yaml", file);
    let worker = format!(r#"{{"config": "{path}", "max_budget": 25}}"#);
    let config = initialized(&worker).await;
    let budget = config.sections.auth_key_validation.max_budget;
    assert_eq!(budget, Decimal::from(25_i32));
    let unset = format!(r#"{{"config": "{path}"}}"#);
    let from_file = initialized(&unset).await;
    let file_budget = from_file.sections.auth_key_validation.max_budget;
    assert_eq!(file_budget, Decimal::from(10_i32));
}

#[tokio::test]
async fn cli_alias_maps_to_the_cli_model() {
    let directory = tempfile::tempdir().unwrap();
    let file = "litellm_settings:\n  model_alias_map:\n    cli: gpt-file\n    other: gpt-other\n";
    let path = write_file(&directory, "alias.yaml", file);
    let worker = format!(r#"{{"config": "{path}", "model": "gpt-cli", "alias": "cli"}}"#);
    let config = initialized(&worker).await;
    let aliases = &config.sections.pre_call.model_alias_map;
    assert_eq!(aliases.get("cli").map(String::as_str), Some("gpt-cli"));
    assert_eq!(aliases.get("other").map(String::as_str), Some("gpt-other"));
    let without_model = initialized(r#"{"alias": "cli"}"#).await;
    assert!(without_model.sections.pre_call.model_alias_map.is_empty());
}

#[tokio::test]
async fn cli_headers_are_dropped_when_empty_and_kept_otherwise() {
    let mut empty = base_harness();
    empty
        .environment
        .insert("WORKER_CONFIG".to_owned(), r#"{"headers": {}}"#.to_owned());
    let dropped = empty.run().await;
    assert!(called(
        &dropped,
        "install_cli_model model=None alias=None timeout=Some(600.0) max_tokens=None temperature=None headers=None drop=true prompt=true budget=None"
    ));
    dropped.result.unwrap();
    let mut kept = base_harness();
    kept.environment.insert(
        "WORKER_CONFIG".to_owned(),
        r#"{"headers": {"x-test": "1"}}"#.to_owned(),
    );
    let with_headers = kept.run().await;
    assert!(called(
        &with_headers,
        r#"install_cli_model model=None alias=None timeout=Some(600.0) max_tokens=None temperature=None headers=Some({"x-test": "1"}) drop=true prompt=true budget=None"#
    ));
    with_headers.result.unwrap();
}

#[tokio::test]
async fn worker_config_bucket_is_not_built() {
    let mut harness = base_harness();
    harness
        .environment
        .insert("WORKER_CONFIG".to_owned(), "configuration.yaml".to_owned());
    harness
        .environment
        .insert("LITELLM_CONFIG_BUCKET_NAME".to_owned(), "bucket".to_owned());
    let outcome = harness.run().await;
    assert!(!called(
        &outcome,
        "serve 127.0.0.1:4000 models=0 azure=None"
    ));
    let error = outcome.result.unwrap_err();
    assert!(matches!(
        &error,
        LifespanError::NotBuilt { feature } if *feature == "LITELLM_CONFIG_BUCKET_NAME"
    ));
}

#[tokio::test]
async fn worker_config_that_is_not_json_fails_startup() {
    let mut harness = base_harness();
    harness
        .environment
        .insert("WORKER_CONFIG".to_owned(), "not json".to_owned());
    let error = harness.run().await.result.unwrap_err();
    assert!(matches!(
        &error,
        LifespanError::ConfigSource(ConfigSourceError::Json { .. })
    ));
}

#[tokio::test]
async fn worker_config_object_with_an_unknown_key_fails_startup() {
    let mut harness = base_harness();
    harness
        .environment
        .insert("WORKER_CONFIG".to_owned(), r#"{"bogus": 1}"#.to_owned());
    let error = harness.run().await.result.unwrap_err();
    assert!(matches!(
        &error,
        LifespanError::ConfigSource(ConfigSourceError::Shape { .. })
    ));
}
