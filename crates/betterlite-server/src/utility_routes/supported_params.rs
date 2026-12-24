use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_models::full_model_metadata::parameters::SupportedParameterSource as _;
use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_router_ports::proxy_router::parameters::OpenAiParameters;
use serde::{Deserialize, Serialize};

use super::UtilityRouteError;
use super::error_response;
use super::metadata::MetadataState;
use super::token_count::resolve_group;
use crate::state::ServerState;

#[derive(Deserialize)]
pub(super) struct SupportedParamsQuery {
    model: String,
}

#[derive(Serialize)]
struct SupportedParamsBody {
    supported_openai_params: Option<Vec<String>>,
}

pub(super) async fn supported_openai_params_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<SupportedParamsQuery>,
) -> Response {
    match lookup(&state, &query.model) {
        Ok(params) => Json(SupportedParamsBody {
            supported_openai_params: params,
        })
        .into_response(),
        Err(error) => error_response(error),
    }
}

// LiteLLM's supported_openai_params route: the group's first litellm model, then B175's lookup
pub(super) fn lookup(
    state: &ServerState,
    model: &str,
) -> Result<Option<Vec<String>>, UtilityRouteError> {
    let group = resolve_group(&state.config, model);
    let target = state
        .config
        .model_list
        .iter()
        .find(|deployment| deployment.model_name == group)
        .and_then(|deployment| deployment.litellm_params.model.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| model.to_owned());
    let metadata = MetadataState::build(
        &state.config,
        Arc::clone(&state.executor.bundled_catalog),
        state.shared.router.get().as_deref(),
    )
    .map_err(|_error| could_not_map(model))?;
    let resolution = metadata.resolution();
    let (litellm_model, provider) =
        if let Some(declared) = authenticating_provider(Some(&target), None) {
            let prefix = <&'static str>::from(declared);
            let stripped = target
                .strip_prefix(prefix)
                .and_then(|rest| rest.strip_prefix('/'))
                .map_or_else(|| target.clone(), str::to_owned);
            (stripped, String::from(prefix))
        } else {
            let request = ResolutionRequest {
                model: &target,
                custom_llm_provider: None,
                api_base: None,
                api_key: None,
            };
            let resolved = resolve(&request, &resolution).map_err(|_error| could_not_map(model))?;
            (resolved.model, resolved.provider.slug().to_owned())
        };
    Ok(supported_openai_params(
        &metadata,
        &litellm_model,
        Some(&provider),
    ))
}

fn could_not_map(model: &str) -> UtilityRouteError {
    UtilityRouteError::Nested {
        status: StatusCode::BAD_REQUEST,
        message: format!("Could not map model={model}"),
    }
}

// B175's get_supported_openai_params for the provider a caller names, over the bundled cost map entries
pub(super) fn supported_openai_params(
    metadata: &MetadataState,
    model: &str,
    provider: Option<&str>,
) -> Option<Vec<String>> {
    let resolution = metadata.resolution();
    let parameters = OpenAiParameters {
        resolution: &resolution,
        cost_map: &metadata.cost_map,
    };
    match parameters.supported_openai_params(model, provider) {
        Ok(answer) => answer,
        Err(never) => match never {},
    }
}
