#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_context::non_default_params::Params;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde_json::Number;

use super::super::configs::ResponsesConfigs;
use crate::api::responses_create::deps::{ConfigRequest, CreateCapabilities, CreateConfigFactory};
use crate::api::responses_create_http::config::CreateConfig;
use crate::api::responses_parameters::provider::ResponsesParamProvider;
use crate::api::responses_provider_selection::provider_config::ConfigLookup;

struct FakeEnvironment(BTreeMap<String, String>);

impl EnvironmentLookup for FakeEnvironment {
    fn lookup(&self, name: &str) -> Option<String> {
        self.0.get(name).cloned()
    }
}

fn environment(pairs: &[(&str, &str)]) -> FakeEnvironment {
    FakeEnvironment(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
    )
}

fn request(provider: &str) -> ConfigRequest<'_> {
    ConfigRequest {
        model: "test-model",
        provider,
        api_base: None,
        model_info: &JsonValue::Null,
    }
}

#[test]
fn the_factory_answers_the_two_provider_bindings_only() {
    let env = environment(&[]);
    let configs = ResponsesConfigs {
        environment: &env,
        normalize: std::convert::identity,
    };
    assert!(configs.create_config(&request("openai")).is_some());
    assert!(configs.create_config(&request("hosted_vllm")).is_some());
    assert!(configs.create_config(&request("anthropic")).is_none());
}

#[test]
fn the_lookup_marks_encrypted_agent_messages_per_provider() {
    let env = environment(&[]);
    let configs = ResponsesConfigs {
        environment: &env,
        normalize: std::convert::identity,
    };
    let openai = configs
        .responses_api_config("test-model", "openai", None)
        .unwrap();
    assert!(openai.encrypted_agent_messages);
    let hosted = configs
        .responses_api_config("test-model", "hosted_vllm", None)
        .unwrap();
    assert!(!hosted.encrypted_agent_messages);
    assert!(
        configs
            .responses_api_config("test-model", "anthropic", None)
            .is_none()
    );
}

#[test]
fn the_supported_params_are_the_responses_request_fields() {
    let env = environment(&[]);
    let configs = ResponsesConfigs {
        environment: &env,
        normalize: std::convert::identity,
    };
    let provider = configs.create_config(&request("openai")).unwrap();
    let params = provider.supported_params("test-model").unwrap().unwrap();
    assert!(params.iter().any(|name| name == "input"));
    assert!(params.iter().any(|name| name == "max_output_tokens"));
    assert!(params.iter().any(|name| name == "safety_identifier"));
    assert_eq!(params.len(), 34);
    assert_eq!(provider.name(), "openai");
}

#[test]
fn the_token_minimum_clamps_small_requests() {
    let env = environment(&[]);
    let configs = ResponsesConfigs {
        environment: &env,
        normalize: std::convert::identity,
    };
    let provider = configs.create_config(&request("openai")).unwrap();
    let mut params = Params::new();
    params.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(Number::from(15)),
    );
    let clamped = provider.map_params(&params, "test-model", false).unwrap();
    assert_eq!(
        clamped.get("max_output_tokens"),
        Some(&JsonValue::Number(Number::from(16)))
    );
    params.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(Number::from(17)),
    );
    let kept = provider.map_params(&params, "test-model", false).unwrap();
    assert_eq!(
        kept.get("max_output_tokens"),
        Some(&JsonValue::Number(Number::from(17)))
    );
}

#[test]
fn the_capabilities_describe_the_native_binding() {
    let env = environment(&[]);
    let configs = ResponsesConfigs {
        environment: &env,
        normalize: std::convert::identity,
    };
    let provider = configs.create_config(&request("hosted_vllm")).unwrap();
    assert!(provider.supports_native_file_search());
    assert!(!provider.should_fake_stream("test-model", Some(true), "hosted_vllm"));
    assert_eq!(provider.name(), "hosted_vllm");
}

#[test]
fn normalization_calls_the_supplied_provider_port() {
    let env = environment(&[]);
    let configs = ResponsesConfigs {
        environment: &env,
        normalize: |data| {
            assert_eq!(data.get("input"), Some(&Json::Text(String::from("before"))));
            IndexMap::from([(String::from("input"), Json::Text(String::from("after")))])
        },
    };
    let provider = configs.create_config(&request("openai")).unwrap();
    let data = IndexMap::from([(String::from("input"), Json::Text(String::from("before")))]);
    let normalized = provider.normalize_request(data).unwrap();
    assert_eq!(
        normalized.get("input"),
        Some(&Json::Text(String::from("after")))
    );
}
