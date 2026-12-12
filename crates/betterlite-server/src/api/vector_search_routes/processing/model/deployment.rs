use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_openai::openai_base_config::Object;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::pre_call::route_type::RouteType;

pub(super) fn merge_deployment(
    router: &ProxyRouter,
    row: &DeploymentSpec,
    route: RouteType,
    data: &mut Object,
) {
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
    if (search
        || !data
            .get("custom_llm_provider")
            .is_some_and(JsonValue::is_string))
        && let Some(name) = provider(router, row, search)
    {
        data.insert("custom_llm_provider".to_owned(), JsonValue::String(name));
    }
}

fn provider(router: &ProxyRouter, row: &DeploymentSpec, search: bool) -> Option<String> {
    let model = litellm_model(row);
    let declared = row.litellm_params.get("custom_llm_provider");
    if let Some(Json::Text(name)) = declared {
        Some(name.clone())
    } else if search {
        model
            .split_once('/')
            .and_then(|(prefix, _)| prefix.parse::<ProviderId>().ok())
            .map(|id| id.to_string())
            .or_else(|| (router.inferred)(model))
    } else {
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        resolve(&request, &router.lookup.resolution())
            .ok()
            .map(|resolved| resolved.provider.slug().to_owned())
    }
}
