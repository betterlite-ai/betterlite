#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_context::non_default_params::Params;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json as CallJson;
use betterlite_openai::response_input::ResponsesInput;
use betterlite_openai::sail_common::error::SailError;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use tokio::sync::Mutex as AsyncMutex;

use super::{map_sail_params, sail_extra_body, without_service_tier};
use crate::api::responses_create::deps::{ConfigRequest, CreateConfigFactory as _};
use crate::api::responses_create_http::config::{
    CreateConfig as _, CreateParams, CreateTransformRequest, ExtraBodyRequest, Headers,
};
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_parameters::provider::ResponsesParamProvider as _;
use crate::api::responses_routes::configs::{ResponsesConfigs, ResponsesProviderConfig};
use crate::api::subscription_dispatch::SubscriptionRuntime;
use crate::api::vector_store_http_write::error::BaseLlmException;

fn params(text: &str) -> Params {
    serde_json::from_str(text).unwrap()
}

fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn object(text: &str) -> Object {
    serde_json::from_str(text).unwrap()
}

// Sail reads no environment name, so its binding gets the empty environment-only reader
fn sail_secrets() -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
    }
}

fn sail_runtime() -> SubscriptionRuntime {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    SubscriptionRuntime::new(&config, &client)
}

fn sail_binding<'env>(
    secrets: &'env LiveSecrets,
    runtime: &'env SubscriptionRuntime,
) -> ResponsesProviderConfig<'env> {
    ResponsesConfigs {
        secrets,
        subscription: runtime,
        copilot_native: false,
        normalize: Ok,
    }
    .create_config(&ConfigRequest {
        model: "sail-model",
        provider: "sail",
        api_base: None,
        model_info: &JsonValue::Null,
    })
    .unwrap()
}

#[test]
fn service_tier_is_rewritten_as_a_completion_window() {
    let mapped =
        map_sail_params(&params(r#"{"service_tier":"flex"}"#), "sail-model", false).unwrap();
    assert_eq!(mapped.get("service_tier"), Some(&value(r#""flex""#)));
    assert_eq!(
        mapped.get("metadata"),
        Some(&value(r#"{"completion_window":"flex"}"#))
    );
}

#[test]
fn a_caller_window_of_standard_bills_as_balanced() {
    let mapped = map_sail_params(
        &params(r#"{"metadata":{"completion_window":"standard","trace":"t"}}"#),
        "sail-model",
        false,
    )
    .unwrap();
    assert_eq!(mapped.get("service_tier"), Some(&value(r#""balanced""#)));
    assert_eq!(
        mapped.get("metadata"),
        Some(&value(r#"{"trace":"t","completion_window":"standard"}"#))
    );
}

#[test]
fn auto_drops_the_window_and_an_unknown_tier_is_unsupported() {
    let mapped = map_sail_params(
        &params(r#"{"service_tier":"auto","model":"kept"}"#),
        "sail-model",
        false,
    )
    .unwrap();
    assert!(!mapped.contains_key("service_tier"));
    assert!(!mapped.contains_key("metadata"));
    assert_eq!(mapped.get("model"), Some(&value(r#""kept""#)));

    let error =
        map_sail_params(&params(r#"{"service_tier":"turbo"}"#), "sail-model", false).unwrap_err();
    let ResponsesParametersError::UnsupportedParams {
        provider, params, ..
    } = error
    else {
        panic!("the unknown tier must be an unsupported parameter")
    };
    assert_eq!(provider, "sail");
    assert_eq!(params, "service_tier");
}

#[test]
fn dropping_an_unknown_tier_removes_it_instead_of_failing() {
    let mapped =
        map_sail_params(&params(r#"{"service_tier":"turbo"}"#), "sail-model", true).unwrap();
    assert!(!mapped.contains_key("service_tier"));
    assert!(!mapped.contains_key("metadata"));
}

#[test]
fn two_different_windows_are_unsupported() {
    let error = map_sail_params(
        &params(r#"{"service_tier":"flex","metadata":{"completion_window":"asap"}}"#),
        "sail-model",
        false,
    )
    .unwrap_err();
    let ResponsesParametersError::UnsupportedParams { params, .. } = error else {
        panic!("the conflicting windows must be an unsupported parameter")
    };
    assert_eq!(params, "service_tier");
}

#[test]
fn the_request_transform_removes_only_the_service_tier() {
    let data = object(
        r#"{"model":"sail-model","input":"hello","service_tier":"flex","metadata":{"completion_window":"flex"}}"#,
    );
    let stripped = without_service_tier(data);
    assert!(!stripped.contains_key("service_tier"));
    assert_eq!(stripped.get("model"), Some(&json(r#""sail-model""#)));
    assert_eq!(
        stripped.get("metadata"),
        Some(&json(r#"{"completion_window":"flex"}"#))
    );
}

#[test]
fn extra_body_metadata_merges_under_the_request_metadata() {
    let merged = sail_extra_body(
        &object(r#"{"custom":"x","metadata":{"a":1,"trace":"extra"}}"#),
        &object(r#"{"metadata":{"trace":"request"}}"#),
        "sail-model",
        &CreateParams::default(),
    )
    .unwrap();
    assert_eq!(merged.get("custom"), Some(&json(r#""x""#)));
    assert_eq!(
        merged.get("metadata"),
        Some(&json(r#"{"a":1,"trace":"request"}"#))
    );
}

#[test]
fn extra_body_service_tier_is_rejected_with_the_provider_status() {
    let error = sail_extra_body(
        &object(r#"{"service_tier":"flex"}"#),
        &object("{}"),
        "sail-model",
        &CreateParams::default(),
    )
    .unwrap_err();
    let exception = error.source.downcast_ref::<BaseLlmException>().unwrap();
    assert_eq!(exception.status_code, 400);
    assert!(exception.message.contains("service_tier"));
}

#[test]
fn extra_body_metadata_window_is_rejected_unless_dropping() {
    let request = object("{}");
    let error = sail_extra_body(
        &object(r#"{"metadata":{"completion_window":"flex"}}"#),
        &request,
        "sail-model",
        &CreateParams::default(),
    )
    .unwrap_err();
    let exception = error.source.downcast_ref::<BaseLlmException>().unwrap();
    assert_eq!(exception.status_code, 400);

    let mut params = CreateParams::default();
    params
        .extra
        .insert(String::from("drop_params"), CallJson::Bool(true));
    let merged = sail_extra_body(
        &object(r#"{"metadata":{"completion_window":"flex"}}"#),
        &request,
        "sail-model",
        &params,
    )
    .unwrap();
    assert_eq!(merged, object("{}"));
}

#[test]
fn the_unsupported_param_names_the_sail_variant() {
    let error = SailError::UnsupportedCallerWindow {
        model: String::from("sail-model"),
        completion_window: String::from("\"hourly\""),
    };
    assert_eq!(
        super::unsupported_param(&error),
        "metadata.completion_window"
    );
}

#[test]
fn the_sail_responses_binding_maps_and_strips_its_window() {
    let secrets = sail_secrets();
    let runtime = sail_runtime();
    let binding = sail_binding(&secrets, &runtime);
    let mapped = binding
        .map_params(&params(r#"{"service_tier":"flex"}"#), "sail-model", false)
        .unwrap();
    assert_eq!(
        mapped.get("metadata"),
        Some(&value(r#"{"completion_window":"flex"}"#))
    );
    let input = ResponsesInput::Text(String::from("hello"));
    let optional = object(r#"{"service_tier":"flex"}"#);
    let body = binding
        .transform_request(&CreateTransformRequest {
            model: "sail-model",
            input: &input,
            optional_params: &optional,
            params: &CreateParams::default(),
            headers: &Headers::new(),
        })
        .unwrap();
    assert!(!body.contains_key("service_tier"));
    assert_eq!(body.get("model"), Some(&json(r#""sail-model""#)));
}

#[test]
fn the_sail_responses_binding_merges_its_extra_body() {
    let secrets = sail_secrets();
    let runtime = sail_runtime();
    let binding = sail_binding(&secrets, &runtime);
    let merged = binding
        .transform_extra_body(&ExtraBodyRequest {
            extra_body: &object(r#"{"custom":"x","metadata":{"a":1,"trace":"extra"}}"#),
            request: &object(r#"{"metadata":{"trace":"request"}}"#),
            model: "sail-model",
            params: &CreateParams::default(),
        })
        .unwrap();
    assert_eq!(merged.get("custom"), Some(&json(r#""x""#)));
    assert_eq!(
        merged.get("metadata"),
        Some(&json(r#"{"a":1,"trace":"request"}"#))
    );
}
