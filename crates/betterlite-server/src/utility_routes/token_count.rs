use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::loader::parse_deployment;
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_models::decisions::Json as ModelJson;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::model_catalog_lookup::alias::{AliasTarget, from_config};
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{RouterError, Selection};
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

use super::TokenCountRequest;
use super::TokenCountResponse;
use super::UtilityRouteError;
use super::error_response;
use super::internal;
use super::local_count::count_local;
use super::provider_counter::provider_token_counter;
use super::token_counter as route_token_counter;
use crate::proxy_router::handle::chat_params;
use crate::state::ServerState;
use crate::state::request_setup::snapshot;

const DISABLED_MESSAGE: &str = "Token counting is disabled and no provider API result available";

// LiteLLM's proxy_server.token_counter after the request validation: deployment, provider attempt, local count
pub(super) async fn token_counter(
    state: &ServerState,
    request: &TokenCountRequest,
    call_endpoint: bool,
) -> Result<TokenCountResponse, UtilityRouteError> {
    let picked = select(state, &request.model)
        .await
        .inspect_err(selection_error)
        .ok();
    let mut model_to_use = picked
        .as_ref()
        .and_then(|held| held.litellm_model_name.clone())
        .unwrap_or_else(|| request.model.clone());
    if call_endpoint
        && let Some(deployment) = picked
        && let Some(answer) = provider_answer(state, deployment, request, &mut model_to_use).await?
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
    mut picked: Picked,
    request: &TokenCountRequest,
    model_to_use: &mut String,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    let slot = picked.provider_slot(state);
    let deployment = picked.provider_params(state)?;
    let choice = provider_token_counter(state, &deployment, slot);
    if let Some(model) = choice.model {
        *model_to_use = model;
    }
    let Some(counter) = &choice.counter else {
        return Ok(None);
    };
    if !counter.should_use(choice.provider.as_deref()) {
        return Ok(None);
    }
    let pending = counter.count(state, &deployment, model_to_use.as_str(), request);
    let Some(answer) = Box::pin(pending).await? else {
        return Ok(None);
    };
    if !answer.error {
        return Ok(Some(answer));
    }
    if state.config.sections.token_counting.disable_token_counter {
        let status = answer.status_code.unwrap_or(500);
        let message = answer
            .error_message
            .unwrap_or_else(|| String::from("Token counting failed"));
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

#[derive(Serialize)]
struct Picked {
    model_name: String,
    litellm_params: JsonObject,
    model_info: JsonObject,
    #[serde(skip)]
    litellm_model_name: Option<String>,
}

fn selection_error(error: &RouterError) {
    tracing::error!(
        %error,
        "litellm.proxy.proxy_server.token_counter(): Exception occured while getting deployment"
    );
}

async fn select(state: &ServerState, model: &str) -> Result<Picked, RouterError> {
    let calls = state.shared.router_calls.get().ok_or("no router")?;
    let request = RequestMap::new();
    let selection = Selection(model, &ModelJson::Null, None, &request, None, None);
    let row = calls.completion.parts.routing.select(&selection).await?;
    let full = text(&row.litellm_params, "model").unwrap_or_default();
    let cut = full.split_once('/').map_or(full, |(_provider, rest)| rest);
    let litellm_model_name = (!cut.is_empty()).then(|| cut.to_owned());
    Ok(Picked {
        model_name: row.model_name,
        litellm_params: row.litellm_params,
        model_info: row.model_info,
        litellm_model_name,
    })
}

impl Picked {
    fn provider_params(
        &mut self,
        state: &ServerState,
    ) -> Result<ModelDeployment, UtilityRouteError> {
        if let Some(name) = text(&self.litellm_params, "litellm_credential_name")
            && let Some(item) = state.shared.credentials.find_credential(name)
        {
            for (key, value) in snapshot(&[item]).values(name) {
                self.litellm_params.entry(key).or_insert(value);
            }
        }
        let source =
            SecretString::from(serde_json::to_string(self).map_err(|error| internal(&error))?);
        parse_deployment(source.expose_secret(), &state.shared.environment)
            .map_err(|error| internal(&error))
    }

    // Only the original file row may provide the legacy adapter's custom provider and Vertex pins.
    // A row added or replaced at runtime has no such slot and uses its own connection parameters.
    fn provider_slot(&self, state: &ServerState) -> usize {
        let slots = &state.executor.deployments;
        let id = text(&self.model_info, "id");
        for (index, row) in slots.iter().enumerate() {
            if Some(row.model_id.as_str()) != id || row.model_group != self.model_name {
                continue;
            }
            if let Some(raw) = chat_params(&state.config, index)
                && let Ok(params) = litellm_params(&raw)
                && generate_model_id(&self.model_name, &params)
                    == generate_model_id(&self.model_name, &self.litellm_params)
            {
                return index;
            }
        }
        slots.len()
    }
}

// model_group_alias answers the group a name stands for, as LiteLLM's router does before listing
pub(super) fn resolve_group(config: &Config, model: &str) -> String {
    let aliases = from_config(&config.sections.deployment_catalog.model_group_alias);
    let target = aliases.get(model).and_then(AliasTarget::resolved);
    target.unwrap_or(model).to_owned()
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
