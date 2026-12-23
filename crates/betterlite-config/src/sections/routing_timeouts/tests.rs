#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use crate::env_integer::timeout::RequestTimeout;
use crate::loader::ConfigLoader;
use crate::sections::routing_timeouts::{DeploymentTimeouts, RouterTimeouts, Settings};

fn settings(source: &str, variables: &[(&str, &str)]) -> Result<Settings, String> {
    let lookup: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .map(|config| config.sections.routing_timeouts)
        .map_err(|error| error.to_string())
}

fn model_list(params: &str) -> String {
    format!(
        "model_list:\n  - model_name: g\n    litellm_params:\n      model: openai/gpt-4o\n{params}"
    )
}

#[rstest]
#[case::absent_defaults("router_settings: {}", &[], (6000.0_f64, false))]
#[case::environment_request_timeout("router_settings: {}", &[("REQUEST_TIMEOUT", "12.5")], (12.5_f64, true))]
#[case::empty_environment_is_unset("router_settings: {}", &[("REQUEST_TIMEOUT", "")], (6000.0_f64, false))]
#[case::configured_6000_is_explicit("litellm_settings:\n  request_timeout: 6000", &[], (6000.0_f64, true))]
#[case::configured_value_beats_environment(
    "litellm_settings:\n  request_timeout: 7",
    &[("REQUEST_TIMEOUT", "9")],
    (7.0_f64, true)
)]
#[case::environment_reference("litellm_settings:\n  request_timeout: os.environ/GLOBAL_TIMEOUT", &[("GLOBAL_TIMEOUT", "30")], (30.0_f64, true))]
fn global_timeout(
    #[case] source: &str,
    #[case] variables: &[(&str, &str)],
    #[case] expected: (f64, bool),
) {
    let resolved = settings(source, variables).unwrap();
    assert_eq!(
        resolved.global,
        RequestTimeout {
            seconds: expected.0,
            explicitly_set: expected.1,
        }
    );
    assert_eq!(resolved.router, RouterTimeouts::default());
    assert!(resolved.deployments.is_empty());
}

#[test]
fn router_timeouts_resolve_keys_and_environment() {
    let source = "router_settings:\n  timeout: 7\n  stream_timeout: os.environ/STREAM_TIMEOUT\n  default_litellm_params:\n    timeout: 5\n    stream_timeout: 4";
    let resolved = settings(source, &[("STREAM_TIMEOUT", "3")]).unwrap();
    assert_eq!(
        resolved.router,
        RouterTimeouts {
            timeout: Some(7.0_f64),
            stream_timeout: Some(3.0_f64),
            default_timeout: Some(5.0_f64),
            default_stream_timeout: Some(4.0_f64),
        }
    );
}

#[test]
fn the_shipped_valid_seed_loads() {
    let source = include_str!("../../../fuzz/corpus/config_yaml/routing-timeouts-valid.yaml");
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(resolved.router.timeout, Some(30.0_f64));
    assert_eq!(resolved.router.default_timeout, Some(40.0_f64));
    assert_eq!(resolved.router.default_stream_timeout, Some(25.0_f64));
    assert_eq!(
        resolved.global,
        RequestTimeout {
            seconds: 6000.0_f64,
            explicitly_set: true,
        }
    );
}

#[test]
fn deployment_timeouts_stay_aligned_with_model_list() {
    let first = "      timeout: 11\n      stream_timeout: 12\n      request_timeout: 13\n";
    let second = "      timeout: 21\n";
    let source = format!(
        "model_list:\n  - model_name: g\n    litellm_params:\n      model: openai/gpt-4o\n{first}  - model_name: h\n    litellm_params:\n      model: openai/gpt-4o\n{second}"
    );
    let resolved = settings(&source, &[]).unwrap();
    assert_eq!(
        resolved.deployments,
        vec![
            DeploymentTimeouts {
                timeout: Some(11.0_f64),
                stream_timeout: Some(12.0_f64),
                request_timeout: Some(13.0_f64),
            },
            DeploymentTimeouts {
                timeout: Some(21.0_f64),
                stream_timeout: None,
                request_timeout: None,
            },
        ]
    );
}

#[test]
fn deployment_environment_reference_resolves() {
    let source = model_list("      timeout: os.environ/DEPLOYMENT_TIMEOUT\n");
    let resolved = settings(&source, &[("DEPLOYMENT_TIMEOUT", "0.5")]).unwrap();
    assert_eq!(resolved.deployments[0].timeout, Some(0.5_f64));
}

#[test]
fn missing_environment_names_variable_and_path() {
    let source = model_list("      stream_timeout: os.environ/UNSET_TIMEOUT\n");
    let error = settings(&source, &[]).unwrap_err();
    assert!(error.contains("UNSET_TIMEOUT"));
    assert!(error.contains("model_list.0.litellm_params.stream_timeout"));
}

#[test]
fn boolean_timeout_is_a_field_error() {
    let source = "router_settings:\n  timeout: true";
    let error = settings(source, &[]).unwrap_err();
    assert!(error.contains("router_settings.timeout"));
}

#[test]
fn default_litellm_params_keeps_every_key() {
    let source = "router_settings:\n  default_litellm_params:\n    timeout: 5\n    temperature: 0.7\n    nested:\n      retries: 2\n      tags: [a, b]\n";
    let resolved = settings(source, &[]).unwrap();
    let params = &resolved.default_litellm_params;
    assert_eq!(params.len(), 3);
    assert!(
        matches!(params.get("timeout"), Some(Json::Number(number)) if number.as_f64() == Some(5.0_f64))
    );
    assert!(
        matches!(params.get("temperature"), Some(Json::Number(number)) if number.as_f64() == Some(0.7_f64))
    );
    assert_eq!(
        params.get("nested"),
        Some(&Json::Object(IndexMap::from([
            (
                String::from("retries"),
                Json::Number(serde_json::Number::from(2_i64)),
            ),
            (
                String::from("tags"),
                Json::List(vec![
                    Json::Text(String::from("a")),
                    Json::Text(String::from("b"))
                ]),
            ),
        ])))
    );
    let absent = settings("{}", &[]).unwrap();
    assert!(absent.default_litellm_params.is_empty());
}

#[test]
fn default_litellm_params_must_be_a_map() {
    let error = settings("router_settings:\n  default_litellm_params: [timeout]", &[]).unwrap_err();
    assert!(
        error.contains("router_settings.default_litellm_params"),
        "{error}"
    );
}

#[test]
fn default_litellm_params_timeout_is_validated() {
    let error = settings(
        "router_settings:\n  default_litellm_params:\n    timeout: true",
        &[],
    )
    .unwrap_err();
    assert!(
        error.contains("router_settings.default_litellm_params.timeout"),
        "{error}"
    );
}

#[test]
fn default_litellm_params_timeout_parses_environment() {
    let source =
        "router_settings:\n  default_litellm_params:\n    timeout: os.environ/DEFAULT_TIMEOUT\n";
    let resolved = settings(source, &[("DEFAULT_TIMEOUT", "5.5")]).unwrap();
    assert_eq!(resolved.router.default_timeout, Some(5.5_f64));
    assert_eq!(
        resolved.default_litellm_params.get("timeout"),
        Some(&Json::Text(String::from("5.5")))
    );
}

#[test]
fn default_litellm_params_float_timeout_keeps_its_number() {
    let source = "router_settings:\n  default_litellm_params:\n    timeout: 5.5\n";
    let resolved = settings(source, &[]).unwrap();
    assert_eq!(resolved.router.default_timeout, Some(5.5_f64));
    assert!(matches!(
        resolved.default_litellm_params.get("timeout"),
        Some(Json::Number(number)) if number.as_f64() == Some(5.5_f64)
    ));
}

#[test]
fn default_litellm_params_resolves_environment_references() {
    let source = "router_settings:\n  default_litellm_params:\n    api_key: os.environ/API_KEY\n    missing: os.environ/UNSET\n    empty: os.environ/EMPTY\n    items: [os.environ/RAW, {note: os.environ/API_KEY}]\n";
    let resolved = settings(source, &[("API_KEY", "secret"), ("EMPTY", "  ")]).unwrap();
    let params = &resolved.default_litellm_params;
    assert_eq!(
        params.get("api_key"),
        Some(&Json::Text(String::from("secret")))
    );
    assert_eq!(params.get("missing"), Some(&Json::Null));
    assert_eq!(params.get("empty"), Some(&Json::Null));
    assert_eq!(
        params.get("items"),
        Some(&Json::List(vec![
            Json::Text(String::from("os.environ/RAW")),
            Json::Object(IndexMap::from([(
                String::from("note"),
                Json::Text(String::from("secret")),
            )])),
        ]))
    );
}
