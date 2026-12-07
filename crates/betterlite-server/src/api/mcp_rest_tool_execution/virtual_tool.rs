use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::request_headers::client_headers::oauth2_headers;
use chrono::Utc;

use crate::api::mcp_rest_tools::facts::RequestFacts;
use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::tool_search::{
    AGENT_SEARCH_TOOL_NAME, MCP_TOOL_CALL_TOOL_NAME, MCP_TOOL_SEARCH_TOOL_NAME,
    SKILL_SEARCH_TOOL_NAME,
};
use crate::pre_call_step::PreCallOutput;

use super::ToolCallState;
use super::failure::ToolCallFailure;
use super::fields;
use super::flow::{CallBody, PreCallOptions, run_pre_call};
use super::logging::{finish_call, logged};
use super::ports::{ToolCallDeps, ToolCallLogs, VirtualSearchCall, VirtualToolCallRequest};

pub(super) fn is_virtual_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        AGENT_SEARCH_TOOL_NAME
            | SKILL_SEARCH_TOOL_NAME
            | MCP_TOOL_SEARCH_TOOL_NAME
            | MCP_TOOL_CALL_TOOL_NAME
    )
}

// LiteLLM's _handle_virtual_mcp_tool: the gate covers every virtual tool, and only mcp_tool_call runs the pre-call
pub(super) async fn handle_virtual_mcp_tool<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    call: CallBody<'_>,
) -> Result<ToolListReply, ToolCallFailure>
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let record = McpAuth::from_auth(auth).map_err(|error| ToolCallFailure::Internal {
        error_type: "AuthDecodeError".to_owned(),
        message: error.to_string(),
    })?;
    let enabled = record
        .object_permission
        .and_then(|permission| permission.mcp_tool_search_enabled)
        .unwrap_or(false);
    if !enabled {
        return Err(ToolCallFailure::forbidden(call.tool_name));
    }
    match call.tool_name {
        MCP_TOOL_CALL_TOOL_NAME => tool_call(state, auth, facts, call).await,
        AGENT_SEARCH_TOOL_NAME | SKILL_SEARCH_TOOL_NAME | MCP_TOOL_SEARCH_TOOL_NAME => {
            virtual_search(state, auth, facts, call.tool_name, &call.arguments).await
        }
        _ => Err(ToolCallFailure::Internal {
            error_type: "UnknownVirtualTool".to_owned(),
            message: format!("{} is not a virtual MCP tool", call.tool_name),
        }),
    }
}

async fn virtual_search<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    tool_name: &str,
    arguments: &ToolArguments,
) -> Result<ToolListReply, ToolCallFailure>
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let query = fields::optional_text(arguments, "query")?.unwrap_or("");
    let oauth = oauth2_headers(&facts.raw);
    let result = state
        .ports
        .virtual_search(VirtualSearchCall {
            tool_name,
            query,
            top_k: arguments.get("top_k"),
            auth,
            client_ip: facts.client_ip.as_deref(),
            mcp: &facts.mcp,
            oauth2_headers: &oauth,
        })
        .await?;
    Ok(ToolListReply::json(200, &result))
}

async fn tool_call<P, L>(
    state: &ToolCallState<P, L>,
    auth: &UserAPIKeyAuth,
    facts: &RequestFacts,
    call: CallBody<'_>,
) -> Result<ToolListReply, ToolCallFailure>
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let started = Utc::now().fixed_offset();
    let parts = call.parts;
    let body = call.body;
    let arguments = call.arguments;
    let original_data = fields::request_data(&body)?;
    let output = run_pre_call(state, auth, parts, body, PreCallOptions(false, started)).await?;
    let PreCallOutput { data, logging } = output;
    let request_data = fields::request_data(&data)?;
    let log = state.logs.call_log(logging, &request_data);
    let tool_started = Utc::now().fixed_offset();
    let guardrail_context = state.ports.resolve_guardrail_context(&data);
    let inner_name = fields::optional_text(&arguments, "tool_name")?.unwrap_or("");
    let inner_arguments = fields::nested_arguments(&arguments)?;
    let oauth = oauth2_headers(&facts.raw);
    let result = logged(
        log.as_ref(),
        state
            .ports
            .virtual_tool_call(VirtualToolCallRequest {
                tool_name: inner_name,
                arguments: &inner_arguments,
                auth,
                client_ip: facts.client_ip.as_deref(),
                mcp: &facts.mcp,
                oauth2_headers: &oauth,
                guardrail_context: &guardrail_context,
                log: log.as_ref(),
                request_data: &request_data,
            })
            .await,
        started,
        Some(auth),
        &request_data,
    )
    .await?;
    finish_call(log.as_ref(), result, tool_started, auth, &original_data).await
}
