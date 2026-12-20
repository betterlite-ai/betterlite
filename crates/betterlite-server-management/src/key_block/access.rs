use std::sync::Arc;

use betterlite_server_base::team_access::access::{OrgRoles, TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;

use super::error::KeyBlockError;
use super::ports::{KeyBlockStore, KeyBlockTeams};
use crate::key_create_caller::CreateCaller;

// the collaborators _check_key_admin_access reads after the proxy-admin early return
pub struct AccessDependencies<'deps> {
    pub store: &'deps dyn KeyBlockStore,
    pub teams: &'deps dyn KeyBlockTeams,
    pub org_roles: Arc<dyn OrgRoles>,
}

// _check_key_admin_access: proxy admin, then the target's team admins, then its org admins
pub async fn check_key_admin_access(
    caller: &CreateCaller,
    team_caller: &TeamCaller,
    hashed_token: &str,
    route: &str,
    deps: &AccessDependencies<'_>,
) -> Result<(), KeyBlockError> {
    if caller.is_proxy_admin() {
        return Ok(());
    }
    let Some(target) = deps.store.find(hashed_token).await? else {
        return Err(KeyBlockError::AccessKeyNotFound {
            hash: hashed_token.to_owned(),
        });
    };
    if let Some(team_id) = target.team_id.as_deref().filter(|value| !value.is_empty()) {
        let team = deps.teams.load(team_id).await?;
        let access = TeamAccess {
            org_roles: Arc::clone(&deps.org_roles),
        };
        if access
            .allows(team_caller, &team, &TEAM_OR_ORG_ADMIN)
            .await
            .map_err(KeyBlockError::Access)?
        {
            return Ok(());
        }
    }
    Err(denied(route, caller))
}

// Python's f-string writes None for an absent role or user id
fn denied(route: &str, caller: &CreateCaller) -> KeyBlockError {
    KeyBlockError::Forbidden {
        route: route.to_owned(),
        user_role: caller
            .user_role
            .map_or_else(|| String::from("None"), |role| role.to_string()),
        user_id: caller
            .user_id
            .clone()
            .unwrap_or_else(|| String::from("None")),
    }
}
