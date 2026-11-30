use std::sync::{Arc, MutexGuard, PoisonError};

use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_router::model_catalog_lookup::alias::{AliasTarget, from_config};
use betterlite_router::simple_shuffle::{Candidate, pick};
use rand::rngs::StdRng;
use serde::Deserialize;

use super::TokenCountRequest;
use super::TokenCountResponse;
use super::UtilityRouteError;
use super::error_response;
use super::local_count::count_local;
use super::provider_counter::provider_token_counter;
use super::token_counter as route_token_counter;
use crate::state::ServerState;

const DISABLED_MESSAGE: &str = "Token counting is disabled and no provider API result available";
const DEFAULT_ERROR: &str = "Token counting failed";

// LiteLLM's proxy_server.token_counter after the request validation: deployment, provider attempt, local count
pub(super) async fn token_counter(
    state: &ServerState,
    request: &TokenCountRequest,
    call_endpoint: bool,
) -> Result<TokenCountResponse, UtilityRouteError> {
    let picked = pick_deployment(state, &request.model);
    let mut model_to_use = picked
        .as_ref()
        .and_then(|held| held.litellm_model_name.clone())
        .unwrap_or_else(|| request.model.clone());
    if call_endpoint
        && let Some(picked) = &picked
        && let Some(answer) = provider_answer(state, picked, request, &mut model_to_use).await?
    {
        return Ok(answer);
    }
    if state.config.sections.token_counting.disable_token_counter {
        return Err(UtilityRouteError::count_error(
            "token_counting_disabled",
            503,
            String::from(DISABLED_MESSAGE),
        ));
    }
    let counted = count_local(state, &model_to_use, request).await?;
    Ok(TokenCountResponse {
        total_tokens: i64::try_from(counted.total_tokens).unwrap_or(i64::MAX),
        request_model: request.model.clone(),
        model_used: model_to_use,
        tokenizer_type: counted.tokenizer_type.to_owned(),
        original_response: None,
        error: false,
        error_message: None,
        status_code: None,
    })
}

// _try_provider_token_count: the provider answers only when it says it counts, and an error result falls through
async fn provider_answer(
    state: &ServerState,
    picked: &Picked<'_>,
    request: &TokenCountRequest,
    model_to_use: &mut String,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let choice = provider_token_counter(state, picked.deployment, picked.index);
    if let Some(model) = choice.model {
        *model_to_use = model;
    }
    let Some(counter) = &choice.counter else {
        return Ok(None);
    };
    if !counter.should_use(choice.provider.as_deref()) {
        return Ok(None);
    }
    let Some(answer) = counter
        .count(state, picked.deployment, model_to_use.as_str(), request)
        .await?
    else {
        return Ok(None);
    };
    if !answer.error {
        return Ok(Some(answer));
    }
    if state.config.sections.token_counting.disable_token_counter {
        let status = answer.status_code.unwrap_or(500);
        let message = answer
            .error_message
            .unwrap_or_else(|| String::from(DEFAULT_ERROR));
        return Err(UtilityRouteError::count_error(
            "token_counting_error",
            status,
            message,
        ));
    }
    tracing::warn!(
        status = answer.status_code,
        "Provider token counting failed; falling back to the local tokenizer"
    );
    Ok(None)
}

pub(super) struct Picked<'config> {
    pub deployment: &'config ModelDeployment,
    // the position in model_list, which provider_resolution.deployments is indexed by
    pub index: usize,
    // LiteLLM's litellm_model_name after the prefix cut, or None when the router answers no deployment
    pub litellm_model_name: Option<String>,
}

// llm_router.async_get_available_deployment: one deployment for the group, aliases resolved one step
pub(super) fn pick_deployment<'state>(
    state: &'state ServerState,
    model: &str,
) -> Option<Picked<'state>> {
    let config = &state.config;
    let group = resolve_group(config, model);
    let candidates: Vec<(usize, &ModelDeployment)> = config
        .model_list
        .iter()
        .enumerate()
        .filter(|(_index, deployment)| deployment.model_name == group)
        .collect();
    if candidates.is_empty() {
        tracing::info!(model, "no deployment matched the model group");
        return None;
    }
    let weights: Vec<Candidate> = candidates
        .iter()
        .map(|(_index, deployment)| Candidate {
            weight: deployment.litellm_params.weight.unwrap_or_default(),
            rpm: deployment.litellm_params.rpm.unwrap_or_default(),
            tpm: deployment.litellm_params.tpm.unwrap_or_default(),
        })
        .collect();
    let mut random: MutexGuard<'_, StdRng> = state
        .executor
        .random
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let position = match pick(&weights, &mut *random) {
        Ok(position) => position,
        Err(error) => {
            tracing::warn!(model, error = %error, "no deployment could be picked");
            return None;
        }
    };
    let (index, deployment) = *candidates.get(position)?;
    let full = deployment.litellm_params.model.clone().unwrap_or_default();
    let cut = full
        .split_once('/')
        .map_or_else(|| full.as_str(), |(_provider, rest)| rest);
    Some(Picked {
        deployment,
        index,
        litellm_model_name: (!cut.is_empty()).then(|| cut.to_owned()),
    })
}

// model_group_alias answers the group a name stands for, as LiteLLM's router does before listing
pub(super) fn resolve_group(config: &Config, model: &str) -> String {
    let aliases = from_config(&config.sections.deployment_catalog.model_group_alias);
    match aliases.get(model).and_then(AliasTarget::resolved) {
        Some(target) => target.to_owned(),
        None => model.to_owned(),
    }
}

#[derive(Deserialize)]
pub(super) struct TokenCounterQuery {
    #[serde(default)]
    call_endpoint: Option<String>,
}

// FastAPI's bool conversion accepts any case and the numbers 0 and 1
fn call_endpoint_flag(value: Option<&str>) -> bool {
    value.is_some_and(|text| {
        // ast-grep-ignore: no-python-habits - FastAPI's bool query conversion takes t, y, f and n, which betterlite_env::flag rejects, and this is query text rather than an env var
        matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "true" | "1" | "on" | "yes" | "t" | "y"
        )
    })
}

pub(super) async fn token_counter_route(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<TokenCounterQuery>,
    Json(body): Json<TokenCountRequest>,
) -> Response {
    let call_endpoint = call_endpoint_flag(query.call_endpoint.as_deref());
    match route_token_counter(&state, &body, call_endpoint).await {
        Ok(answer) => Json(answer).into_response(),
        Err(error) => error_response(error),
    }
}
