use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::{LiteLLMObjectPermissionTable, PermissionList};

use crate::admitted_key::key_identity;
use crate::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use crate::source_auth::source_identity;

mod tests;

// SpecialMCPServerNames.no_mcp_servers: a key listing it in mcp_servers opts out of every MCP path
const NO_MCP_SERVERS: &str = "no-mcp-servers";

// A bool in the toolset view; the newtype keeps struct_excessive_bools off the four-flag record
#[derive(Clone, Copy, Debug, Default)]
pub struct ScopeFlag(pub bool);

#[derive(Clone, Copy, Debug)]
pub struct ToolsetView<'auth> {
    pub opts_out_of_mcp: ScopeFlag,
    pub has_admin_view: ScopeFlag,
    pub admitted_subject: ScopeFlag,
    pub requires_fresh_policy: ScopeFlag,
    pub session_resource_server_id: Option<&'auth str>,
}

#[must_use]
pub fn toolset_view(auth: &UserAPIKeyAuth) -> ToolsetView<'_> {
    let own_permission = auth.view.token.object_permission.as_ref();
    ToolsetView {
        opts_out_of_mcp: ScopeFlag(own_permission.is_some_and(|permission| {
            permission.mcp_servers.0.as_deref().is_some_and(|servers| {
                servers
                    .iter()
                    .any(|server| server.as_str() == NO_MCP_SERVERS)
            })
        })),
        has_admin_view: ScopeFlag(user_api_key_has_admin_view(auth)),
        admitted_subject: ScopeFlag(key_identity(auth).mcp_admitted_user_subject),
        requires_fresh_policy: ScopeFlag(source_identity(auth).requires_fresh_policy),
        session_resource_server_id: auth.extra.mcp_session_resource_server_id.as_deref(),
    }
}

#[must_use]
pub fn pin_toolset(auth: &UserAPIKeyAuth, toolset_id: &str) -> UserAPIKeyAuth {
    let mut pinned = auth.clone();
    pinned.extra.mcp_toolset_id = Some(toolset_id.to_owned());
    pinned
}

#[must_use]
pub fn scope_to_toolset(
    auth: &UserAPIKeyAuth,
    toolset_id: &str,
    tool_permissions: &BTreeMap<String, Vec<String>>,
) -> UserAPIKeyAuth {
    let mut scoped = pin_toolset(auth, toolset_id);
    let server_ids: Vec<String> = tool_permissions.keys().cloned().collect();
    let row = match &auth.view.token.object_permission {
        Some(existing) => {
            let mut updated = existing.clone();
            updated.mcp_servers = PermissionList(Some(server_ids));
            updated.mcp_tool_permissions = Some(tool_permissions.clone());
            updated.mcp_toolsets = Some(Vec::new());
            updated
        }
        None => LiteLLMObjectPermissionTable {
            object_permission_id: "toolset-scope".to_owned(),
            mcp_servers: PermissionList(Some(server_ids)),
            mcp_access_groups: PermissionList(None),
            mcp_tool_permissions: Some(tool_permissions.clone()),
            vector_stores: PermissionList(None),
            agents: PermissionList(None),
            agent_access_groups: PermissionList(None),
            models: PermissionList(None),
            mcp_toolsets: None,
            blocked_tools: PermissionList(None),
            search_tools: PermissionList(None),
            mcp_tool_search_enabled: None,
            skills: None,
        },
    };
    scoped.view.token.object_permission = Some(row);
    scoped
}
