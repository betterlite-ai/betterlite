use betterlite_mcp::faults::list_outcomes::{
    AggregateToolListing, SERVER_OUTCOMES_META_KEY, ServerOutcome, outcome_wire_value,
};
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_prompts::arguments::json::{Json, Object};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::GatewayOperations;
use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::ops_execution::virtual_dispatch::tool_search_enabled;
use crate::mcp::ops_gateway::backend::{GatewayBackend, ListingCall, context_headers};
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::{GatewayError, INVALID_REQUEST, http_detail_message};
use crate::mcp::ops_gateway::results::ListToolsResult;
use crate::mcp::tool_search::virtual_tools::{
    MCP_PROXY_TOOL_DEFINITIONS, VIRTUAL_TOOL_DEFINITIONS, VirtualToolDefinition,
};

// _execute_handle_list_tools: an HTTP exception becomes an MCP protocol error, any other failure an empty listing
pub(super) async fn list_tools_result<Backend>(
    operations: &GatewayOperations<Backend>,
    context: &OperationContext,
    log_to_spendlogs: bool,
) -> Result<ListToolsResult, GatewayError>
where
    Backend: GatewayBackend,
{
    match list_tools_body(operations, context, log_to_spendlogs).await {
        Ok(listing) => Ok(listing),
        Err(GatewayError::Http { detail, .. }) => Err(GatewayError::Mcp {
            code: INVALID_REQUEST,
            message: http_detail_message(&detail),
        }),
        Err(_error) => Ok(ListToolsResult {
            tools: Vec::new(),
            next_cursor: None,
            meta: None,
        }),
    }
}

async fn list_tools_body<Backend>(
    operations: &GatewayOperations<Backend>,
    context: &OperationContext,
    log_to_spendlogs: bool,
) -> Result<ListToolsResult, GatewayError>
where
    Backend: GatewayBackend,
{
    if context.mcp_proxy_mode {
        return defined_tools(&MCP_PROXY_TOOL_DEFINITIONS);
    }
    if tool_search_enabled(context.user_api_key_auth.as_ref()) {
        return defined_tools(&VIRTUAL_TOOL_DEFINITIONS);
    }
    let listing = operations
        .backend
        .list_tools(
            ListingCall {
                headers: context_headers(context),
                names: context.mcp_servers.as_deref(),
                client_ip: context.client_ip.as_deref(),
                proxy_mode: context.mcp_proxy_mode,
            },
            log_to_spendlogs,
        )
        .await?;
    listing_result(&listing)
}

fn defined_tools(definitions: &[VirtualToolDefinition]) -> Result<ListToolsResult, GatewayError> {
    let tools = definitions
        .iter()
        .map(convert::<VirtualToolDefinition, GatewayTool>)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ListToolsResult {
        tools,
        next_cursor: None,
        meta: None,
    })
}

fn listing_result(
    listing: &AggregateToolListing<MCPTool>,
) -> Result<ListToolsResult, GatewayError> {
    let tools = listing
        .tools
        .iter()
        .map(convert::<MCPTool, GatewayTool>)
        .collect::<Result<Vec<_>, _>>()?;
    let meta = outcomes_meta(&listing.outcomes)?;
    Ok(ListToolsResult {
        tools,
        next_cursor: None,
        meta,
    })
}

// SERVER_OUTCOMES_META_KEY is present only when a server reported an outcome, as in LiteLLM
fn outcomes_meta(outcomes: &[(String, ServerOutcome)]) -> Result<Option<Object>, GatewayError> {
    if outcomes.is_empty() {
        return Ok(None);
    }
    let mut entries = Object::new();
    for (key, outcome) in outcomes {
        entries.insert(key.clone(), convert(&outcome_wire_value(outcome))?);
    }
    let mut meta = Object::new();
    meta.insert(SERVER_OUTCOMES_META_KEY.to_owned(), Json::Object(entries));
    Ok(Some(meta))
}

fn convert<Value, Decoded>(value: &Value) -> Result<Decoded, GatewayError>
where
    Value: Serialize + ?Sized,
    Decoded: DeserializeOwned,
{
    let encoded = serde_json::to_value(value).map_err(|error| GatewayError::Other {
        error_type: "SerializationError".to_owned(),
        message: error.to_string(),
    })?;
    serde_json::from_value(encoded).map_err(|error| GatewayError::Other {
        error_type: "SerializationError".to_owned(),
        message: error.to_string(),
    })
}
