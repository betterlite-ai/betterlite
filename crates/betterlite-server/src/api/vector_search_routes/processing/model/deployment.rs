use std::collections::BTreeSet;

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use secrecy::ExposeSecret as _;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::state::ServerState;

pub(super) fn merge_deployment(
    server: &ServerState,
    index: usize,
    data: &mut Object,
) -> Result<(), ProviderFailure> {
    let Some(deployment) = server.executor.deployments.get(index) else {
        return Err(ProviderFailure::deployment(
            data.get("model").and_then(JsonValue::as_str),
        ));
    };
    if server.config.model_list.get(index).is_none() {
        return Err(ProviderFailure::deployment(
            data.get("model").and_then(JsonValue::as_str),
        ));
    }
    data.insert(
        "model".to_owned(),
        JsonValue::String(deployment.litellm_model.clone()),
    );
    merge_mock_response(server, index, data)?;
    merge_credentials(server, index, data);
    merge_provider(server, index, deployment, data);
    Ok(())
}

fn merge_mock_response(
    server: &ServerState,
    index: usize,
    data: &mut Object,
) -> Result<(), ProviderFailure> {
    if let Some(mock) = server
        .config
        .sections
        .mock_response
        .deployments
        .get(index)
        .and_then(Option::as_ref)
    {
        let value = serde_json::to_value(mock).map_err(|_error| {
            ProviderFailure::status(
                500,
                "the configured mock response could not be encoded".to_owned(),
            )
        })?;
        data.insert("mock_response".to_owned(), value);
    }
    Ok(())
}

fn merge_credentials(server: &ServerState, index: usize, data: &mut Object) {
    let Some(params) = server
        .config
        .model_list
        .get(index)
        .map(|config| &config.litellm_params)
    else {
        return;
    };
    if let Some(api_key) = params
        .api_key
        .as_ref()
        .filter(|secret| !secret.expose_secret().is_empty())
    {
        data.entry("api_key".to_owned())
            .or_insert_with(|| JsonValue::String(api_key.expose_secret().to_owned()));
    }
    if let Some(base) = params.api_base.as_ref().filter(|base| !base.is_empty()) {
        data.entry("api_base".to_owned())
            .or_insert_with(|| JsonValue::String(base.clone()));
    }
    if let Some(name) = server
        .config
        .sections
        .model_info_v1
        .deployments
        .get(index)
        .and_then(|entry| entry.litellm_credential_name.clone())
    {
        data.entry("litellm_credential_name".to_owned())
            .or_insert_with(|| JsonValue::String(name));
    }
}

fn merge_provider(
    server: &ServerState,
    index: usize,
    deployment: &ChatDeployment,
    data: &mut Object,
) {
    let declared = server
        .config
        .sections
        .provider_resolution
        .deployments
        .get(index)
        .and_then(Option::as_deref)
        .filter(|name| !name.is_empty());
    if let Some(name) = resolve_provider(server, deployment, declared, data) {
        data.entry("custom_llm_provider".to_owned())
            .or_insert(JsonValue::String(name));
    }
}

fn resolve_provider(
    server: &ServerState,
    deployment: &ChatDeployment,
    declared: Option<&str>,
    data: &Object,
) -> Option<String> {
    let names = BTreeSet::new();
    let context = ResolutionContext {
        catalog: &server.shared.bundled_catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment: &server.shared.environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::from(&server.config),
    };
    let request = ResolutionRequest {
        model: &deployment.litellm_model,
        custom_llm_provider: declared,
        api_base: None,
        api_key: None,
    };
    let request_provider = data
        .get("custom_llm_provider")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let deployment_prefix = deployment
        .litellm_model
        .split_once('/')
        .and_then(|(prefix, _)| {
            prefix
                .parse::<ProviderId>()
                .ok()
                .map(|provider| provider.to_string())
        });
    request_provider
        .or_else(|| declared.map(str::to_owned))
        .or(deployment_prefix)
        .or_else(|| {
            resolve(&request, &context)
                .ok()
                .map(|resolved| resolved.provider.slug().to_owned())
        })
}
