use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_http::proxy::self_hosted_metadata::{SelfHostedCredentials, SelfHostedMetadata};
use betterlite_models::decisions::Json as JsonValue;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::MetadataRequest;
use betterlite_models::model_metadata_resolution::hf_config::HF_CONFIG_BASE_URL;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_registration::JsonObject;
use betterlite_router_ports::proxy_router::model_info::model_info_caches;
use betterlite_router_ports::proxy_router::model_info::record::{RecordTables, full_model_info};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::UtilityRouteError;
use super::decode;
use super::error_response;
use super::metadata::MetadataState;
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
    let metadata = MetadataState::build(
        &state.config,
        &state.executor.model_cost.load(),
        state.shared.router.get().as_deref(),
    );
    let missing = || not_in_map(model, custom_llm_provider);
    let mut typed = cached_record(state, &metadata, model, custom_llm_provider)
        .await
        .ok_or_else(missing)?;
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

// litellm.get_model_info through router-ports' full_model_info: the installed router's read caches, or none without a router
async fn cached_record(
    state: &ServerState,
    metadata: &MetadataState,
    model: &str,
    custom_llm_provider: Option<&str>,
) -> Option<JsonObject> {
    let mut resolution = metadata.resolution();
    if let Some(costs) = &metadata.costs {
        resolution.catalog = &costs.metadata_snapshot(model, custom_llm_provider).catalog;
    }
    let request = MetadataRequest {
        model,
        custom_llm_provider,
        api_base: None,
        api_key: None,
    };
    let client = HfConfigClient {
        client: NoHfConfig,
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    };
    let dynamic = SelfHostedMetadata {
        client: &state.shared.client,
        credentials: &SelfHostedCredentials::from_config(&state.config),
        known: &metadata.cost_map.entries,
    };
    let tables = RecordTables {
        openai: metadata.costs.as_ref().map(|costs| &costs.openai),
        cost_map: &metadata.cost_map,
        model_cost: &metadata.cost_map.entries,
        resolution: &resolution,
        hf: &client,
    };
    let uncached = model_info_caches(0);
    let caches = metadata
        .live
        .as_ref()
        .map_or(&uncached, |live| &live.metadata_caches);
    let mut keys = ModelCostKeys::default();
    full_model_info(&tables, &dynamic, &request, &mut keys, caches).await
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
