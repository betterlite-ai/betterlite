use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_prompts::arguments::json::Object;
use rmcp::model::{
    CallToolResponse, DiscoverResult, ErrorCode, ErrorData, GetPromptResponse, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, ReadResourceResponse,
};

use super::super::{INVALID_RESULT_MESSAGE, convert};
use crate::mcp::ops_gateway::error::{GatewayError, http_detail_message};
use crate::mcp::ops_gateway::results::GatewayResult;

// GatewayVersionPolicy works in i64, since Python's error codes are unbounded ints; rmcp's are i32
pub(super) fn error_code(code: i64) -> ErrorCode {
    match i32::try_from(code) {
        Ok(narrowed) => ErrorCode(narrowed),
        Err(_range) => ErrorCode(0),
    }
}

// handler_exception_to_error_data plus the dispatcher's code=0 catch-all for everything but an MCP error
pub(super) fn gateway_error(error: &GatewayError) -> ErrorData {
    match error {
        GatewayError::Mcp { code, message } => {
            ErrorData::new(error_code(*code), message.clone(), None)
        }
        GatewayError::Http { status, detail } => ErrorData::new(
            ErrorCode(0),
            format!("{status}: {}", http_detail_message(detail)),
            None,
        ),
        GatewayError::Execution(_)
        | GatewayError::UpstreamAuth(_)
        | GatewayError::Guardrail(_)
        | GatewayError::Other { .. } => ErrorData::new(ErrorCode(0), error.to_string(), None),
    }
}

// the port's failure becomes the handler's error data wherever a handler propagates it
impl From<GatewayError> for ErrorData {
    fn from(error: GatewayError) -> Self {
        gateway_error(&error)
    }
}

// Tool requires inputSchema, where the SDK's Tool defaults it to an empty dict
pub(super) fn list_tools(result: GatewayResult) -> Result<ListToolsResult, ErrorData> {
    let GatewayResult::ListTools(mut wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    for tool in &mut wire.tools {
        if tool.input_schema.is_none() {
            tool.input_schema = Some(Object::new());
        }
    }
    convert(&wire)
}

pub(super) fn tool_call(result: GatewayResult) -> Result<CallToolResponse, ErrorData> {
    let GatewayResult::ToolCall(wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    tool_call_response(&wire)
}

fn tool_call_response(wire: &ToolCallResult) -> Result<CallToolResponse, ErrorData> {
    match wire {
        ToolCallResult::Complete(complete) => convert(complete).map(CallToolResponse::Complete),
        ToolCallResult::InputRequired(required) => {
            convert(required).map(CallToolResponse::InputRequired)
        }
    }
}

pub(super) fn list_prompts(result: GatewayResult) -> Result<ListPromptsResult, ErrorData> {
    let GatewayResult::ListPrompts(wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    convert(&wire)
}

pub(super) fn get_prompt(result: GatewayResult) -> Result<GetPromptResponse, ErrorData> {
    let GatewayResult::GetPrompt(wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    convert(&wire).map(GetPromptResponse::Complete)
}

pub(super) fn list_resources(result: GatewayResult) -> Result<ListResourcesResult, ErrorData> {
    let GatewayResult::ListResources(wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    convert(&wire)
}

pub(super) fn list_resource_templates(
    result: GatewayResult,
) -> Result<ListResourceTemplatesResult, ErrorData> {
    let GatewayResult::ListResourceTemplates(wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    convert(&wire)
}

pub(super) fn read_resource(result: GatewayResult) -> Result<ReadResourceResponse, ErrorData> {
    let GatewayResult::ReadResource(wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    convert(&wire).map(ReadResourceResponse::Complete)
}

pub(super) fn discover_result(result: GatewayResult) -> Result<DiscoverResult, ErrorData> {
    let GatewayResult::Discover(wire) = result else {
        return Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None));
    };
    convert(&wire)
}
