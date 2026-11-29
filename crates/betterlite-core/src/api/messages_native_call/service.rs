use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::MessagesConfigSelector;
use super::error::MessagesNativeCallError;
use super::params::{native_params, strip_provider_specific_fields};
use super::prepare::{Prepared, forward_call, prepare};
use super::records::{
    COMPACTION_KEY, MOCK_RESPONSE_KEY, MODEL_INFO_KEY, McpExpansionCall, MessagesNativeCallInput,
    MessagesNativeCallResult,
};
use super::seams::{
    McpExpansion, MessagesNativeCallSeams, NativeMessagesCall, NativeMessagesPort,
    NativeMessagesTarget,
};
use super::selection::{self, should_route_to_responses_api};
use crate::api::messages_options::mock::mock_message;
use crate::api::messages_reasoning_route::seams::BridgePolicy;

pub(super) async fn dispatch<C, Selector, Port>(
    input: &MessagesNativeCallInput,
    seams: &MessagesNativeCallSeams<'_, Selector>,
    port: &Port,
) -> Result<MessagesNativeCallResult, MessagesNativeCallError>
where
    C: Send,
    Selector: MessagesConfigSelector<C> + Sync + ?Sized,
    Port: NativeMessagesPort<C>,
{
    let prepared = prepare(input, seams.provider, seams.cache)?;
    if let Some(result) = short_circuit(&prepared, seams.mcp)? {
        return Ok(result);
    }
    if let Some(target) = native_target(&prepared, seams.selector) {
        return execute_native(&prepared, target, seams.catalogs, port).await;
    }
    bridge_result(&prepared, seams.bridge)
}

// mock_response returns before the MCP check, which returns before any config is selected
fn short_circuit(
    prepared: &Prepared<'_>,
    mcp: &(dyn McpExpansion + Send + Sync),
) -> Result<Option<MessagesNativeCallResult>, MessagesNativeCallError> {
    if let Some(text) = mock_response(&prepared.kwargs) {
        let message = mock_message(&prepared.resolved.model, Some(text))?;
        return Ok(Some(MessagesNativeCallResult::Mock(Box::new(message))));
    }
    let request = &prepared.input.request;
    let tools = request.tools.as_deref().unwrap_or_default();
    if prepared.flags.skip_mcp || tools.is_empty() || !mcp.expands(tools) {
        return Ok(None);
    }
    Ok(Some(MessagesNativeCallResult::Mcp(Box::new(
        McpExpansionCall {
            call: forward_call(prepared, &prepared.resolved.model),
            container: request.container.clone(),
        },
    ))))
}

// litellm_params.mock_response and isinstance(..., str): only a non-empty string mocks the call
fn mock_response(kwargs: &IndexMap<String, Json>) -> Option<&str> {
    match kwargs.get(MOCK_RESPONSE_KEY) {
        Some(Json::Text(text)) if !text.is_empty() => Some(text.as_str()),
        _ => None,
    }
}

// The provider config first, then the deployment's pass-through opt-in, then the bridges
fn native_target<C, Selector: MessagesConfigSelector<C> + ?Sized>(
    prepared: &Prepared<'_>,
    selector: &Selector,
) -> Option<NativeMessagesTarget<C>> {
    if selection::is_known_provider(&prepared.resolved.provider)
        && let Some(config) = selector.select(&prepared.resolved.provider, &prepared.resolved.model)
    {
        return Some(NativeMessagesTarget::Provider(config));
    }
    let model_info = prepared.kwargs.get(MODEL_INFO_KEY);
    if !selection::deployment_passes_through(model_info) {
        return None;
    }
    Some(NativeMessagesTarget::OpenAiLike {
        cache_control_ttl: selection::supports_cache_control_ttl(model_info),
    })
}

// kwargs.get("compaction") is None allows an explicit null; the bridges then see the original model
fn bridge_result(
    prepared: &Prepared<'_>,
    policy: &(dyn BridgePolicy + Send + Sync),
) -> Result<MessagesNativeCallResult, MessagesNativeCallError> {
    let request = &prepared.input.request;
    let route_to_responses = matches!(prepared.kwargs.get(COMPACTION_KEY), None | Some(Json::Null))
        && should_route_to_responses_api(
            &prepared.input.settings,
            Some(&prepared.resolved.provider),
            Some(&request.model),
            Some(&prepared.resolved.model),
            policy,
        )?;
    let call = Box::new(forward_call(prepared, &request.model));
    Ok(if route_to_responses {
        MessagesNativeCallResult::Responses(call)
    } else {
        MessagesNativeCallResult::Chat(call)
    })
}

// base_llm_http_handler.anthropic_messages_handler: the resolved model, the stripped messages, the formed params
async fn execute_native<C, Port>(
    prepared: &Prepared<'_>,
    target: NativeMessagesTarget<C>,
    catalogs: &CatalogSources<'_>,
    port: &Port,
) -> Result<MessagesNativeCallResult, MessagesNativeCallError>
where
    C: Send,
    Port: NativeMessagesPort<C>,
{
    let request = &prepared.input.request;
    let call = NativeMessagesCall {
        target,
        model: prepared.resolved.model.clone(),
        messages: strip_provider_specific_fields(&prepared.messages),
        optional_request_params: native_params(prepared, catalogs)?,
        api_base: request.api_base.clone(),
        provider_api_base: prepared.resolved.api_base.clone(),
        api_key: request.api_key.clone(),
        client: request.client.clone(),
        custom_llm_provider: prepared.resolved.provider.clone(),
        stream: prepared.stream,
        is_async: prepared.flags.is_async,
        kwargs: prepared.kwargs.clone(),
    };
    let result = port
        .execute(call)
        .await
        .map_err(|failure| MessagesNativeCallError::Native(Box::new(failure)))?;
    Ok(MessagesNativeCallResult::Native(Box::new(result)))
}
