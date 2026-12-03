use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;

use betterlite_db::budget_permission_rows::{LiteLLMObjectPermissionTable, PermissionList};

use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

use super::ports::ToolsetPermissionSource;
use super::records::{McpPermissionContext, SelectionDiagnostic, TOOLSET_SCOPE_ID};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolsetPermissionOutcome {
    pub context: Option<McpPermissionContext>,
    pub applied: bool,
    pub diagnostics: Vec<SelectionDiagnostic>,
}

pub async fn apply_toolset_permissions<Source>(
    source: &Source,
    toolset_ids: &[String],
    resolved_mcp_servers: &[String],
    context: &McpPermissionContext,
) -> ToolsetPermissionOutcome
where
    Source: ToolsetPermissionSource,
{
    let permissions = match source.resolve_toolset_permissions(toolset_ids).await {
        Ok(permissions) => permissions,
        Err(error) => return unchanged(context, &error),
    };
    let server_ids = union_server_ids(&permissions, resolved_mcp_servers);
    let updated = match &context.object_permission {
        Some(existing) => merged_row(existing, &permissions, server_ids),
        None => scoped_row(&permissions, server_ids),
    };
    ToolsetPermissionOutcome {
        context: Some(McpPermissionContext {
            object_permission: Some(updated),
            explicit_grants_only: true,
        }),
        applied: true,
        diagnostics: Vec::new(),
    }
}

fn unchanged<Error>(context: &McpPermissionContext, error: &Error) -> ToolsetPermissionOutcome
where
    Error: Display,
{
    ToolsetPermissionOutcome {
        context: Some(context.clone()),
        applied: false,
        diagnostics: vec![SelectionDiagnostic {
            level: DiagnosticLevel::Debug.as_str(),
            message: format!("Could not apply toolset permissions: {error}"),
        }],
    }
}

// list(set(tool_permissions) | set(resolved_mcp_servers)), sorted so the row is deterministic
fn union_server_ids(
    permissions: &BTreeMap<String, Vec<String>>,
    resolved_mcp_servers: &[String],
) -> Vec<String> {
    permissions
        .keys()
        .cloned()
        .chain(resolved_mcp_servers.iter().cloned())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

fn merged_row(
    existing: &LiteLLMObjectPermissionTable,
    permissions: &BTreeMap<String, Vec<String>>,
    server_ids: Vec<String>,
) -> LiteLLMObjectPermissionTable {
    let mut merged = existing.mcp_tool_permissions.clone().unwrap_or_default();
    for (server_id, tool_names) in permissions {
        merge_tool_names(merged.entry(server_id.clone()).or_default(), tool_names);
    }
    LiteLLMObjectPermissionTable {
        mcp_servers: PermissionList(Some(server_ids)),
        mcp_tool_permissions: Some(merged),
        mcp_toolsets: Some(Vec::new()),
        ..existing.clone()
    }
}

// list(set(existing_tools) | set(tool_names)), sorted so the row is deterministic
fn merge_tool_names(existing: &mut Vec<String>, tool_names: &[String]) {
    let mut names: BTreeSet<&String> = existing.iter().chain(tool_names).collect();
    existing.clear();
    existing.extend(names.into_iter().cloned());
}

fn scoped_row(
    permissions: &BTreeMap<String, Vec<String>>,
    server_ids: Vec<String>,
) -> LiteLLMObjectPermissionTable {
    LiteLLMObjectPermissionTable {
        object_permission_id: TOOLSET_SCOPE_ID.to_owned(),
        mcp_servers: PermissionList(Some(server_ids)),
        mcp_access_groups: PermissionList(Some(Vec::new())),
        mcp_tool_permissions: Some(permissions.clone()),
        vector_stores: PermissionList(Some(Vec::new())),
        agents: PermissionList(Some(Vec::new())),
        agent_access_groups: PermissionList(Some(Vec::new())),
        models: PermissionList(Some(Vec::new())),
        mcp_toolsets: None,
        blocked_tools: PermissionList(Some(Vec::new())),
        search_tools: PermissionList(Some(Vec::new())),
        mcp_tool_search_enabled: None,
        skills: None,
    }
}
