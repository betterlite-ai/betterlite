#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "each test drives the route config factory and the wrapped provider through one fixture"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::regional_host_keys::Settings as RegionalKeys;
use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_create::deps::{
    ConfigRequest, CreateCapabilities as _, CreateConfigFactory as _,
};
use betterlite_core::api::responses_create_http::config::{
    CreateConfig as _, CreateParams, ExtraBodyRequest,
};
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider as _;
use betterlite_core::api::responses_provider_selection::provider_config::ConfigLookup as _;
use betterlite_core::api::responses_routes::configs::ResponsesConfigs;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::sync::Mutex as AsyncMutex;

use super::{RouteConfigs, RouteProvider};
use crate::server::chat_setup::chat_executor;

struct Fixture {
    environment: BTreeMap<String, String>,
    secrets: LiveSecrets,
    executor: ChatExecutor,
    subscription: SubscriptionRuntime,
    regional: RegionalKeys,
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
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
        },
        executor,
        subscription,
        regional: RegionalKeys::default(),
    }
}

fn route_configs(fixture: &Fixture) -> RouteConfigs<'_> {
    RouteConfigs {
        core: ResponsesConfigs {
            secrets: &fixture.secrets,
            subscription: &fixture.subscription,
            copilot_native: false,
            normalize: |data| Ok(data),
        },
        environment: &fixture.environment,
        client: fixture.executor.client.clone(),
        secrets: SecretLookup::environment_only(),
        live_secrets: fixture.secrets.clone(),
        regional: &fixture.regional,
    }
}

#[rstest]
#[case::lowercase("databricks-gpt-5-nano")]
#[case::mixed_case("Databricks-GPT-5-Nano")]
fn databricks_gpt_models_select_the_databricks_provider(#[case] model: &str) {
    let fixture = fixture();
    let configs = route_configs(&fixture);
    let model_info = JsonValue::Null;
    let mut low = Params::new();
    low.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(serde_json::Number::from(5_i32)),
    );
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
    assert!(
        provider
            .supported_params(model)
            .expect("the params")
            .is_some_and(|names| names.iter().any(|name| name == "max_output_tokens"))
    );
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
    assert!(
        provider
            .supported_params("gpt-4o")
            .expect("the params")
            .is_some_and(|names| names.iter().any(|name| name == "max_output_tokens"))
    );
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

#[test]
fn extra_body_is_preserved_for_databricks_and_core_providers() {
    let fixture = fixture();
    let configs = route_configs(&fixture);
    let model_info = JsonValue::Null;
    let databricks_request = ConfigRequest {
        model: "databricks-gpt-5-nano",
        provider: "databricks",
        api_base: None,
        model_info: &model_info,
    };
    let databricks = configs
        .create_config(&databricks_request)
        .expect("the databricks provider exists");
    let openai_request = ConfigRequest {
        model: "gpt-4o",
        provider: "openai",
        api_base: None,
        model_info: &model_info,
    };
    let openai = configs
        .create_config(&openai_request)
        .expect("the core provider exists");
    let mut extra = Object::new();
    extra.insert(
        String::from("metadata"),
        PromptJson::Text(String::from("preserved")),
    );
    let request = Object::new();
    let params = CreateParams::default();
    let databricks_body = databricks
        .transform_extra_body(&ExtraBodyRequest {
            extra_body: &extra,
            request: &request,
            model: "databricks-gpt-5-nano",
            params: &params,
        })
        .expect("the databricks extra body maps");
    assert_eq!(databricks_body, extra);
    let openai_body = openai
        .transform_extra_body(&ExtraBodyRequest {
            extra_body: &extra,
            request: &request,
            model: "gpt-4o",
            params: &params,
        })
        .expect("the core extra body maps");
    assert_eq!(openai_body, extra);
}

#[test]
fn only_copilot_routes_keep_stream_item_ids() {
    let fixture = fixture();
    let configs = route_configs(&fixture);
    let model_info = JsonValue::Null;
    let copilot_request = ConfigRequest {
        model: "gpt-4o",
        provider: "github_copilot",
        api_base: None,
        model_info: &model_info,
    };
    let copilot = configs
        .create_config(&copilot_request)
        .expect("the copilot provider exists");
    assert!(copilot.stream_item_ids().is_some());
    let databricks_request = ConfigRequest {
        model: "databricks-gpt-5-nano",
        provider: "databricks",
        api_base: None,
        model_info: &model_info,
    };
    let databricks = configs
        .create_config(&databricks_request)
        .expect("the databricks provider exists");
    assert!(databricks.stream_item_ids().is_none());
}
