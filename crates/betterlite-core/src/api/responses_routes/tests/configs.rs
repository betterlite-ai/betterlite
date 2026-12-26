#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_context::non_default_params::Params;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_prompts::arguments::json::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use indexmap::IndexMap;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;

use super::super::configs::ResponsesConfigs;
use crate::api::responses_create::deps::{
    ConfigRequest, CreateCapabilities as _, CreateConfigFactory as _,
};
use crate::api::responses_create_http::config::{
    CreateConfig as _, CreateParams, CreateSignRequest, Headers,
};
use crate::api::responses_parameters::provider::ResponsesParamProvider as _;
use crate::api::responses_provider_selection::provider_config::ConfigLookup as _;
use crate::api::subscription_dispatch::SubscriptionRuntime;
use rstest::rstest;
use secrecy::SecretString;

fn provider_configs<'env>(
    secrets: &'env LiveSecrets,
    subscription: &'env SubscriptionRuntime,
) -> ResponsesConfigs<'env> {
    ResponsesConfigs {
        secrets,
        subscription,
        copilot_native: false,
        normalize: Ok,
    }
}

pub(super) fn runtime() -> SubscriptionRuntime {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .expect("an empty config");
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a proxy policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("a proxied client");
    SubscriptionRuntime::new(&config, &client)
}

pub(super) fn names(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// the environment-only reader over the given names, which is what the configs read with no secret manager
fn environment(pairs: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(names(pairs))),
    }
}

pub(super) fn request(provider: &str) -> ConfigRequest<'_> {
    ConfigRequest {
        model: "test-model",
        provider,
        api_base: None,
        model_info: &JsonValue::Null,
    }
}

#[test]
fn the_factory_answers_the_openai_and_subscription_bindings_only() {
    let env = environment(&[]);
    let subscription = runtime();
    let configs = provider_configs(&env, &subscription);
    assert!(configs.create_config(&request("openai")).is_some());
    assert!(configs.create_config(&request("hosted_vllm")).is_some());
    assert!(configs.create_config(&request("chatgpt")).is_some());
    assert!(configs.create_config(&request("github_copilot")).is_some());
    assert!(configs.create_config(&request("anthropic")).is_none());
}

#[test]
fn the_lookup_marks_encrypted_agent_messages_per_provider() {
    let env = environment(&[]);
    let subscription = runtime();
    let configs = provider_configs(&env, &subscription);
    let openai = configs
        .responses_api_config("test-model", "openai", None)
        .unwrap();
    assert!(openai.encrypted_agent_messages);
    let hosted = configs
        .responses_api_config("test-model", "hosted_vllm", None)
        .unwrap();
    assert!(!hosted.encrypted_agent_messages);
    let chatgpt = configs
        .responses_api_config("test-model", "chatgpt", None)
        .unwrap();
    assert!(!chatgpt.encrypted_agent_messages);
    assert!(
        configs
            .responses_api_config("test-model", "github_copilot", None)
            .is_none()
    );
    assert!(
        configs
            .responses_api_config("test-model", "anthropic", None)
            .is_none()
    );
}

#[test]
fn the_supported_params_are_the_responses_request_fields() {
    let env = environment(&[]);
    let subscription = runtime();
    let configs = provider_configs(&env, &subscription);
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
    let subscription = runtime();
    let configs = provider_configs(&env, &subscription);
    let provider = configs.create_config(&request("openai")).unwrap();
    let mut params = Params::new();
    params.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(Number::from(15_i32)),
    );
    let clamped = provider.map_params(&params, "test-model", false).unwrap();
    assert_eq!(
        clamped.get("max_output_tokens"),
        Some(&JsonValue::Number(Number::from(16_i32)))
    );
    params.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(Number::from(17_i32)),
    );
    let kept = provider.map_params(&params, "test-model", false).unwrap();
    assert_eq!(
        kept.get("max_output_tokens"),
        Some(&JsonValue::Number(Number::from(17_i32)))
    );
}

#[test]
fn the_capabilities_describe_the_native_binding() {
    let env = environment(&[]);
    let subscription = runtime();
    let configs = provider_configs(&env, &subscription);
    let provider = configs.create_config(&request("hosted_vllm")).unwrap();
    assert!(provider.supports_native_file_search());
    assert!(!provider.should_fake_stream("test-model", Some(true), "hosted_vllm"));
    assert_eq!(provider.name(), "hosted_vllm");
}

#[test]
fn normalization_calls_the_supplied_provider_port() {
    let env = environment(&[]);
    let subscription = runtime();
    let configs = ResponsesConfigs {
        secrets: &env,
        subscription: &subscription,
        copilot_native: false,
        normalize: |data| {
            assert_eq!(data.get("input"), Some(&Json::Text(String::from("before"))));
            Ok(IndexMap::from([(
                String::from("input"),
                Json::Text(String::from("after")),
            )]))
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

#[rstest]
#[case::absent(None, "Bearer None")]
#[case::empty(Some(""), "Bearer None")]
#[case::environment(Some("sk-env"), "Bearer sk-env")]
#[tokio::test]
async fn openai_environment_key_and_explicit_precedence(
    #[case] key: Option<&str>,
    #[case] expected: &str,
) {
    let pairs: Vec<_> = key
        .into_iter()
        .map(|value| ("OPENAI_API_KEY", value))
        .collect();
    let env = environment(&pairs);
    let subscription = runtime();
    let factory = provider_configs(&env, &subscription);
    let provider = factory.create_config(&request("openai")).unwrap();
    let mut params = CreateParams::default();
    let headers = provider
        .validate_environment(Headers::new(), "gpt-4o", &params)
        .await
        .unwrap();
    assert_eq!(&headers["Authorization"], expected);
    params.api_key = Some(SecretString::from("sk-explicit"));
    let explicit = provider
        .validate_environment(Headers::new(), "gpt-4o", &params)
        .await
        .unwrap();
    assert_eq!(&explicit["Authorization"], "Bearer sk-explicit");
}

#[rstest]
#[case::absent(&[], "https://api.openai.com/v1/responses")]
#[case::empty(&[("OPENAI_BASE_URL", ""), ("OPENAI_API_BASE", "")], "https://api.openai.com/v1/responses")]
#[case::base_url(&[("OPENAI_BASE_URL", "https://base.test/v1")], "https://base.test/v1/responses")]
#[case::api_base(&[("OPENAI_API_BASE", "https://api.test/v1")], "https://api.test/v1/responses")]
#[case::both(&[("OPENAI_BASE_URL", "https://base.test/v1"), ("OPENAI_API_BASE", "https://api.test/v1")], "https://base.test/v1/responses")]
#[tokio::test]
async fn openai_base_environment_and_explicit_precedence(
    #[case] pairs: &[(&str, &str)],
    #[case] expected: &str,
) {
    let env = environment(pairs);
    let subscription = runtime();
    let factory = provider_configs(&env, &subscription);
    let provider = factory.create_config(&request("openai")).unwrap();
    let mut params = CreateParams::default();
    assert_eq!(provider.complete_url(&params).await.unwrap(), expected);
    params.api_base = Some(String::from("https://explicit.test/v1/"));
    assert_eq!(
        provider.complete_url(&params).await.unwrap(),
        "https://explicit.test/v1/responses"
    );
}

#[test]
fn signing_and_provider_errors_preserve_transport_fields() {
    let env = environment(&[]);
    let subscription = runtime();
    let factory = provider_configs(&env, &subscription);
    let provider = factory.create_config(&request("openai")).unwrap();
    let headers = Headers::from([(String::from("x-test"), String::from("preserved"))]);
    let signed = provider
        .sign_request(&CreateSignRequest {
            headers: &headers,
            optional_params: &IndexMap::new(),
            request_data: &IndexMap::new(),
            api_base: "https://example.test/v1",
            api_key: None,
            model: "gpt-4o",
            stream: false,
            fake_stream: None,
        })
        .unwrap();
    assert_eq!(signed.headers, headers);
    assert_eq!(signed.body, None);
    let error_headers = BTreeMap::from([(
        String::from("retry-after"),
        DecisionJson::Text(String::from("3")),
    )]);
    let error = provider.error_class("provider refused", 429, error_headers.clone());
    assert_eq!(error.status_code, 429);
    assert_eq!(error.message, "provider refused");
    assert_eq!(error.headers, error_headers);
    assert!(!error.status_code_is_synthesized);
}

#[rstest]
#[case::openai("openai", false)]
#[case::hosted_vllm("hosted_vllm", true)]
fn provider_binding_prepares_input_ids(#[case] name: &str, #[case] retains_id: bool) {
    use crate::api::responses_create_http::config::CreateTransformRequest;
    use betterlite_openai::response_input::ResponsesInput;
    let env = environment(&[]);
    let subscription = runtime();
    let factory = provider_configs(&env, &subscription);
    let provider = factory.create_config(&request(name)).unwrap();
    let input: ResponsesInput = serde_json::from_str(r#"[{"type":"function_call","id":"foreign_a","call_id":"call_a","name":"lookup","arguments":"{}"}]"#).unwrap();
    let prepared = provider
        .transform_request(&CreateTransformRequest {
            model: "test-model",
            input: &input,
            optional_params: &IndexMap::new(),
            params: &CreateParams::default(),
            headers: &Headers::new(),
        })
        .unwrap();
    let Some(Json::List(items)) = prepared.get("input") else {
        panic!("expected input items")
    };
    let Json::Object(first) = &items[0] else {
        panic!("expected function call")
    };
    assert_eq!(first.contains_key("id"), retains_id);
    assert_eq!(
        first.get("call_id"),
        Some(&Json::Text(String::from("call_a")))
    );
}
