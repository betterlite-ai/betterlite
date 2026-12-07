use std::collections::BTreeMap;

use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock, ToolCallResult};
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_server::mcp::hook_payloads::ToolArguments;
use betterlite_server::mcp::ops_gateway::context::OperationContext;
use betterlite_server::mcp::ops_gateway::dispatch::GatewayOperations;
use betterlite_server::mcp::ops_gateway::error::GatewayError;
use betterlite_server::mcp::ops_gateway::operation::{CallToolParams, GatewayOperation};
use betterlite_server::mcp::ops_gateway::results::GatewayResult;
use secrecy::ExposeSecret as _;
use serde_json::{Value, json};
use url::Url;

use super::replay::{Input, Replay};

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

pub(super) async fn discover_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
) -> HelperResult {
    match operations
        .execute(GatewayOperation::Discover, context)
        .await
    {
        Ok(GatewayResult::Discover(result)) => Ok(json!({
            "operation": "discover",
            "supported_versions": result.supported_versions,
            "tools": result.capabilities.tools.is_some(),
            "prompts": result.capabilities.prompts.is_some(),
            "resources": result.capabilities.resources.is_some(),
            "result_type": result.result_type,
            "cache_scope": result.cache_scope,
            "ttl_ms": result.ttl_ms,
            "instructions": result.instructions,
        })),
        Ok(result) => Err(format!("unexpected result {result:?}")).or_value_error(),
        Err(error) => rejection(&error, "discover"),
    }
}

pub(super) async fn list_tools_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
) -> HelperResult {
    match operations
        .execute(GatewayOperation::ListTools, context)
        .await
    {
        Ok(GatewayResult::ListTools(result)) => {
            let mut names: Vec<String> =
                result.tools.iter().map(|tool| tool.name.clone()).collect();
            names.sort();
            Ok(json!({
                "operation": "list_tools",
                "tools": names,
                "meta": result.meta,
            }))
        }
        Ok(result) => Err(format!("unexpected result {result:?}")).or_value_error(),
        Err(error) => rejection(&error, "list_tools"),
    }
}

pub(super) async fn list_prompts_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
) -> HelperResult {
    match operations
        .execute(GatewayOperation::ListPrompts, context)
        .await
    {
        Ok(GatewayResult::ListPrompts(result)) => Ok(json!({
            "operation": "list_prompts",
            "names": sorted_names(result.prompts.iter().map(|prompt| &prompt.name)),
        })),
        Ok(result) => Err(format!("unexpected result {result:?}")).or_value_error(),
        Err(error) => rejection(&error, "list_prompts"),
    }
}

pub(super) async fn list_resources_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
) -> HelperResult {
    match operations
        .execute(GatewayOperation::ListResources, context)
        .await
    {
        Ok(GatewayResult::ListResources(result)) => Ok(json!({
            "operation": "list_resources",
            "names": sorted_names(result.resources.iter().map(|resource| &resource.name)),
        })),
        Ok(result) => Err(format!("unexpected result {result:?}")).or_value_error(),
        Err(error) => rejection(&error, "list_resources"),
    }
}

pub(super) async fn templates_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
) -> HelperResult {
    match operations
        .execute(GatewayOperation::ListResourceTemplates, context)
        .await
    {
        Ok(GatewayResult::ListResourceTemplates(result)) => Ok(json!({
            "operation": "list_resource_templates",
            "names": sorted_names(result.resource_templates.iter().map(|template| &template.name)),
        })),
        Ok(result) => Err(format!("unexpected result {result:?}")).or_value_error(),
        Err(error) => rejection(&error, "list_resource_templates"),
    }
}

pub(super) async fn get_prompt_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
    input: &Input,
) -> HelperResult {
    let params = GetPromptRequestParams {
        name: input.prompt.clone(),
        arguments: Some(input.call.arguments.clone()),
    };
    match operations
        .execute(GatewayOperation::GetPrompt(params), context)
        .await
    {
        Ok(GatewayResult::GetPrompt(result)) => Ok(json!({
            "operation": "get_prompt",
            "description": result.description,
            "messages": result
                .messages
                .iter()
                .map(|message| json!({
                    "role": message.role,
                    "text": message.content.get("text").and_then(Value::as_str),
                }))
                .collect::<Vec<_>>(),
        })),
        Ok(result) => Err(format!("unexpected result {result:?}")).or_value_error(),
        Err(error) => rejection(&error, "get_prompt"),
    }
}

pub(super) async fn read_resource_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
    input: &Input,
) -> HelperResult {
    let url = Url::parse(&input.resource).or_value_error()?;
    match operations
        .execute(GatewayOperation::ReadResource(url), context)
        .await
    {
        Ok(GatewayResult::ReadResource(result)) => Ok(json!({
            "operation": "read_resource",
            "text": result.contents.first().and_then(|content| content.text.clone()),
        })),
        Ok(result) => Err(format!("unexpected result {result:?}")).or_value_error(),
        Err(error) => rejection(&error, "read_resource"),
    }
}

pub(super) async fn call_tool_branch(
    operations: &GatewayOperations<Replay<'_>>,
    context: &OperationContext,
    input: &Input,
) -> HelperResult {
    let arguments: ToolArguments =
        serde_json::from_value(json!(input.call.arguments)).or_value_error()?;
    let params = CallToolParams {
        name: input.call.name.clone(),
        arguments: Some(arguments),
    };
    let result = match operations
        .execute(GatewayOperation::CallTool(params), context)
        .await
    {
        Ok(result) => result,
        Err(error) => return rejection(&error, "call_tool"),
    };
    match result {
        GatewayResult::ToolCall(call) => Ok(tool_call_answer(&call)),
        other => Err(format!("unexpected result {other:?}")).or_value_error(),
    }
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

fn sorted_names<'name>(names: impl Iterator<Item = &'name String>) -> Vec<&'name String> {
    let mut collected: Vec<&String> = names.collect();
    collected.sort();
    collected
}

fn rejection(error: &GatewayError, operation: &str) -> HelperResult {
    match error {
        GatewayError::Http { status, detail } => Ok(json!({
            "operation": operation,
            "status": status,
            "detail": detail.clone(),
        })),
        GatewayError::Mcp { .. }
        | GatewayError::UpstreamAuth { .. }
        | GatewayError::Guardrail(_)
        | GatewayError::Other { .. } => Err(error.to_string()).or_value_error(),
    }
}
