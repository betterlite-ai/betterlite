use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;

use crate::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use crate::api::responses_create::bridge::Created;
use crate::api::responses_file_search_loop::ports::{ResponsesFollowUp, VectorStoreSearches};
use crate::api::responses_json::value_from_prompt;
use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_mcp_followup::records::MetadataAuth;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_loop::records::ToolExecutor;
use crate::api::responses_mcp_tool_selection::McpToolCall;
use crate::api::responses_parameters::mcp_headers::extract_mcp_headers;

use super::GatewayCreate;
use super::ResponsesMcpDispatch as Service;
use super::error::DispatchError;
use super::records::{DispatchDiagnostic, ResponsesMcpDispatchInput};

pub(super) trait ExecuteOps<CreateFailure, FollowFailure> {
    async fn execute(
        &self,
        input: &ResponsesMcpDispatchInput,
        tool_calls: &[McpToolCall],
    ) -> Result<Vec<McpToolResult>, DispatchError<CreateFailure, FollowFailure>>;
}

impl<Create, Executor, FollowUp, Searches> ExecuteOps<Create::Error, FollowUp::Error>
    for Service<'_, Create, Executor, FollowUp, Searches>
where
    Create: GatewayCreate,
    Executor: ToolExecutor,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
{
    // _execute_tool_calls with the auth re-read for this round (main.py:324-L345)
    async fn execute(
        &self,
        input: &ResponsesMcpDispatchInput,
        tool_calls: &[McpToolCall],
    ) -> Result<Vec<McpToolResult>, DispatchError<Create::Error, FollowUp::Error>> {
        let auth = match &input.auth.metadata {
            MetadataAuth::Absent => None,
            MetadataAuth::Mapping(found) => found.as_deref().cloned(),
            MetadataAuth::NotMapping => return Err(DispatchError::MetadataNotMapping),
        };
        let tools: Vec<JsonValue> = input
            .tools
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|tool| value_from_prompt(&tool.0))
            .collect();
        let headers = extract_mcp_headers(
            input.kwargs.get("secret_fields"),
            Some(tools.as_slice()),
            &self.settings.client_side_auth_header_name,
        )?;
        let context = CallContext {
            auth,
            principal: input.execution.principal.clone(),
            call_id: input.discovery.context.litellm_call_id.clone(),
            trace_id: input.discovery.context.litellm_trace_id.clone(),
            tags: input.execution.tags.clone(),
            guardrail_context: input.execution.guardrail_context.clone(),
            proxy_logging: input.execution.proxy_logging,
            key_header_name: input.execution.key_header_name.clone(),
            upstream_header_names: input.execution.upstream_header_names.clone(),
        };
        let execute = ResponsesMcpExecuteInput {
            tool_server_map: &input.discovery.tool_server_map,
            tool_calls,
            headers: &headers,
            context: &context,
        };
        Ok(self.executor.execute_tools(&execute).await?)
    }
}

// verbose_logger.debug("Initial response %s", response) (main.py:317): the id stands in for Python's repr
pub(super) fn initial_diagnostic(created: &Created<()>) -> DispatchDiagnostic {
    match created {
        Created::Responses(stamped) => DispatchDiagnostic {
            level: String::from("debug"),
            message: format!("Initial response {}", stamped.response.id),
        },
        Created::Raw(_) | Created::Live(_) | Created::Synthetic(_) | Created::Chat(_) => {
            DispatchDiagnostic {
                level: String::from("debug"),
                message: String::from("Initial response"),
            }
        }
    }
}

// the follow-up lists the gateway tools once more for its output items (main.py:390-L401)
pub(super) fn refetched_tools(
    input: &ResponsesMcpDispatchInput,
) -> Result<Vec<Json>, ResponseRewriteError> {
    let mut values: Vec<Json> = Vec::with_capacity(input.refetched_tools.len());
    for tool in &input.refetched_tools {
        values.push(transcode(tool)?);
    }
    Ok(values)
}
