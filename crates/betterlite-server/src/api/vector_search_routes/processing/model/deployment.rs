use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::openai_base_config::Object;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::pre_call::route_type::RouteType;

pub(super) fn merge_deployment(
    router: &ProxyRouter,
    row: &DeploymentSpec,
    route: RouteType,
    data: &mut Object,
) -> Result<(), ProviderFailure> {
    let model = litellm_model(row);
    data.insert("model".to_owned(), JsonValue::from(model));
    for field in ["api_key", "api_base", "litellm_credential_name"] {
        if let Some(Json::Text(value)) = row.litellm_params.get(field)
            && !value.is_empty()
        {
            data.entry(field.to_owned())
                .or_insert_with(|| JsonValue::String(value.clone()));
        }
    }
    if let Some(Json::Bool(verify)) = row.litellm_params.get("ssl_verify") {
        data.entry("ssl_verify".to_owned())
            .or_insert(JsonValue::Bool(*verify));
    }
    let search = route == RouteType::VectorStoreSearch;
    let provider = provider_name(router, row, search)?;
    let supplied = data
        .get("custom_llm_provider")
        .is_some_and(JsonValue::is_string);
    if let Some(name) = provider
        && (search || !supplied)
    {
        data.insert("custom_llm_provider".to_owned(), JsonValue::String(name));
    }
    Ok(())
}

fn provider_name(
    router: &ProxyRouter,
    row: &DeploymentSpec,
    search: bool,
) -> Result<Option<String>, ProviderFailure> {
    let model = litellm_model(row);
    if let Some(Json::Text(name)) = row.litellm_params.get("custom_llm_provider") {
        return Ok(Some(name.clone()));
    }
    if search {
        let prefix = model
            .split_once('/')
            .and_then(|(name, _)| name.parse::<ProviderId>().ok());
        return Ok(prefix
            .map(|id| id.to_string())
            .or_else(|| (router.inferred)(model)));
    }
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let resolved = resolve(&request, &router.lookup.resolution())
        .map_err(|error| ProviderFailure::status(400, error.to_string()))?;
    Ok(Some(resolved.provider.slug().to_owned()))
}
