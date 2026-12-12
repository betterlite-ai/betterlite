use std::collections::BTreeSet;
use std::ptr;

use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_auth::source_auth::source_identity;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use secrecy::ExposeSecret as _;

use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::routing::simple_shuffle::pick_matching;
use crate::state::ServerState;

// _ageneric_api_call_with_fallbacks: a model group or a deployment's own model selects its parameters, credential and provider
#[rustfmt::skip]
pub(super) fn route_model(server: &ServerState, catalog: Option<&ProxyRouter>, key: &UserAPIKeyAuth, data: &mut Object) -> Result<Option<usize>, ProviderFailure> {
    let model = match data.get("model") {
        Some(JsonValue::String(model)) => model.clone(),
        Some(JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_)) | None => return Ok(None),
    };
    if model.is_empty() { return Ok(None); }
    let unknown = || ProviderFailure::deployment(Some(model.as_str()));
    let catalog = catalog.ok_or_else(unknown)?;
    let snapshot = catalog.catalog_snapshot();
    let queries = catalog.catalog_queries(&snapshot);
    let admin = user_api_key_has_admin_view(key);
    let team_id = if admin { None } else { source_identity(key).team_id.filter(|team| !team.is_empty()) };
    let mapped = server.config.sections.pre_call.model_alias_map.get(&model).map(String::as_str).unwrap_or(&model);
    let mut rows = if let Some(row) = queries.lookup.get_deployment(mapped).map_err(|_error| unknown())? {
        if !admin && model_info_text(&row.model_info, "team_id").is_some_and(|owner| team_id != Some(owner)) {
            return Err(unknown());
        }
        vec![row.clone()]
    } else {
        queries.lookup.get_model_list(Some(mapped), team_id).map_err(|_error| unknown())?
    };
    if rows.is_empty() {
        rows.extend(snapshot.models.iter().filter(|row| {
            litellm_model(row) == mapped
                && (admin || model_info_text(&row.model_info, "team_id").is_none_or(|owner| team_id == Some(owner)))
        }).cloned());
    }
    rows.extend(snapshot.models.iter().filter(|row| {
        model_info_text(&row.model_info, "team_public_model_name") == Some(mapped)
            && (admin || model_info_text(&row.model_info, "team_id").is_none_or(|owner| team_id == Some(owner)))
    }).cloned());
    let mut seen = BTreeSet::new();
    let matching: Vec<&ChatDeployment> = rows.iter().filter_map(|row| {
        let id = row.id()?;
        if !seen.insert(id.to_owned()) { return None; }
        let position = snapshot.models.iter().position(|entry| entry.id() == Some(id))?;
        server.executor.deployments.get(position)
    }).collect();
    let deployment = pick_matching(&server.executor, &model, &matching, "a model group or deployment model").map_err(|_error| unknown())?;
    let Some(index) = server.executor.deployments.iter().position(|candidate| ptr::addr_eq(candidate, deployment)) else { return Err(unknown()); };
    let Some(configured) = server.config.model_list.get(index) else { return Err(unknown()); };
    data.insert("model".to_owned(), JsonValue::String(deployment.litellm_model.clone()));
    if let Some(mock) = server.config.sections.mock_response.deployments.get(index).and_then(Option::as_ref) {
        let value = serde_json::to_value(mock).map_err(|_error| ProviderFailure::status(500, "the configured mock response could not be encoded".to_owned()))?;
        data.insert("mock_response".to_owned(), value);
    }
    let params = &configured.litellm_params;
    if let Some(key) = params.api_key.as_ref().filter(|key| !key.expose_secret().is_empty()) {
        data.entry("api_key".to_owned()).or_insert_with(|| JsonValue::String(key.expose_secret().to_owned()));
    }
    if let Some(base) = params.api_base.as_ref().filter(|base| !base.is_empty()) {
        data.entry("api_base".to_owned()).or_insert_with(|| JsonValue::String(base.clone()));
    }
    if let Some(name) = server.config.sections.model_info_v1.deployments.get(index).and_then(|entry| entry.litellm_credential_name.clone()) {
        data.entry("litellm_credential_name".to_owned()).or_insert_with(|| JsonValue::String(name));
    }
    let declared = server.config.sections.provider_resolution.deployments.get(index).and_then(Option::as_deref).filter(|name| !name.is_empty());
    let names = BTreeSet::new();
    let context = ResolutionContext {
        catalog: &server.shared.bundled_catalog, known_model_names: &names, custom_providers: &names,
        environment: &server.shared.environment, registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(), globals: GlobalCredentials::from(&server.config),
    };
    let request = ResolutionRequest { model: &deployment.litellm_model, custom_llm_provider: declared, api_base: None, api_key: None };
    // provider_for_generic_call: the declaration, then the model's own prefix or get_llm_provider's inference
    let request_provider = data.get("custom_llm_provider").and_then(JsonValue::as_str).map(str::to_owned);
    let deployment_prefix = deployment.litellm_model.split_once('/').and_then(|(prefix, _)| prefix.parse::<ProviderId>().ok().map(|provider| provider.to_string()));
    let provider = request_provider
        .or_else(|| declared.map(str::to_owned))
        .or(deployment_prefix)
        .or_else(|| resolve(&request, &context).ok().map(|resolved| resolved.provider.slug().to_owned()));
    if let Some(name) = provider {
        data.entry("custom_llm_provider".to_owned()).or_insert(JsonValue::String(name));
    }
    Ok(Some(index))
}

pub(super) fn validate_argument_fields(data: &Object) -> Option<(&'static str, &JsonValue)> {
    let fields: [(&str, fn(&JsonValue) -> bool); 5] = [
        ("query", |value: &JsonValue| {
            matches!(
                value,
                JsonValue::String(_) | JsonValue::Array(_) | JsonValue::Null
            )
        }),
        ("vector_store_id", |value: &JsonValue| {
            matches!(value, JsonValue::String(_) | JsonValue::Null)
        }),
        ("custom_llm_provider", |value: &JsonValue| {
            matches!(value, JsonValue::String(_) | JsonValue::Null)
        }),
        ("timeout", |value: &JsonValue| {
            value.as_f64().is_some() || value.is_null()
        }),
        ("request_timeout", |value: &JsonValue| {
            value.as_f64().is_some() || value.is_null()
        }),
    ];
    for (field, valid) in fields {
        if let Some(value) = data.get(field).filter(|value| !valid(value)) {
            return Some((field, value));
        }
    }
    match data.get("extra_headers") {
        None | Some(JsonValue::Null) => {}
        Some(JsonValue::Object(headers)) if headers.values().all(JsonValue::is_string) => {}
        Some(value) => return Some(("extra_headers", value)),
    }
    None
}

fn model_info_text<'info>(model_info: &'info JsonObject, field: &str) -> Option<&'info str> {
    match model_info.get(field) {
        Some(Json::Text(value)) => Some(value),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}
