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
        GatewayError::UpstreamAuth { .. }
        | GatewayError::Guardrail(_)
        | GatewayError::Other { .. } => ErrorData::new(ErrorCode(0), error.to_string(), None),
    }
}

// Tool requires inputSchema, where the SDK's Tool defaults it to an empty dict
pub(super) fn list_tools(result: GatewayResult) -> Result<ListToolsResult, ErrorData> {
    match result {
        GatewayResult::ListTools(mut wire) => {
            for tool in &mut wire.tools {
                if tool.input_schema.is_none() {
                    tool.input_schema = Some(Object::new());
                }
            }
            convert(&wire)
        }
        GatewayResult::Discover(_)
        | GatewayResult::ToolCall(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ListResourceTemplates(_)
        | GatewayResult::ReadResource(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
}

pub(super) fn tool_call(result: GatewayResult) -> Result<CallToolResponse, ErrorData> {
    match result {
        GatewayResult::ToolCall(wire) => tool_call_response(&wire),
        GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ListResourceTemplates(_)
        | GatewayResult::ReadResource(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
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
    match result {
        GatewayResult::ListPrompts(wire) => convert(&wire),
        GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ToolCall(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ListResourceTemplates(_)
        | GatewayResult::ReadResource(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
}

pub(super) fn get_prompt(result: GatewayResult) -> Result<GetPromptResponse, ErrorData> {
    match result {
        GatewayResult::GetPrompt(wire) => convert(&wire).map(GetPromptResponse::Complete),
        GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ToolCall(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ListResourceTemplates(_)
        | GatewayResult::ReadResource(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
}

pub(super) fn list_resources(result: GatewayResult) -> Result<ListResourcesResult, ErrorData> {
    match result {
        GatewayResult::ListResources(wire) => convert(&wire),
        GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ToolCall(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResourceTemplates(_)
        | GatewayResult::ReadResource(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
}

pub(super) fn list_resource_templates(
    result: GatewayResult,
) -> Result<ListResourceTemplatesResult, ErrorData> {
    match result {
        GatewayResult::ListResourceTemplates(wire) => convert(&wire),
        GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ToolCall(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ReadResource(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
}

pub(super) fn read_resource(result: GatewayResult) -> Result<ReadResourceResponse, ErrorData> {
    match result {
        GatewayResult::ReadResource(wire) => convert(&wire).map(ReadResourceResponse::Complete),
        GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ToolCall(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ListResourceTemplates(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
}

pub(super) fn discover_result(result: GatewayResult) -> Result<DiscoverResult, ErrorData> {
    match result {
        GatewayResult::Discover(wire) => convert(&wire),
        GatewayResult::ListTools(_)
        | GatewayResult::ToolCall(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ListResources(_)
        | GatewayResult::ListResourceTemplates(_)
        | GatewayResult::ReadResource(_) => {
            Err(ErrorData::internal_error(INVALID_RESULT_MESSAGE, None))
        }
    }
}
