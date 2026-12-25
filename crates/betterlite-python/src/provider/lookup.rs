use betterlite_models::identity::declared::authenticating_provider;
use betterlite_models::resolution::{ResolutionRequest, resolve};

use crate::provider::convert::{HandlerRequest, LookupRequest, LookupResult};
use crate::provider::error::ProviderError;
use crate::provider::snapshot::ProviderSnapshot;

// get_llm_provider's own early check raises a ValueError that the outer catch turns into this BadRequestError.
const MODEL_MISSING: &str = "GetLLMProvider Exception - model parameter is required but was None. Please provide a valid model name.\n\noriginal model: None";

pub(crate) fn get_llm_provider(
    snapshot: &ProviderSnapshot,
    request: &LookupRequest,
) -> Result<LookupResult, ProviderError> {
    let Some(model) = request.model.as_deref() else {
        return Err(ProviderError::BadRequest {
            message: MODEL_MISSING.to_owned(),
            model: None,
        });
    };
    let resolved = resolve(
        &ResolutionRequest {
            model,
            custom_llm_provider: request.custom_llm_provider.as_deref(),
            api_base: request.api_base.as_deref(),
            api_key: request.api_key.as_ref(),
        },
        &snapshot.context(),
    )
    .map_err(|error| {
        let failure = error.get_llm_provider_failure(model);
        ProviderError::BadRequest {
            message: failure.message,
            model: Some(failure.model),
        }
    })?;
    Ok(LookupResult {
        model: resolved.model,
        provider: resolved.provider.slug().to_owned(),
        api_key: resolved.api_key,
        api_base: resolved.api_base,
    })
}

pub(crate) fn declared_authenticating(request: &HandlerRequest) -> Option<String> {
    authenticating_provider(
        request.model.as_deref(),
        request.custom_llm_provider.as_deref(),
    )
    .map(|provider| <&'static str>::from(provider).to_owned())
}
