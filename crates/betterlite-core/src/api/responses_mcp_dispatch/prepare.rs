use std::collections::{BTreeMap, BTreeSet};

use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::response_input::ResponsesTool;
use betterlite_prompts::arguments::json::Object;
use serde::Serialize;

use crate::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use crate::api::responses_create::call::ResponsesCreateCall;
use crate::api::responses_json::value_from_prompt;
use crate::api::responses_mcp_discovery::transform::{ToolTargetFormat, transform_mcp_tools};
use crate::api::responses_mcp_events::list_tools::{DiscoveredTool, ServerEntry, ToolAttribute};
use crate::api::responses_mcp_selection::tools::{
    McpToolConfig, routes_through_gateway, should_use_mcp_gateway, split_mcp_tools,
};
use crate::api::responses_routes::public_dispatch::PublicDecline;
use crate::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use crate::api::responses_tool_namespaces::values::Fields;

use super::records::{DispatchCall, FileSearchDispatch, ResponsesMcpDispatchInput};

// what the tools list settles before any branch runs
pub(crate) struct PreparedTools {
    pub(crate) all: Option<Vec<ResponsesTool>>,
    pub(crate) gateway_fields: Vec<Fields>,
    pub(crate) gateway_refs: Vec<Json>,
    pub(crate) uses_gateway: bool,
}

pub(crate) fn prepare_tools(
    input: &ResponsesMcpDispatchInput,
) -> Result<PreparedTools, ResponseRewriteError> {
    let tools = input.tools.as_deref().unwrap_or_default();
    let configs: Vec<McpToolConfig> = tools.iter().map(config_or_other).collect();
    let served: BTreeSet<String> = input.served_names.iter().cloned().collect();
    let routes = routes_through_gateway(&configs, &served);
    let mut other = Vec::new();
    for (tool, gateway) in tools.iter().zip(routes) {
        if !gateway {
            other.push(tool.clone());
        }
    }
    let split = split_mcp_tools(&configs, &served);
    let mut gateway_fields: Vec<Fields> = Vec::with_capacity(split.gateway_tools.len());
    for config in &split.gateway_tools {
        gateway_fields.push(transcode(config)?);
    }
    let gateway_refs: Vec<Json> = gateway_fields
        .iter()
        .map(|fields| Json::Object(fields.clone()))
        .collect();
    let mut all: Vec<ResponsesTool> = Vec::new();
    for tool in transform_mcp_tools(&input.discovery.tools, ToolTargetFormat::Responses) {
        all.push(transcode(&tool)?);
    }
    all.extend(other);
    Ok(PreparedTools {
        all: (!all.is_empty()).then_some(all),
        gateway_fields,
        gateway_refs,
        uses_gateway: should_use_mcp_gateway(&configs),
    })
}

// a tool the config cannot read is never a gateway tool, and its raw form still reaches the provider
pub(crate) fn config_or_other<T>(tool: &T) -> McpToolConfig
where
    T: Serialize + ?Sized,
{
    transcode(tool).unwrap_or_else(|_error| McpToolConfig {
        kind: None,
        server_url: None,
        allowed_tools: None,
        authorization: None,
        headers: None,
        extra: Object::new(),
    })
}

// the port's own record of getattr over a discovered tool (mcp_streaming_iterator.py:115-L126)
pub(crate) fn discovered_tools(tools: &[McpTool]) -> Vec<DiscoveredTool> {
    tools
        .iter()
        .map(|tool| DiscoveredTool {
            name: ToolAttribute::Value(Some(tool.name.clone())),
            description: ToolAttribute::Value(tool.description.clone()),
            input_schema: ToolAttribute::Value(tool.input_schema.as_ref().map_or_else(
                || serde_json::to_value(Json::Null).unwrap_or_default(),
                |schema| serde_json::to_value(schema).unwrap_or_default(),
            )),
        })
        .collect()
}

// first_tool.get("server_label", "") over each split gateway config (mcp_streaming_iterator.py:106-L112)
pub(crate) fn server_entries(fields: &[Fields]) -> Vec<ServerEntry> {
    fields
        .iter()
        .map(|entries| ServerEntry {
            server_label: entries.get("server_label").map_or_else(
                || serde_json::to_value(Json::Null).unwrap_or_default(),
                |label| serde_json::to_value(label).unwrap_or_default(),
            ),
        })
        .collect()
}

impl DispatchCall {
    // the create call the base service or the aresponses adapter runs, built once for every gateway caller
    pub fn create_call(&self) -> Result<ResponsesCreateCall, PublicDecline> {
        let mut keyword: BTreeMap<String, JsonValue> = self
            .params
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        keyword.insert(
            "input".to_owned(),
            transcode(&self.input).map_err(|_error| PublicDecline::Request)?,
        );
        keyword.insert("model".to_owned(), JsonValue::Text(self.model.clone()));
        keyword.insert("tools".to_owned(), tools_value(self.tools.as_deref()));
        if let Some(previous) = &self.previous_response_id {
            keyword.insert(
                "previous_response_id".to_owned(),
                JsonValue::Text(previous.clone()),
            );
        }
        let projection = public_request(PublicSignature::Async, &[], &keyword)?;
        projection.create_call()
    }
}

pub(crate) fn tools_value(tools: Option<&[ResponsesTool]>) -> JsonValue {
    tools.map_or(JsonValue::Null, |found| {
        JsonValue::Array(
            found
                .iter()
                .map(|tool| value_from_prompt(&tool.0))
                .collect(),
        )
    })
}

pub(crate) fn tools_json(
    tools: Option<&[ResponsesTool]>,
) -> Result<Option<Vec<Json>>, ResponseRewriteError> {
    let Some(found) = tools else {
        return Ok(None);
    };
    let mut values: Vec<Json> = Vec::with_capacity(found.len());
    for tool in found {
        values.push(transcode(tool)?);
    }
    Ok(Some(values))
}

// _has_file_search_tool(tools) and the provider's native support decide the emulated arm (main.py:1075-L1082)
pub(crate) const fn file_search_runs(file_search: &FileSearchDispatch) -> bool {
    if !file_search.has_file_search_tool {
        return false;
    }
    match &file_search.provider {
        None => true,
        Some(provider) => {
            file_search.use_chat_completions_api || !provider.supports_native_file_search
        }
    }
}
