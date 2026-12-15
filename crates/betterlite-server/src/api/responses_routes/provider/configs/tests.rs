#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_create::deps::{
    ConfigRequest, CreateCapabilities as _, CreateConfigFactory as _,
};
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider as _;
use betterlite_core::api::responses_provider_selection::provider_config::ConfigLookup as _;
use betterlite_core::api::responses_routes::configs::ResponsesConfigs;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rand::SeedableRng as _;
use rand::rngs::StdRng;

use super::{RouteConfigs, RouteProvider};
use crate::server::chat_setup::chat_executor;

struct Fixture {
    environment: BTreeMap<String, String>,
    executor: ChatExecutor,
    subscription: SubscriptionRuntime,
}

fn fixture() -> Fixture {
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []\n")
    .expect("the config loads");
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(1)).expect("the executor");
    let subscription = SubscriptionRuntime::new(&config, &executor.client);
    Fixture {
        environment,
        executor,
        subscription,
    }
}

fn route_configs(fixture: &Fixture) -> RouteConfigs<'_> {
    RouteConfigs::new(
        ResponsesConfigs {
            environment: &fixture.environment,
            subscription: &fixture.subscription,
            copilot_native: false,
            normalize: |data| Ok(data),
        },
        &fixture.environment,
        fixture.executor.client.clone(),
        SecretLookup::environment_only(),
    )
}

#[test]
fn databricks_gpt_models_select_the_databricks_provider() {
    let fixture = fixture();
    let configs = route_configs(&fixture);
    let model_info = JsonValue::Null;
    let mut low = Params::new();
    low.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(serde_json::Number::from(5_i32)),
    );
    for model in ["databricks-gpt-5-nano", "Databricks-GPT-5-Nano"] {
        let request = ConfigRequest {
            model,
            provider: "databricks",
            api_base: None,
            model_info: &model_info,
        };
        let provider = configs
            .create_config(&request)
            .expect("the provider exists");
        assert!(matches!(&provider, RouteProvider::Databricks(_)));
        assert_eq!(provider.name(), "databricks");
        assert!(provider.supports_native_file_search());
        assert!(!provider.should_fake_stream(model, Some(true), "databricks"));
        let mapped = provider
            .map_params(&low, model, false)
            .expect("the params map");
        assert_eq!(
            mapped.get("max_output_tokens"),
            Some(&JsonValue::Number(serde_json::Number::from(16_i32)))
        );
        let lookup = configs
            .responses_api_config(model, "databricks", None)
            .expect("the config lookup");
        assert!(!lookup.encrypted_agent_messages);
    }
}

#[test]
fn databricks_non_gpt_models_have_no_responses_config() {
    let fixture = fixture();
    let configs = route_configs(&fixture);
    let model_info = JsonValue::Null;
    let request = ConfigRequest {
        model: "databricks-meta-llama-3-70b",
        provider: "databricks",
        api_base: None,
        model_info: &model_info,
    };
    assert!(configs.create_config(&request).is_none());
    assert!(
        configs
            .responses_api_config("databricks-meta-llama-3-70b", "databricks", None)
            .is_none()
    );
}

#[test]
fn openai_delegates_to_the_core_responses_config() {
    let fixture = fixture();
    let configs = route_configs(&fixture);
    let model_info = JsonValue::Null;
    let request = ConfigRequest {
        model: "gpt-4o",
        provider: "openai",
        api_base: None,
        model_info: &model_info,
    };
    let provider = configs
        .create_config(&request)
        .expect("the provider exists");
    assert!(matches!(&provider, RouteProvider::Core(_)));
    assert_eq!(provider.name(), "openai");
    let lookup = configs
        .responses_api_config("gpt-4o", "openai", None)
        .expect("the config lookup");
    assert!(lookup.encrypted_agent_messages);
    let mut low = Params::new();
    low.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(serde_json::Number::from(5_i32)),
    );
    let mapped = provider
        .map_params(&low, "gpt-4o", false)
        .expect("the params map");
    assert_eq!(
        mapped.get("max_output_tokens"),
        Some(&JsonValue::Number(serde_json::Number::from(16_i32)))
    );
}
