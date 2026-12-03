use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde::Serialize;

use crate::mcp::hook_payloads::to_llm::{
    AuthGuardrails, McpGuardrailRequest, ToolCallMessage, mcp_to_llm_request,
};
use crate::mcp::hook_payloads::{McpHookKwargs, McpToolCall, ToolArguments};
use crate::mcp::tool_precheck::error::PreCheckError;
use crate::mcp::tool_precheck::records::RequestLogger;

const LOGGING_OBJECT: &str = "litellm_logging_obj";

// the synthetic LLM request LiteLLM's _convert_mcp_to_llm_format builds; the description and schema keys exist only when set
#[derive(Serialize)]
struct LlmData<'request> {
    messages: &'request [ToolCallMessage],
    model: &'request str,
    user_api_key_user_id: Option<&'request str>,
    user_api_key_team_id: Option<&'request str>,
    user_api_key_end_user_id: Option<&'request str>,
    user_api_key_hash: Option<&'request str>,
    user_api_key_request_route: Option<&'request str>,
    mcp_tool_name: &'request str,
    mcp_arguments: &'request ToolArguments,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_tool_description: Option<&'request str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mcp_input_schema: Option<&'request IndexMap<String, Json>>,
    mcp_server_name: Option<&'request str>,
    incoming_bearer_token: Option<&'request str>,
    metadata: &'request IndexMap<String, Json>,
}

pub fn synthetic_data(
    kwargs: &McpHookKwargs,
    guardrails: &AuthGuardrails<'_>,
    logging: Option<&dyn RequestLogger>,
) -> Result<JsonMap, PreCheckError> {
    let call = McpToolCall {
        tool_name: kwargs.name.as_str(),
        arguments: &kwargs.arguments,
    };
    let request = mcp_to_llm_request(call, kwargs, guardrails)?;
    let mut data = request_map(&request)?;
    let logging_object = match logging {
        Some(logger) => logger.data()?,
        None => JsonValue::Null,
    };
    data.insert(LOGGING_OBJECT.to_owned(), logging_object);
    Ok(data)
}

fn request_map(request: &McpGuardrailRequest) -> Result<JsonMap, PreCheckError> {
    let view = LlmData {
        messages: request.messages.as_slice(),
        model: request.model.as_str(),
        user_api_key_user_id: request.user_api_key_user_id.as_deref(),
        user_api_key_team_id: request.user_api_key_team_id.as_deref(),
        user_api_key_end_user_id: request.user_api_key_end_user_id.as_deref(),
        user_api_key_hash: request.user_api_key_hash.as_deref(),
        user_api_key_request_route: request.user_api_key_request_route.as_deref(),
        mcp_tool_name: request.mcp_tool_name.as_str(),
        mcp_arguments: &request.mcp_arguments,
        mcp_tool_description: request.mcp_tool_description.as_deref(),
        mcp_input_schema: request.mcp_input_schema.as_ref(),
        mcp_server_name: request.mcp_server_name.as_deref(),
        incoming_bearer_token: request
            .incoming_bearer_token
            .as_ref()
            .map(|token| token.expose_secret().as_str()),
        metadata: &request.metadata,
    };
    let value = serde_json::to_value(view).map_err(PreCheckError::Data)?;
    serde_json::from_value(value).map_err(PreCheckError::Data)
}
