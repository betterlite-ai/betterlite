use std::collections::BTreeMap;

use betterlite_core::api::mcp_client_resources::types::{
    GetPromptResult, PromptMessage, ReadResourceResult,
};
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock, ToolCallResult};
use betterlite_mcp::wire_compat::capabilities::discovery::DiscoverResult;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server_mcp::mcp::ops_gateway::context::OperationContext;
use betterlite_server_mcp::mcp::ops_gateway::dispatch::GatewayOperations;
use betterlite_server_mcp::mcp::ops_gateway::error::GatewayError;
use betterlite_server_mcp::mcp::ops_gateway::operation::GatewayOperation;
use betterlite_server_mcp::mcp::ops_gateway::results::{GatewayResult, ListToolsResult};
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};

use super::replay::Replay;

pub(super) type Projection = fn(GatewayResult) -> Option<Value>;

pub(super) fn context_answer(context: &OperationContext) -> Value {
    let raw_headers: Option<BTreeMap<String, String>> = if context.raw_headers.is_empty() {
        None
    } else {
        Some(
            context
                .raw_headers
                .iter()
                .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
                .collect(),
        )
    };
    json!({
        "operation": "prepare_context",
        "context": {
            "mcp_servers": context.mcp_servers.clone(),
            "client_ip": context.client_ip.clone(),
            "mcp_proxy_mode": context.mcp_proxy_mode,
            "wire_compat": match context.wire_compat {
                WireCompat::Legacy => "legacy",
                WireCompat::Modern => "modern",
            },
            "protocol_version": context.protocol_version.clone(),
            "raw_headers": raw_headers,
        },
    })
}

pub(super) async fn run(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
    operation: GatewayOperation,
    name: &str,
    project: Projection,
) -> HelperResult {
    match operations.execute(operation, context).await {
        Ok(result) => project(result)
            .ok_or_else(|| "unexpected gateway result".to_owned())
            .or_value_error(),
        Err(error) => rejection(&error, name),
    }
}

pub(super) fn project_discover(result: GatewayResult) -> Option<Value> {
    let GatewayResult::Discover(discovery) = result else {
        return None;
    };
    Some(discover_answer(&discovery))
}

pub(super) fn project_tools(result: GatewayResult) -> Option<Value> {
    let GatewayResult::ListTools(listing) = result else {
        return None;
    };
    Some(tools_answer(&listing))
}

pub(super) fn project_prompts(result: GatewayResult) -> Option<Value> {
    let GatewayResult::ListPrompts(listing) = result else {
        return None;
    };
    let names = sorted_names(listing.prompts.iter().map(|prompt| prompt.name.clone()));
    Some(json!({"operation": "list_prompts", "names": names}))
}

pub(super) fn project_listing(result: GatewayResult) -> Option<Value> {
    let (operation, names): (&str, Vec<String>) = match result {
        GatewayResult::ListResources(listing) => (
            "list_resources",
            sorted_names(
                listing
                    .resources
                    .iter()
                    .map(|resource| resource.name.clone()),
            ),
        ),
        GatewayResult::ListResourceTemplates(listing) => (
            "list_resource_templates",
            sorted_names(
                listing
                    .resource_templates
                    .iter()
                    .map(|template| template.name.clone()),
            ),
        ),
        GatewayResult::Discover(_)
        | GatewayResult::ListTools(_)
        | GatewayResult::ListPrompts(_)
        | GatewayResult::GetPrompt(_)
        | GatewayResult::ReadResource(_)
        | GatewayResult::ToolCall(_) => return None,
    };
    Some(json!({"operation": operation, "names": names}))
}

pub(super) fn project_prompt(result: GatewayResult) -> Option<Value> {
    let GatewayResult::GetPrompt(prompt) = result else {
        return None;
    };
    Some(prompt_answer(&prompt))
}

pub(super) fn project_resource(result: GatewayResult) -> Option<Value> {
    let GatewayResult::ReadResource(resource) = result else {
        return None;
    };
    Some(resource_answer(&resource))
}

pub(super) fn project_tool_call(result: GatewayResult) -> Option<Value> {
    let GatewayResult::ToolCall(call) = result else {
        return None;
    };
    Some(tool_call_answer(&call))
}

fn discover_answer(discovery: &DiscoverResult) -> Value {
    json!({
        "operation": "discover",
        "supported_versions": discovery.supported_versions,
        "tools": discovery.capabilities.tools.is_some(),
        "prompts": discovery.capabilities.prompts.is_some(),
        "resources": discovery.capabilities.resources.is_some(),
        "result_type": discovery.result_type,
        "cache_scope": discovery.cache_scope,
        "ttl_ms": discovery.ttl_ms,
        "instructions": discovery.instructions,
    })
}

fn tools_answer(listing: &ListToolsResult) -> Value {
    let mut names: Vec<String> = listing.tools.iter().map(|tool| tool.name.clone()).collect();
    names.sort();
    json!({"operation": "list_tools", "tools": names, "meta": listing.meta})
}

fn sorted_names<I>(names: I) -> Vec<String>
where
    I: Iterator<Item = String>,
{
    let mut sorted: Vec<String> = names.collect();
    sorted.sort();
    sorted
}

fn prompt_answer(prompt: &GetPromptResult) -> Value {
    json!({
        "operation": "get_prompt",
        "description": prompt.description,
        "messages": messages_answer(&prompt.messages),
    })
}

fn messages_answer(messages: &[PromptMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            json!({
                "role": message.role,
                "text": message.content.get("text").and_then(Value::as_str),
            })
        })
        .collect()
}

fn resource_answer(resource: &ReadResourceResult) -> Value {
    json!({
        "operation": "read_resource",
        "text": resource.contents.first().and_then(|content| content.text.clone()),
    })
}

fn tool_call_answer(result: &ToolCallResult) -> Value {
    match result {
        ToolCallResult::Complete(complete) => {
            json!({
                "operation": "call_tool",
                "text": first_text(complete),
                "is_error": complete.is_error,
            })
        }
        ToolCallResult::InputRequired(..) => json!({
            "operation": "call_tool",
            "text": null,
            "is_error": false,
        }),
    }
}

fn first_text(result: &CallToolResult) -> Option<String> {
    result.content.iter().find_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::Image(_)
        | ContentBlock::Audio(_)
        | ContentBlock::ResourceLink(_)
        | ContentBlock::Resource(_) => None,
    })
}

fn rejection(error: &GatewayError, operation: &str) -> HelperResult {
    match error {
        GatewayError::Http { status, detail } => Ok(json!({
            "operation": operation,
            "status": status,
            "detail": detail.clone(),
        })),
        GatewayError::Mcp { .. }
        | GatewayError::Execution(_)
        | GatewayError::UpstreamAuth(_)
        | GatewayError::Guardrail(_)
        | GatewayError::Other { .. } => Err(error.to_string()).or_value_error(),
    }
}
