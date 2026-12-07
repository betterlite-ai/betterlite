use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::faults::list_outcomes::{
    AggregateToolListing, SERVER_OUTCOMES_META_KEY, ServerOutcome, outcome_wire_value,
};
use betterlite_mcp::wire_compat::result_conversion::GatewayTool;
use betterlite_prompts::arguments::json::{Json, Object};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::GatewayOperations;
use crate::mcp::catalog_guard::types::MCPTool;
use crate::mcp::ops_gateway::backend::{GatewayBackend, ListingCall};
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::{GatewayError, INVALID_REQUEST, http_detail_message};
use crate::mcp::ops_gateway::results::{GatewayResult, ListToolsResult};
use crate::mcp::tool_search::virtual_tools::{
    MCP_PROXY_TOOL_DEFINITIONS, VIRTUAL_TOOL_DEFINITIONS, VirtualToolDefinition,
};

impl<Backend: GatewayBackend> GatewayOperations<Backend> {
    // _execute_handle_list_tools with its logging on, the tools/list operation
    pub(super) async fn list_tools_operation(
        &self,
        context: &OperationContext,
    ) -> Result<GatewayResult, GatewayError> {
        let listing = self.list_tools_result(context, true).await?;
        Ok(GatewayResult::ListTools(listing))
    }

    // _execute_handle_list_tools: an HTTP exception becomes an MCP protocol error, any other failure an empty listing
    pub(super) async fn list_tools_result(
        &self,
        context: &OperationContext,
        log_to_spendlogs: bool,
    ) -> Result<ListToolsResult, GatewayError> {
        match self.list_tools_body(context, log_to_spendlogs).await {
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

    async fn list_tools_body(
        &self,
        context: &OperationContext,
        log_to_spendlogs: bool,
    ) -> Result<ListToolsResult, GatewayError> {
        if context.mcp_proxy_mode {
            return defined_tools(&MCP_PROXY_TOOL_DEFINITIONS);
        }
        if tool_search_enabled(context.user_api_key_auth.as_ref()) {
            return defined_tools(&VIRTUAL_TOOL_DEFINITIONS);
        }
        let listing = self
            .backend
            .list_tools(ListingCall::from_context(context), log_to_spendlogs)
            .await?;
        listing_result(&listing)
    }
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

// LiteLLM reads mcp_tool_search_enabled off the key's object permission; an absent value disables it
fn tool_search_enabled(auth: Option<&UserAPIKeyAuth>) -> bool {
    let Some(auth) = auth else {
        return false;
    };
    match McpAuth::from_auth(auth) {
        Ok(record) => record
            .object_permission
            .and_then(|permission| permission.mcp_tool_search_enabled)
            .unwrap_or(false),
        Err(_error) => false,
    }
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
