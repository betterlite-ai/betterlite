use std::collections::BTreeMap;
use std::io;

use betterlite_logging::logging_metadata::tags::TagError;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_openai::api::responses_objects::sdk::unions::McpAllowedToolsValue;
use serde::Serialize;
use thiserror::Error;

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimitError, ApiLimits, ItemsBoundary};

use super::permissions::{ToolsetPermissionOutcome, apply_toolset_permissions};
use super::ports::{McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource};
use super::records::{
    ParentRequest, ResponsesMcpSelectionInput, ResponsesMcpSelectionResult, SelectionSettings,
};
use super::served::served_mcp_path_names;
use super::tags::{metadata_view, parent_request_tags, proxy_view};
use super::tools::{
    McpToolConfig, SplitMcpTools, deduplicate_mcp_tools, filter_by_allowed_tools,
    routes_through_gateway, should_use_mcp_gateway, split_mcp_tools,
};

#[derive(Debug, Error)]
pub enum ResponsesMcpSelectionError {
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error(transparent)]
    Tags(#[from] TagError),
    #[error("an mcp tool payload does not encode")]
    ToolPayload(#[from] serde_json::Error),
}

pub struct ResponsesMcpSelection<Registry, Catalog, Permissions> {
    pub registry: Registry,
    pub toolsets: Catalog,
    pub permissions: Permissions,
    pub settings: SelectionSettings,
    pub limits: ApiLimits,
}

impl<Registry, Catalog, Permissions> ResponsesMcpSelection<Registry, Catalog, Permissions>
where
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
    Permissions: ToolsetPermissionSource,
{
    pub async fn select(
        &self,
        input: &ResponsesMcpSelectionInput,
    ) -> Result<ResponsesMcpSelectionResult, ResponsesMcpSelectionError> {
        self.check_input(input)?;
        let policy = PrefixPolicy {
            separator: self.settings.separator.clone(),
            short_prefix_enabled: self.settings.short_prefix_enabled,
        };
        let served =
            served_mcp_path_names(&input.tools, &self.registry, &self.toolsets, &policy).await;
        let split = split_mcp_tools(&input.tools, &served.names);
        let routes = routes_through_gateway(&input.tools, &served.names);
        let permission = self.permission_stage(input, &split).await;
        let mut diagnostics = served.diagnostics;
        diagnostics.extend(permission.diagnostics);
        let (filtered_tools, deduplicated_tools, tool_server_map) =
            selected_tools(&split, input, &self.settings);
        Ok(ResponsesMcpSelectionResult {
            served: served.names.into_iter().collect(),
            should_use_gateway: should_use_mcp_gateway(&input.tools),
            routes,
            split,
            request_tags: parent_request_tags(input.parent_request.as_ref(), &self.settings)?,
            permission_context: permission.context,
            permissions_applied: permission.applied,
            filtered_tools,
            deduplicated_tools,
            tool_server_map,
            diagnostics,
        })
    }

    // every list, map and payload below is cloned or indexed, so their counts and encoded bytes are capped first
    fn check_input(
        &self,
        input: &ResponsesMcpSelectionInput,
    ) -> Result<(), ResponsesMcpSelectionError> {
        let counts = [
            input.tools.len(),
            input.fetched_tools.len(),
            input.allowed_servers.len(),
            input.resolved_toolset_ids.len(),
            input.resolved_mcp_servers.len(),
        ];
        for count in counts {
            self.limits.check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: count,
            }))?;
        }
        for tool in &input.tools {
            self.limits.check(ApiBoundariesInput::Items(ItemsBoundary {
                known_count: allowed_name_count(tool),
            }))?;
        }
        self.check_payloads(input)
    }

    // the payloads the selection clones or indexes, measured against one cumulative JSON byte cap
    fn check_payloads(
        &self,
        input: &ResponsesMcpSelectionInput,
    ) -> Result<(), ResponsesMcpSelectionError> {
        let mut budget = JsonBudget {
            written: 0,
            limit: self.limits.max_json_bytes,
        };
        for tool in &input.tools {
            budget.encode(tool)?;
        }
        for tool in &input.fetched_tools {
            budget.encode(tool)?;
        }
        for name in input
            .allowed_servers
            .iter()
            .chain(&input.resolved_toolset_ids)
            .chain(&input.resolved_mcp_servers)
        {
            budget.encode(name)?;
        }
        if let Some(context) = &input.permission_context {
            budget.encode(context)?;
        }
        if let Some(request) = &input.parent_request {
            check_parent(request, &mut budget)?;
        }
        Ok(())
    }

    async fn permission_stage(
        &self,
        input: &ResponsesMcpSelectionInput,
        split: &SplitMcpTools,
    ) -> ToolsetPermissionOutcome {
        let Some(context) = input.permission_context.as_ref() else {
            return ToolsetPermissionOutcome {
                context: None,
                applied: false,
                diagnostics: Vec::new(),
            };
        };
        if split.gateway_tools.is_empty() || input.resolved_toolset_ids.is_empty() {
            return ToolsetPermissionOutcome {
                context: Some(context.clone()),
                applied: false,
                diagnostics: Vec::new(),
            };
        }
        apply_toolset_permissions(
            &self.permissions,
            &input.resolved_toolset_ids,
            &input.resolved_mcp_servers,
            context,
        )
        .await
    }
}

// the allowed tool names one request tool may carry
fn allowed_name_count(tool: &McpToolConfig) -> usize {
    match &tool.allowed_tools {
        Some(McpAllowedToolsValue::List(names)) => names.len(),
        Some(McpAllowedToolsValue::McpToolFilter(filter)) => {
            filter.tool_names.as_ref().map_or(0, Vec::len)
        }
        None => 0,
    }
}

// the parent tag helper clones these maps and copies the chosen headers, so their encoded bytes are capped too
fn check_parent(
    request: &ParentRequest,
    budget: &mut JsonBudget,
) -> Result<(), ResponsesMcpSelectionError> {
    let (metadata, litellm_metadata) = metadata_view(request);
    if let Some(metadata_map) = metadata {
        budget.encode(metadata_map)?;
    }
    if let Some(litellm_map) = litellm_metadata {
        budget.encode(litellm_map)?;
    }
    if let Some(headers) = proxy_view(request).and_then(|proxy| proxy.headers.as_ref()) {
        budget.encode(headers)?;
    }
    Ok(())
}

// _process_mcp_tools_without_openai_transform: no gateway tool means no fetch, no filter, no dedupe
fn selected_tools(
    split: &SplitMcpTools,
    input: &ResponsesMcpSelectionInput,
    settings: &SelectionSettings,
) -> (Vec<McpTool>, Vec<McpTool>, BTreeMap<String, String>) {
    if split.gateway_tools.is_empty() {
        return (Vec::new(), Vec::new(), BTreeMap::new());
    }
    let filtered = filter_by_allowed_tools(
        &input.fetched_tools,
        &split.gateway_tools,
        &settings.separator,
    );
    let (deduplicated, tool_server_map) =
        deduplicate_mcp_tools(&filtered, &input.allowed_servers, &settings.separator);
    (filtered, deduplicated, tool_server_map)
}

// a serialization sink that keeps no bytes and refuses as soon as the input passes its JSON cap
struct JsonBudget {
    written: usize,
    limit: usize,
}

impl JsonBudget {
    fn encode<T>(&mut self, value: &T) -> Result<(), ResponsesMcpSelectionError>
    where
        T: Serialize + ?Sized,
    {
        match serde_json::to_writer(&mut *self, value) {
            Ok(()) => Ok(()),
            Err(_) if self.written > self.limit => Err(ResponsesMcpSelectionError::Limit(
                ApiLimitError::JsonTooLarge {
                    observed: self.written,
                    limit: self.limit,
                },
            )),
            Err(source) => Err(ResponsesMcpSelectionError::ToolPayload(source)),
        }
    }
}

impl io::Write for JsonBudget {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.written = self.written.saturating_add(buf.len());
        if self.written > self.limit {
            return Err(io::Error::other(
                "the mcp selection input is over its JSON byte cap",
            ));
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

mod tests;
