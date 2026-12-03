use crate::auth::object_permission_hydration::reads::ObjectPermission;
mod tests;

#[must_use]
pub fn restricts_mcp(permission: Option<&ObjectPermission>) -> bool {
    permission.is_some_and(|row| {
        row.mcp_servers
            .0
            .as_ref()
            .is_some_and(|ids| !ids.is_empty())
            || row.mcp_toolsets.as_ref().is_some_and(|ids| !ids.is_empty())
            || row
                .mcp_tool_permissions
                .as_ref()
                .is_some_and(|map| !map.is_empty())
            || row
                .mcp_access_groups
                .0
                .as_ref()
                .is_some_and(|ids| !ids.is_empty())
    })
}
