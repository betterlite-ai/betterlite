use betterlite_models::decisions::Json;

use super::error::MessagesDispatchError;
use super::records::{
    MESSAGES_ROUTE, MessagesDispatchInput, MessagesPublicRequest, MessagesRouteContext,
};
use crate::api::messages_native_call::records::IS_ASYNC_KEY;
use crate::api::messages_reasoning_route::seams::{ProviderLookup, ProviderResolution};

// _public_request: the bound arguments become the LiteLLMMessagesRequest every native call carries
#[must_use]
pub fn public_request(input: &MessagesDispatchInput) -> Option<MessagesPublicRequest> {
    // fields is None: bind() could not bind the legacy signature, so the call projects to nothing
    let request = input.request.as_ref()?;
    // not isinstance(max_tokens, int): an absent or null max_tokens is not an int either
    let max_tokens = request.max_tokens?;
    // the model and messages guards are enforced earlier: a wrong type fails the typed record's decode
    Some(MessagesPublicRequest {
        model: request.model.clone(),
        messages: request.messages.clone(),
        max_tokens,
        stream: request.stream,
        api_key: request.api_key.clone(),
        api_base: request.api_base.clone(),
        custom_llm_provider: request.custom_llm_provider.clone(),
        kwargs: input.forwarded.clone(),
    })
}

// PublicDispatch._native_request: the request the native-only host serves, or the refusal it raises when none can be
pub fn native_request(
    input: &MessagesDispatchInput,
) -> Result<MessagesPublicRequest, MessagesDispatchError> {
    let request = public_request(input).ok_or(MessagesDispatchError::NotProjected)?;
    // PublicDispatch's bypass: only a literal is_async=True keeps the call off the native path
    if matches!(request.kwargs.get(IS_ASYNC_KEY), Some(Json::Bool(true))) {
        return Err(MessagesDispatchError::Bypassed);
    }
    Ok(request)
}

// _resolved_provider: get_llm_provider's provider, and the caller's custom provider when it refuses the model
fn resolved_provider(
    request: &MessagesPublicRequest,
    provider: &(dyn ProviderResolution + Send + Sync),
) -> Option<String> {
    provider
        .resolve(&ProviderLookup {
            model: Some(request.model.as_str()),
            custom_llm_provider: request.custom_llm_provider.as_deref(),
            api_base: None,
            api_key: None,
        })
        .map(|target| target.provider)
        .or_else(|| request.custom_llm_provider.clone())
}

// _context: the context that records the route, the resolved provider and the requested model
#[must_use]
pub fn route_context(
    request: &MessagesPublicRequest,
    provider: &(dyn ProviderResolution + Send + Sync),
) -> MessagesRouteContext {
    MessagesRouteContext {
        route: MESSAGES_ROUTE,
        provider: resolved_provider(request, provider),
        model: request.model.clone(),
    }
}
