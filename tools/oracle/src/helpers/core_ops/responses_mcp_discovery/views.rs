use std::collections::BTreeMap;

use betterlite_core::api::responses_mcp_discovery::records::McpRequestContext;
use betterlite_mcp::tools::schemas::McpTool;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::{Value, json};

use super::fakes::CaseAuth;
use super::{Discovery, DiscoveryResult};

pub(super) fn answer(service: &Discovery, result: &DiscoveryResult) -> Value {
    json!({
        "context": context_view(&result.context),
        "mcp_tools": result.tools.iter().map(tool_view).collect::<Vec<Value>>(),
        "tool_server_map": &result.tool_server_map,
        "diagnostics": &result.diagnostics,
        "listing_calls": service.listing.calls(),
    })
}

fn context_view(context: &McpRequestContext<CaseAuth>) -> Value {
    json!({
        "user_id": context.user_api_key_auth.as_ref().map(|auth| auth.user_id.as_str()),
        "mcp_auth_header": context.headers.auth_header.as_ref().map(|value| value.expose_secret()),
        "mcp_server_auth_headers": nested_headers(context.headers.server_auth_headers.as_ref()),
        "oauth2_headers": context.headers.oauth2_headers.as_ref().map(exposed),
        "raw_headers": &context.headers.raw_headers,
        "request_tags": &context.request_tags,
        "litellm_trace_id": context.litellm_trace_id.as_deref(),
        "litellm_call_id": context.litellm_call_id.as_deref(),
        "guardrail_context": &context.guardrail_context,
    })
}

fn tool_view(tool: &McpTool) -> Value {
    json!({
        "name": tool.name.as_str(),
        "description": tool.description.as_deref(),
        "inputSchema": tool.input_schema.as_ref(),
    })
}

pub(super) fn nested_headers(
    source: Option<&BTreeMap<String, BTreeMap<String, SecretString>>>,
) -> Option<BTreeMap<String, BTreeMap<String, String>>> {
    source.map(|entries| {
        entries
            .iter()
            .map(|(alias, headers)| (alias.clone(), exposed(headers)))
            .collect()
    })
}

fn exposed(entries: &BTreeMap<String, SecretString>) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}
