use axum::http::StatusCode;
use betterlite_config::types::ModelDeployment;

use super::TokenCountRequest;
use super::TokenCountResponse;
use super::UtilityRouteError;
use super::deployment_pick::pick_deployment;
use super::local_count::count_local;
use super::provider_counter::count::ProviderCounter;
use super::provider_counter::provider_token_counter;
use crate::state::ServerState;

const PROMPT_OR_MESSAGES: &str = "prompt or messages or contents must be provided";
const DISABLED_MESSAGE: &str = "Token counting is disabled and no provider API result available";
const DEFAULT_ERROR: &str = "Token counting failed";

// LiteLLM's proxy_server.token_counter handler body, which B10197's adapter also calls
pub(super) async fn token_counter(
    state: &ServerState,
    request: &TokenCountRequest,
    call_endpoint: bool,
) -> Result<TokenCountResponse, UtilityRouteError> {
    if request.prompt.is_none() && request.messages.is_none() && request.contents.is_none() {
        return Err(UtilityRouteError::detail(
            StatusCode::BAD_REQUEST,
            String::from(PROMPT_OR_MESSAGES),
        ));
    }
    let picked = pick_deployment(state, &request.model);
    let mut model_to_use = picked
        .as_ref()
        .and_then(|picked| picked.litellm_model_name.clone())
        .unwrap_or_else(|| request.model.clone());
    if call_endpoint && let Some(picked) = &picked {
        let choice = provider_token_counter(state, picked.deployment, picked.index);
        if let Some(model) = choice.model {
            model_to_use = model;
        }
        // a provider counter is attempted only when the provider says it counts, and an error result
        // falls through to the local tokenizer unless counting is disabled
        if let Some(counter) = &choice.counter
            && let Some(answer) = try_provider_count(
                state,
                counter,
                choice.provider.as_deref(),
                picked.deployment,
                &model_to_use,
                request,
            )
            .await?
        {
            return Ok(answer);
        }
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

async fn try_provider_count(
    state: &ServerState,
    counter: &ProviderCounter,
    provider: Option<&str>,
    deployment: &ModelDeployment,
    model_to_use: &str,
    request: &TokenCountRequest,
) -> Result<Option<TokenCountResponse>, UtilityRouteError> {
    if !counter.should_use(provider) {
        return Ok(None);
    }
    match counter
        .count(state, deployment, model_to_use, request)
        .await?
    {
        None => Ok(None),
        Some(answer) if answer.error => {
            if state.config.sections.token_counting.disable_token_counter {
                let message = answer
                    .error_message
                    .clone()
                    .unwrap_or_else(|| String::from(DEFAULT_ERROR));
                return Err(UtilityRouteError::count_error(
                    "token_counting_error",
                    answer.status_code.unwrap_or(500),
                    message,
                ));
            }
            tracing::warn!(
                status = answer.status_code,
                "Provider token counting failed; falling back to the local tokenizer"
            );
            Ok(None)
        }
        Some(answer) => Ok(Some(answer)),
    }
}
