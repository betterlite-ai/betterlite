use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::{
    MetadataEnvironment, MetadataRequest, get_model_info_helper,
};
use betterlite_models::provider_metadata_factory::selection::{MetadataQuery, get_provider_info};
use indexmap::IndexMap;
use serde::Serialize;

use super::UtilityRouteError;
use super::metadata::MetadataState;
use super::supported_params::supported_openai_params;
use crate::state::ServerState;

#[derive(Serialize)]
pub(super) struct ModelInfoResponse {
    pub model: String,
    pub custom_llm_provider: String,
    pub model_info: Json,
}

// LiteLLM's model_info_lookup: litellm.get_model_info, then the raw cost map entry merged over it
pub(super) async fn lookup(
    state: &ServerState,
    model: &str,
    custom_llm_provider: Option<&str>,
) -> Result<ModelInfoResponse, UtilityRouteError> {
    let metadata =
        MetadataState::build(&state.config, Arc::clone(&state.executor.bundled_catalog))?;
    let resolution = metadata.resolution();
    let request = MetadataRequest {
        model,
        custom_llm_provider,
        api_base: None,
        api_key: None,
    };
    let environment = MetadataEnvironment {
        model_cost: &metadata.cost_map.entries,
        vertex: &metadata.cost_map.vertex,
        generalizations: &metadata.catalog.generalizations,
        resolution: &resolution,
        normalizers: metadata.normalizers(),
    };
    let mut keys = ModelCostKeys::default();
    let raw = get_model_info_helper(
        &request,
        &environment,
        &mut keys,
        &NoDynamicMetadata,
        &metadata.hf_client(),
    )
    .await
    .map_err(|_error| not_in_map(model, custom_llm_provider))?;
    let mut typed: IndexMap<String, Json> = parse_object(raw.get())?;
    let catalog = metadata.fireworks_catalog(custom_llm_provider, model);
    if let Some(overlay) = get_provider_info(
        model,
        custom_llm_provider,
        MetadataQuery {
            catalog: &catalog,
            generation: 0,
        },
    ) {
        let value = serde_json::to_value(&overlay)
            .map_err(|error| UtilityRouteError::internal(error.to_string()))?;
        let fields: IndexMap<String, Json> = serde_json::from_value(value)
            .map_err(|error| UtilityRouteError::internal(error.to_string()))?;
        typed.extend(fields);
    }
    let supported = supported_openai_params(&metadata, model, custom_llm_provider);
    let supported_json = supported.map_or(Json::Null, |names| {
        Json::List(names.into_iter().map(Json::Text).collect())
    });
    typed.insert("supported_openai_params".to_owned(), supported_json);
    let key = match typed.get("key") {
        Some(Json::Text(key)) => key.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => return Err(not_in_map(model, custom_llm_provider)),
    };
    let provider = match typed.get("litellm_provider") {
        Some(Json::Text(provider)) => provider.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => return Err(not_in_map(model, custom_llm_provider)),
    };
    let Some(entry) = metadata.cost_map.entries.get(&key) else {
        return Err(not_in_map(model, custom_llm_provider));
    };
    let entry_fields = parse_object(entry.get())?;
    typed.extend(entry_fields);
    Ok(ModelInfoResponse {
        model: model.to_owned(),
        custom_llm_provider: provider,
        model_info: Json::Object(typed),
    })
}

fn parse_object(text: &str) -> Result<IndexMap<String, Json>, UtilityRouteError> {
    serde_json::from_str(text).map_err(|error| UtilityRouteError::internal(error.to_string()))
}

// LiteLLM's 404 detail renders an absent custom_llm_provider as Python's None
fn not_in_map(model: &str, custom_llm_provider: Option<&str>) -> UtilityRouteError {
    UtilityRouteError::nested(
        StatusCode::NOT_FOUND,
        format!(
            "model={model}, custom_llm_provider={} is not in the model cost map",
            custom_llm_provider.unwrap_or("None")
        ),
    )
}
