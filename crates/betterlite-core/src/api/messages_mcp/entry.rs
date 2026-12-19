use std::error::Error as StdError;

use betterlite_models::decisions::Json;
use serde_json::Number;

use crate::api::messages_native_call::metadata::AnthropicMetadata;
use crate::api::messages_native_call::records::{McpExpansionCall, SKIP_MCP_KEY};
use crate::api::messages_native_execute::entry::MessagesEntryRequest;

use super::error::MessagesMcpError;

const CONTAINER_KEY: &str = "container";

// anthropic_messages_with_mcp's base_call_args and its one-shot call arguments, minus the stream flag
pub(super) fn entry_request<Failure>(
    expansion: &McpExpansionCall,
    messages: Vec<Json>,
    tools: Option<Vec<Json>>,
    stream: bool,
) -> Result<MessagesEntryRequest, MessagesMcpError<Failure>>
where
    Failure: StdError + Send + Sync + 'static,
{
    let call = &expansion.call;
    let mut kwargs = call.kwargs.clone();
    kwargs.insert(SKIP_MCP_KEY.to_owned(), Json::Bool(true));
    if let Some(container) = &expansion.container {
        kwargs.insert(CONTAINER_KEY.to_owned(), container.clone());
    }
    let stop_sequences = call.stop_sequences.as_ref().map(|values| {
        Json::List(
            values
                .iter()
                .map(|value| Json::Text(value.clone()))
                .collect(),
        )
    });
    Ok(MessagesEntryRequest {
        max_tokens: call.max_tokens,
        messages,
        model: call.model.clone(),
        metadata: call.metadata.as_ref().map(AnthropicMetadata::to_json),
        stop_sequences,
        stream: Some(stream),
        system: call.system.clone(),
        temperature: number(call.temperature, "temperature")?,
        thinking: call.thinking.clone(),
        tool_choice: call.tool_choice.clone(),
        tools,
        top_k: call.top_k.map(|value| Json::Number(Number::from(value))),
        top_p: number(call.top_p, "top_p")?,
        api_key: call.api_key.clone(),
        api_base: call.api_base.clone(),
        client: call.client.clone(),
        custom_llm_provider: Some(call.custom_llm_provider.clone()),
        kwargs,
    })
}

fn number<Failure>(
    value: Option<f64>,
    field: &'static str,
) -> Result<Option<Json>, MessagesMcpError<Failure>>
where
    Failure: StdError + Send + Sync + 'static,
{
    let Some(raw) = value else {
        return Ok(None);
    };
    let encoded = Number::from_f64(raw).ok_or(MessagesMcpError::Unrepresentable { field })?;
    Ok(Some(Json::Number(encoded)))
}
