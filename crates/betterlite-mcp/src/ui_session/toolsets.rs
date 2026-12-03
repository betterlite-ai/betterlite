use super::SessionReads;
use crate::auth::object_permission_hydration::reads::ObjectPermission;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::own_grant_view;
use betterlite_auth::source_auth::source_identity;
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

#[derive(Clone, Copy)]
pub(super) enum GrantSource {
    Own,
    Team,
}
pub(super) async fn load_permission<Reads>(
    reads: &Reads,
    context: &UserAPIKeyAuth,
    source: GrantSource,
) -> Option<ObjectPermission>
where
    Reads: SessionReads,
{
    let result = match source {
        GrantSource::Own => reads.key_object_permission_hydrated(context).await,
        GrantSource::Team => reads.team_object_permission(context).await,
    };
    match result {
        Ok(row) => row,
        Err(error) => {
            match source {
                GrantSource::Own => tracing::warn!(
                    "MCP toolset grants: object permission {:?} unreadable, granting nothing through it: {error}",
                    own_grant_view(context).object_permission_id
                ),
                GrantSource::Team => tracing::warn!(
                    "MCP toolset grants: team {:?} unreadable, inheriting nothing from it: {error}",
                    source_identity(context).team_id
                ),
            }
            None
        }
    }
}
