use super::attribution::attributing_source;
use super::{AccessError, AccessReads, McpAccess, RegistryReads, TeamRpmLimits};
use crate::ceilings::reads::CeilingReads;
use crate::server_grants::GrantReads;
use betterlite_auth::admitted_user::DelegatedHuman;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::source_identity;
use std::collections::BTreeMap;
use std::slice::from_ref;
mod tests;

pub(super) async fn resolve<R, V, G, C, H>(
    access: &McpAccess<R, V, G, C, H>,
    auth: &UserAPIKeyAuth,
) -> Result<Option<TeamRpmLimits>, AccessError>
where
    R: AccessReads,
    V: RegistryReads,
    G: GrantReads,
    C: CeilingReads,
    H: DelegatedHuman,
{
    let grants = access.admitted_source_grants(auth, None).await?;
    let mut limits = BTreeMap::new();
    for grant in &grants {
        let Some(team_id) = source_identity(&grant.source).team_id else {
            continue;
        };
        let Some(team) = access.roster_team(team_id, auth).await else {
            continue;
        };
        let mut applicable = BTreeMap::new();
        for (name, rpm) in team.metadata_mcp_rpm_limit.unwrap_or_default() {
            let servers = access.registry.expand_permission_list(from_ref(&name))?;
            let applies = servers
                .iter()
                .filter(|id| grant.servers.contains(*id))
                .any(|id| {
                    attributing_source(&grants, id)
                        .and_then(|source| source_identity(&source.source).team_id)
                        == Some(team_id)
                });
            if applies {
                applicable.insert(name, rpm);
            }
        }
        if !applicable.is_empty() {
            limits.insert(team_id.to_owned(), applicable);
        }
    }
    Ok((!limits.is_empty()).then_some(limits))
}
