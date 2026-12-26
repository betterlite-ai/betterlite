#![cfg(test)]

use crate::api::responses_create::deps::{ConfigRequest, CreateConfigFactory as _};
use crate::api::responses_create_http::config::{CreateConfig as _, CreateParams, Headers};
use crate::api::responses_parameters::provider::ResponsesParamProvider as _;
use crate::api::responses_routes::configs::{ResponsesConfigs, ResponsesProviderConfig};
use crate::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

fn runtime() -> SubscriptionRuntime {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .unwrap();
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    SubscriptionRuntime::new(&config, &client)
}

#[rstest]
#[case::native("prism", true)]
#[case::store_override("parasail", true)]
#[case::chat_only("scx-ai", false)]
#[case::unknown("not-a-provider", false)]
#[tokio::test]
async fn json_responses_uses_descriptor_support_and_credentials(
    #[case] provider: &str,
    #[case] supported: bool,
) {
    let environment = BTreeMap::from([
        (String::from("PRISM_API_KEY"), String::from("fixture-key")),
        (
            String::from("PRISM_API_BASE"),
            String::from("https://mock.test/v1/"),
        ),
    ]);
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    };
    let subscription = runtime();
    let configs = ResponsesConfigs {
        secrets: &secrets,
        subscription: &subscription,
        copilot_native: false,
        normalize: Ok,
    };
    let request = ConfigRequest {
        model: "fixture",
        provider,
        api_base: None,
        model_info: &JsonValue::Null,
    };
    let selected = configs.create_config(&request);
    assert_eq!(selected.is_some(), supported);
    if let Some(policy) = selected {
        assert_policy(provider, &policy).await;
    }
}

async fn assert_policy(provider: &str, policy: &ResponsesProviderConfig<'_>) {
    let params = CreateParams::default();
    let mapped = policy
        .map_params(
            &serde_json::from_str(r#"{"store":true}"#).unwrap(),
            "fixture",
            false,
        )
        .unwrap();
    assert_eq!(
        mapped.get("store"),
        Some(&JsonValue::Bool(provider != "parasail"))
    );
    if provider == "prism" {
        assert_eq!(
            policy.complete_url(&params).await.unwrap(),
            "https://mock.test/v1/responses"
        );
        let headers = policy
            .validate_environment(Headers::new(), "fixture", &params)
            .await
            .unwrap();
        assert_eq!(
            headers.get("Authorization"),
            Some(&String::from("Bearer fixture-key"))
        );
    }
}

#[rstest]
#[case::openai("openai", "openai")]
#[case::json("prism", "json_provider")]
#[tokio::test]
async fn responses_factory_keeps_names_and_endpoint_eligibility(
    #[case] provider: &str,
    #[case] name: &str,
) {
    use crate::api::responses_provider_selection::provider_config::ConfigLookup as _;
    let environment =
        BTreeMap::from([(String::from("OPENAI_API_KEY"), String::from("openai-key"))]);
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    };
    let subscription = runtime();
    let configs = ResponsesConfigs {
        secrets: &secrets,
        subscription: &subscription,
        copilot_native: false,
        normalize: Ok,
    };
    let request = ConfigRequest {
        model: "fixture",
        provider,
        api_base: None,
        model_info: &JsonValue::Null,
    };
    let policy = configs.create_config(&request).unwrap();
    assert_eq!(policy.name(), name);
    assert!(
        configs
            .responses_api_config("fixture", provider, None)
            .is_some()
    );
    if provider == "openai" {
        assert_openai_key(&policy).await;
    }
    assert!(
        configs
            .responses_api_config("fixture", "scx-ai", None)
            .is_none()
    );
}

async fn assert_openai_key(policy: &ResponsesProviderConfig<'_>) {
    let headers = policy
        .validate_environment(Headers::new(), "fixture", &CreateParams::default())
        .await
        .unwrap();
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer openai-key")
    );
}
