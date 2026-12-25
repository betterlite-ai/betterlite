use super::ToolAccessError;
use super::ToolReads;
use super::{ToolAccess, ToolResult};
use crate::access::{AccessError, AccessReads, RegistryReads};
use crate::auth::object_permission_hydration::grants::union_tool_grants;
use crate::ceilings::CeilingSource;
use crate::ceilings::agent::AgentCeilings as _;
use crate::ceilings::caller::AgentCallerCeilings as _;
use crate::ceilings::end_user::EndUserCeilings as _;
use crate::ceilings::reads::CeilingReads;
use crate::ceilings::user::UserCeilings as _;
use crate::server_grants::GrantReads;
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use std::error::Error as StdError;
mod tests;

pub(super) fn guard<Read, Ceiling>(
    result: Result<Option<Vec<String>>, ToolAccessError<Read, Ceiling>>,
    auth: &UserAPIKeyAuth,
    keyless: bool,
) -> Option<Vec<String>>
where
    Read: StdError + 'static,
    Ceiling: StdError + 'static,
{
    match result {
        Ok(tools) => tools,
        Err(error) => {
            let unreadable = error.is_unloadable();
            if unreadable {
                tracing::warn!("Denying MCP tools, entitlement unreadable: {error}");
            } else {
                tracing::warn!("Failed to get allowed tools for server: {error}");
            }
            (unreadable || keyless || key_identity(auth).mcp_admitted_user_subject).then(Vec::new)
        }
    }
}
pub(super) async fn resolve<R, V, G, C, H, T>(
    handler: &ToolAccess<R, V, G, C, H, T>,
    server: &str,
    auth: &UserAPIKeyAuth,
    keyless: bool,
) -> ToolResult<Option<Vec<String>>, T, C>
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
    T: ToolReads,
{
    let combined =
        key_team::<T, V, C::Error>(&handler.tools, &handler.access.registry, server, auth).await?;
    let ceilings = &handler.access.ceilings;
    let source = if keyless {
        CeilingSource::Keyless
    } else {
        CeilingSource::Key
    };
    let end = ceilings
        .apply_end_user_tool_ceiling(combined, server, Some(auth))
        .await?;
    let user = ceilings
        .apply_user_tool_ceiling(end, server, Some(auth), source)
        .await?;
    let caller = ceilings
        .apply_agent_caller_tool_ceiling(user, server, Some(auth))
        .await?;
    Ok(ceilings
        .apply_agent_and_org_tool_ceilings(caller, server, Some(auth), source)
        .await?)
}
async fn key_team<T, V, Ceiling>(
    tools: &T,
    registry: &V,
    server: &str,
    auth: &UserAPIKeyAuth,
) -> Result<Option<Vec<String>>, ToolAccessError<T::Error, Ceiling>>
where
    T: ToolReads,
    V: RegistryReads,
    Ceiling: StdError + 'static,
{
    let key = tools.key_object_permission(auth);
    let team = tools.team_object_permission(auth).await?;
    let direct = tools.expand_tool_permissions(
        key.as_ref()
            .and_then(|row| row.mcp_tool_permissions.as_ref()),
    );
    let ids = key
        .as_ref()
        .and_then(|row| row.mcp_toolsets.as_deref())
        .unwrap_or_default();
    let fresh = source_identity(auth).requires_fresh_policy;
    let sets = if ids.is_empty() {
        None
    } else {
        registry
            .resolve_toolset_scope(ids, fresh)
            .await
            .map_err(AccessError::from)?
            .remove(server)
    };
    let own = union_tool_grants(direct.get(server).map(Vec::as_slice), sets.as_deref());
    let team_direct = tools.expand_tool_permissions(
        team.as_ref()
            .and_then(|row| row.mcp_tool_permissions.as_ref()),
    );
    let team_sets = tools
        .toolset_tools_for_server(team.as_ref(), server, fresh)
        .await?;
    let inherited = union_tool_grants(
        team_direct.get(server).map(Vec::as_slice),
        team_sets.as_deref(),
    );
    Ok(combine(own, inherited))
}
fn combine(own: Option<Vec<String>>, inherited: Option<Vec<String>>) -> Option<Vec<String>> {
    match inherited.filter(|names| !names.is_empty()) {
        None => own,
        Some(names) => match own.filter(|tools| !tools.is_empty()) {
            None => Some(names),
            Some(tools) => Some(
                tools
                    .into_iter()
                    .filter(|tool| names.contains(tool))
                    .collect(),
            ),
        },
    }
}
