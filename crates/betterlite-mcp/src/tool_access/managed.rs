use super::ToolReads;
use super::{ToolAccess, ToolResult};
use crate::access::{AccessReads, RegistryReads};
use crate::ceilings::agent::AgentCeilings as _;
use crate::ceilings::caller::AgentCallerCeilings as _;
use crate::ceilings::reads::CeilingReads;
use crate::server_grants::GrantReads;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{managed_context, source_identity};
mod tests;

pub(super) async fn resolve<R, V, G, C, H, T>(
    handler: &ToolAccess<R, V, G, C, H, T>,
    server: &str,
    auth: &UserAPIKeyAuth,
) -> ToolResult<Option<Vec<String>>, T, C>
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
    T: ToolReads,
{
    let ceilings = &handler.access.ceilings;
    let granted = ceilings
        .agent_tool_permissions_for_server(server, Some(auth), None)
        .await?;
    let own = ceilings
        .apply_agent_caller_tool_ceiling(granted, server, Some(auth))
        .await?;
    let Some(context) = managed_context(auth).filter(|context| !context.autonomous) else {
        return Ok(own.map(|mut names| {
            names.sort();
            names
        }));
    };
    let Some(user) = context.user_id else {
        return Ok(Some(Vec::new()));
    };
    let human = handler.access.delegated_resource_subject(user).await?;
    let teams = source_identity(auth)
        .team_id
        .map(str::to_owned)
        .into_iter()
        .collect();
    let human_tools = handler
        .admitted_subject_tools(server, &human, Some(&teams))
        .await?;
    let Some(mut names) = own else {
        return Ok(human_tools);
    };
    if let Some(allowed) = human_tools {
        names.retain(|name| allowed.contains(name));
        names.sort();
        names.dedup();
    } else {
        names.sort();
    }
    Ok(Some(names))
}
