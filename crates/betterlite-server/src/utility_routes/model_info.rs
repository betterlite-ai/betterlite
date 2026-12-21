use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::self_hosted_metadata::{SelfHostedCredentials, SelfHostedMetadata};
use betterlite_models::decisions::Json as JsonValue;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::hf_config::HF_CONFIG_BASE_URL;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::{
    MetadataEnvironment, MetadataRequest, get_model_info_helper,
};
use betterlite_models::provider_metadata_factory::selection::{MetadataQuery, get_provider_info};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::UtilityRouteError;
use super::decode;
use super::error_response;
use super::metadata::MetadataState;
use super::supported_params::supported_openai_params;
use crate::state::ServerState;

#[derive(Deserialize)]
pub(super) struct ModelInfoQuery {
    model: String,
    #[serde(default)]
    custom_llm_provider: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct ModelInfoResponse {
    pub model: String,
    pub custom_llm_provider: String,
    pub model_info: JsonValue,
}

pub(super) async fn model_info_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<ModelInfoQuery>,
) -> Response {
    match lookup(&state, &query.model, query.custom_llm_provider.as_deref()).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error_response(error),
    }
}

// LiteLLM's model_info_lookup: litellm.get_model_info, then the raw cost map entry merged over it
pub(super) async fn lookup(
    state: &ServerState,
    model: &str,
    custom_llm_provider: Option<&str>,
) -> Result<ModelInfoResponse, UtilityRouteError> {
    let metadata =
        MetadataState::build(&state.config, Arc::clone(&state.executor.bundled_catalog))?;
    let mut typed = typed_model_info(state, &metadata, model, custom_llm_provider).await?;
    let missing = || not_in_map(model, custom_llm_provider);
    let key = text_field(&typed, "key").ok_or_else(missing)?;
    let provider = text_field(&typed, "litellm_provider").ok_or_else(missing)?;
    let entry = metadata.cost_map.entries.get(&key).ok_or_else(missing)?;
    let entry_fields: IndexMap<String, JsonValue> = decode(entry)?;
    typed.extend(entry_fields);
    Ok(ModelInfoResponse {
        model: model.to_owned(),
        custom_llm_provider: provider,
        model_info: JsonValue::Object(typed),
    })
}

// litellm.get_model_info's typed fields with the provider overlay and the supported parameters list
async fn typed_model_info(
    state: &ServerState,
    metadata: &MetadataState,
    model: &str,
    custom_llm_provider: Option<&str>,
) -> Result<IndexMap<String, JsonValue>, UtilityRouteError> {
    let request = MetadataRequest {
        model,
        custom_llm_provider,
        api_base: None,
        api_key: None,
    };
    let mut typed = model_info_fields(state, metadata, &request).await?;
    let catalog = metadata.fireworks_catalog(custom_llm_provider, model);
    let query = MetadataQuery {
        catalog: &catalog,
        generation: 0,
    };
    if let Some(overlay) = get_provider_info(model, custom_llm_provider, query) {
        let fields: IndexMap<String, JsonValue> = decode(&overlay)?;
        typed.extend(fields);
    }
    let supported = supported_openai_params(metadata, model, custom_llm_provider);
    let listed = supported.map_or(JsonValue::Null, |names| {
        JsonValue::List(names.into_iter().map(JsonValue::Text).collect())
    });
    typed.insert(String::from("supported_openai_params"), listed);
    Ok(typed)
}

// get_model_info_helper's answer from the self-hosted lookup, the static cost map and the resolver's tables
async fn model_info_fields(
    state: &ServerState,
    metadata: &MetadataState,
    request: &MetadataRequest<'_>,
) -> Result<IndexMap<String, JsonValue>, UtilityRouteError> {
    let resolution = metadata.resolution();
    let environment = MetadataEnvironment {
        model_cost: &metadata.cost_map.entries,
        vertex: &metadata.cost_map.vertex,
        generalizations: &metadata.catalog.generalizations,
        resolution: &resolution,
        normalizers: name_normalizers(),
    };
    let client = HfConfigClient {
        client: NoHfConfig,
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    };
    let credentials = SelfHostedCredentials::from_config(&state.config);
    let dynamic = SelfHostedMetadata {
        client: &state.shared.client,
        credentials: &credentials,
        known: &metadata.cost_map.entries,
    };
    let raw = get_model_info_helper(
        request,
        &environment,
        &mut ModelCostKeys::default(),
        &dynamic,
        &client,
    )
    .await
    .map_err(|_error| not_in_map(request.model, request.custom_llm_provider))?;
    decode(&raw)
}

fn text_field(fields: &IndexMap<String, JsonValue>, name: &str) -> Option<String> {
    match fields.get(name) {
        Some(JsonValue::Text(text)) => Some(text.clone()),
        Some(
            JsonValue::Null
            | JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::List(_)
            | JsonValue::Object(_),
        )
        | None => None,
    }
}

// LiteLLM's 404 detail renders an absent custom_llm_provider as Python's None
fn not_in_map(model: &str, custom_llm_provider: Option<&str>) -> UtilityRouteError {
    UtilityRouteError::Nested {
        status: StatusCode::NOT_FOUND,
        message: format!(
            "model={model}, custom_llm_provider={} is not in the model cost map",
            custom_llm_provider.unwrap_or("None")
        ),
    }
}
