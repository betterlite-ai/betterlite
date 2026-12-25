use betterlite_models::controls::json_value::JsonValue;

use crate::api::responses_create::bridge::Created;
use crate::api::responses_file_search_loop::ports::{ResponsesFollowUp, VectorStoreSearches};
use crate::api::responses_json::value_from_prompt;
use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_execute::records::CallContext;
use crate::api::responses_mcp_followup::records::MetadataAuth;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::McpToolCall;
use crate::api::responses_parameters::mcp_headers::extract_mcp_headers;

use super::GatewayCreate;
use super::RefetchTools;
use super::ResponsesMcpDispatch as Service;
use super::error::DispatchError;
use super::records::{DispatchDiagnostic, ResponsesMcpDispatchInput};

pub(super) trait ExecuteOps<CreateFailure, FollowFailure, RefetchFailure> {
    async fn execute(
        &self,
        input: &ResponsesMcpDispatchInput,
        tool_calls: &[McpToolCall],
    ) -> Result<Vec<McpToolResult>, DispatchError<CreateFailure, FollowFailure, RefetchFailure>>;
}

impl<Create, FollowUp, Searches, Refetch> ExecuteOps<Create::Error, FollowUp::Error, Refetch::Error>
    for Service<'_, Create, FollowUp, Searches, Refetch>
where
    Create: GatewayCreate,
    FollowUp: ResponsesFollowUp,
    Searches: VectorStoreSearches,
    Refetch: RefetchTools,
{
    // _execute_tool_calls with the auth re-read for this round (main.py:324-L345)
    async fn execute(
        &self,
        input: &ResponsesMcpDispatchInput,
        tool_calls: &[McpToolCall],
    ) -> Result<Vec<McpToolResult>, DispatchError<Create::Error, FollowUp::Error, Refetch::Error>>
    {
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
        let context = call_context(input).ok_or(DispatchError::MetadataNotMapping)?;
        let execute = ResponsesMcpExecuteInput {
            tool_server_map: &input.discovery.tool_server_map,
            tool_calls,
            headers: &headers,
            context: &context,
        };
        Ok(self.executor.execute_tools(&execute).await?)
    }
}

// the call facts a tool round and the stream loop read; None when litellm_metadata is not a mapping (main.py:1185-L1186)
pub(super) fn call_context(input: &ResponsesMcpDispatchInput) -> Option<CallContext> {
    let auth = match &input.auth.metadata {
        MetadataAuth::Absent => None,
        MetadataAuth::Mapping(found) => found.as_deref().cloned(),
        MetadataAuth::NotMapping => return None,
    };
    Some(CallContext {
        auth,
        principal: input.execution.principal.clone(),
        call_id: input.discovery.context.litellm_call_id.clone(),
        trace_id: input.discovery.context.litellm_trace_id.clone(),
        tags: input.execution.tags.clone(),
        guardrail_context: input.execution.guardrail_context.clone(),
        proxy_logging: input.execution.proxy_logging,
        key_header_name: input.execution.key_header_name.clone(),
        upstream_header_names: input.execution.upstream_header_names.clone(),
    })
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
