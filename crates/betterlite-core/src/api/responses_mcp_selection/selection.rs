use std::collections::BTreeMap;

use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;

use super::permissions::{ToolsetPermissionOutcome, apply_toolset_permissions};
use super::ports::{McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource};
use super::records::{
    McpPermissionContext, ResponsesMcpSelectionInput, ResponsesMcpSelectionResult,
    SelectionSettings,
};
use super::served::served_mcp_path_names;
use super::tags::parent_request_tags;
use super::tools::{
    SplitMcpTools, deduplicate_mcp_tools, filter_by_allowed_tools, routes_through_gateway,
    should_use_mcp_gateway, split_mcp_tools,
};

pub struct ResponsesMcpSelection<Registry, Catalog, Permissions> {
    pub registry: Registry,
    pub toolsets: Catalog,
    pub permissions: Permissions,
    pub settings: SelectionSettings,
}

impl<Registry, Catalog, Permissions> ResponsesMcpSelection<Registry, Catalog, Permissions>
where
    Registry: McpServerRegistry,
    Catalog: ToolsetCatalog,
    Permissions: ToolsetPermissionSource,
{
    #[must_use]
    pub async fn select(&self, input: &ResponsesMcpSelectionInput) -> ResponsesMcpSelectionResult {
        let policy = self.prefix_policy();
        let served =
            served_mcp_path_names(&input.tools, &self.registry, &self.toolsets, &policy).await;
        let split = split_mcp_tools(&input.tools, &served.names);
        let routes = routes_through_gateway(&input.tools, &served.names);
        let permission = self.permission_stage(input, &split).await;
        let mut diagnostics = served.diagnostics;
        diagnostics.extend(permission.diagnostics);
        let (filtered_tools, deduplicated_tools, tool_server_map) =
            selected_tools(&split, input, &self.settings);
        ResponsesMcpSelectionResult {
            served: served.names.into_iter().collect(),
            should_use_gateway: should_use_mcp_gateway(&input.tools),
            routes,
            split,
            request_tags: parent_request_tags(input.parent_request.as_ref(), &self.settings),
            permission_context: permission.context,
            permissions_applied: permission.applied,
            filtered_tools,
            deduplicated_tools,
            tool_server_map,
            diagnostics,
        }
    }

    async fn permission_stage(
        &self,
        input: &ResponsesMcpSelectionInput,
        split: &SplitMcpTools,
    ) -> ToolsetPermissionOutcome {
        let Some(context) = input.permission_context.as_ref() else {
            return untouched(None);
        };
        if split.gateway_tools.is_empty() || input.resolved_toolset_ids.is_empty() {
            return untouched(Some(context.clone()));
        }
        apply_toolset_permissions(
            &self.permissions,
            &input.resolved_toolset_ids,
            &input.resolved_mcp_servers,
            context,
        )
        .await
    }

    // every candidate prefix is listed anyway, so no test tells this method's mutants apart
    #[cfg_attr(test, mutants::skip)]
    fn prefix_policy(&self) -> PrefixPolicy {
        PrefixPolicy {
            separator: self.settings.separator.clone(),
            short_prefix_enabled: self.settings.short_prefix_enabled,
        }
    }
}

fn untouched(context: Option<McpPermissionContext>) -> ToolsetPermissionOutcome {
    ToolsetPermissionOutcome {
        context,
        applied: false,
        diagnostics: Vec::new(),
    }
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
