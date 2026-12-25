use super::server_access::StepResult;
use super::{AccessReads, McpAccess, RegistryReads};
use crate::ceilings::agent::AgentCeilings as _;
use crate::ceilings::caller::AgentCallerCeilings as _;
use crate::ceilings::reads::CeilingReads;
use crate::server_grants::GrantReads;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{managed_context, source_identity};
use std::collections::BTreeSet;
mod tests;

pub(super) async fn resolve<R, V, G, C, H>(
    access: &McpAccess<R, V, G, C, H>,
    auth: &UserAPIKeyAuth,
) -> StepResult<Vec<String>, G, C>
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
{
    let mut servers: BTreeSet<String> = access
        .ceilings
        .agent_servers(Some(auth), None)
        .await?
        .into_iter()
        .collect();
    for mut names in access.reads.managed_agent_ceilings(auth).await? {
        names.sort();
        let expanded = access.registry.expand_permission_list(&names)?;
        servers.retain(|server| expanded.contains(server));
    }
    let own = access
        .ceilings
        .apply_agent_caller_ceiling(servers.into_iter().collect(), Some(auth))
        .await?;
    let mut sorted: BTreeSet<String> = own.servers.into_iter().collect();
    if let Some(context) = managed_context(auth).filter(|context| !context.autonomous) {
        let Some(user_id) = context.user_id else {
            return Ok(Vec::new());
        };
        let human = access.delegated_resource_subject(user_id).await?;
        let teams = source_identity(auth)
            .team_id
            .map(str::to_owned)
            .into_iter()
            .collect();
        let allowed =
            Box::pin(access.resolve_admitted_subject_servers(&human, Some(&teams))).await?;
        sorted.retain(|server| allowed.contains(server));
    }
    Ok(sorted.into_iter().collect())
}
