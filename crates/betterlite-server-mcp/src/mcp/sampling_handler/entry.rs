use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_mcp::sampling_convert::model_preferences::resolve_model_from_preferences;
use betterlite_mcp::sampling_convert::response::{
    SamplingErrorData, SamplingResponse, convert_response,
};

use super::access::check_model_access;
use super::budget::check_budgets;
use super::params::CreateMessageRequestParams;
use super::ports::SamplingCallError;
use super::request::build_completion_data;
use super::wiring::{SamplingContext, SamplingWiring};

const AUTH_REQUIRED: &str = "Sampling requires an authenticated user context. Internal or unauthenticated sessions cannot trigger upstream-initiated model calls.";

// handle_sampling_create_message: resolve, authorize, budget, build, guardrail, complete, convert
pub async fn handle_create_message(
    wiring: &SamplingWiring<'_>,
    context: &SamplingContext<'_>,
    params: &CreateMessageRequestParams,
    authenticated: Option<&UserAPIKeyAuth>,
) -> Result<SamplingResponse, Box<ProxyException>> {
    let Some(caller) = authenticated else {
        return Ok(SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: AUTH_REQUIRED.to_owned(),
        }));
    };
    let model = match resolve_model_from_preferences(
        params.model_preferences.as_ref(),
        available_model_names(wiring),
        wiring.catalog.default_model,
        wiring.catalog.fallback_sampling_model,
        wiring.catalog.model_info,
    ) {
        Ok(model) => model,
        Err(error) => {
            return Ok(SamplingResponse::Error(SamplingErrorData {
                code: -1,
                message: format!("Sampling failed: {error}"),
            }));
        }
    };
    if let Some(denial) = check_model_access(&model, wiring, caller).await {
        return Ok(SamplingResponse::Error(denial));
    }
    if let Some(denial) = check_budgets(&model, context, wiring, caller).await {
        return Ok(SamplingResponse::Error(denial));
    }
    match run_completion(params, &model, context, wiring, caller).await {
        Ok(response) => Ok(response),
        Err(SamplingCallError::Propagated(exception)) => Err(exception),
        Err(SamplingCallError::Failed(message)) => Ok(SamplingResponse::Error(SamplingErrorData {
            code: -1,
            message: format!("Sampling failed: {message}"),
        })),
    }
}

// llm_router.get_model_names() when it names any model, litellm.model_list only when it does not
const fn available_model_names<'names>(wiring: &SamplingWiring<'names>) -> &'names [String] {
    if wiring.catalog.router_model_names.is_empty() {
        wiring.catalog.model_list_names
    } else {
        wiring.catalog.router_model_names
    }
}

async fn run_completion(
    params: &CreateMessageRequestParams,
    model: &str,
    context: &SamplingContext<'_>,
    wiring: &SamplingWiring<'_>,
    caller: &UserAPIKeyAuth,
) -> Result<SamplingResponse, SamplingCallError> {
    let data = build_completion_data(params, model, caller, context, wiring).await?;
    let guarded = wiring.pipeline.guardrails(data, caller).await?;
    let response = wiring.pipeline.complete(guarded).await?;
    convert_response(&response, model).map_err(|error| SamplingCallError::Failed(error.to_string()))
}
