use std::collections::BTreeSet;

use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::records::UserRole as ConfiguredRole;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::auth_user_lookup::cache::UserCache;
use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::teams::TeamClaims as _;
use crate::jwt_role_claims::role_map::litellm_role;
use crate::user_roles::UserRole;

use super::error::ProvisioningError;
use super::ports::ProvisioningWrites;

// The collaborators sync_user_role_and_teams needs: B869's settings, the two writes, B733's cache and the DB fact.
pub struct SyncContext<'deps> {
    pub settings: &'deps Settings,
    pub database_connected: bool,
    pub writes: &'deps dyn ProvisioningWrites,
    pub cache: &'deps dyn UserCache,
}

// sync_user_role_and_teams: the role first, then the claim teams, both against the same in-memory user row.
pub async fn sync_user_role_and_teams(
    claims: &JwtClaims<'_>,
    context: &SyncContext<'_>,
    user: &mut Option<LiteLLMUserTable>,
) -> Result<(), ProvisioningError> {
    if !context.settings.sync.sync_user_role_and_teams || !context.database_connected {
        return Ok(());
    }
    let Some(user) = user.as_mut() else {
        return Ok(());
    };
    sync_role(claims, context, user).await?;
    sync_teams(claims, context, user).await
}

// map_jwt_role_to_litellm_role, written only when the stored role differs, then the row and cache are updated.
async fn sync_role(
    claims: &JwtClaims<'_>,
    context: &SyncContext<'_>,
    user: &mut LiteLLMUserTable,
) -> Result<(), ProvisioningError> {
    let Some(role) = litellm_role(&claims.claims, context.settings)? else {
        return Ok(());
    };
    let role = role_text(role);
    if user.user_role.as_deref() == Some(role.as_str()) {
        return Ok(());
    }
    context
        .writes
        .update_user_role(&user.user_id, &role)
        .await?;
    user.user_role = Some(role);
    cache_user(context.cache, user).await
}

// The claim-team reconciliation: fallback_to_db_teams reads both claim shapes, and claimless claims keep DB teams.
async fn sync_teams(
    claims: &JwtClaims<'_>,
    context: &SyncContext<'_>,
    user: &mut LiteLLMUserTable,
) -> Result<(), ProvisioningError> {
    let fallback = context.settings.routing.fallback_to_db_teams;
    let claimed = if fallback {
        claims.all_team_ids()?
    } else {
        claims.team_ids()?
    };
    let claimed = deduplicated(claimed);
    let claimed_ids: BTreeSet<&str> = claimed.iter().map(String::as_str).collect();
    let teams_to_add: Vec<String> = claimed
        .iter()
        .filter(|team_id| !user.teams.contains(team_id))
        .cloned()
        .collect();
    let preserve_db_teams = fallback && claimed.is_empty();
    let teams_to_remove: Vec<String> = if preserve_db_teams {
        Vec::new()
    } else {
        user.teams
            .iter()
            .filter(|team_id| !claimed_ids.contains(team_id.as_str()))
            .cloned()
            .collect()
    };
    if teams_to_add.is_empty() && teams_to_remove.is_empty() {
        return Ok(());
    }
    // patch_team_membership(raise_on_error=False) attempts every team and reports nothing, so the claim set lands regardless.
    context
        .writes
        .patch_team_membership(&user.user_id, &teams_to_add, &teams_to_remove)
        .await;
    user.teams = claimed;
    cache_user(context.cache, user).await
}

async fn cache_user(
    cache: &dyn UserCache,
    user: &LiteLLMUserTable,
) -> Result<(), ProvisioningError> {
    let ttl = cache.management_ttl();
    cache
        .write(&user.user_id, user, ttl)
        .await
        .map_err(ProvisioningError::from)
}

// set(get_*_team_ids(...)) keeps one copy of each team; betterlite keeps the claim order LiteLLM's set discards.
fn deduplicated(team_ids: Vec<String>) -> Vec<String> {
    let mut ordered: Vec<String> = Vec::with_capacity(team_ids.len());
    for team_id in team_ids {
        if !ordered.contains(&team_id) {
            ordered.push(team_id);
        }
    }
    ordered
}

// LitellmUserRoles' snake_case value, taken from betterlite-auth's one role enum rather than retyped here.
fn role_text(role: ConfiguredRole) -> String {
    auth_role(role).to_string()
}

const fn auth_role(role: ConfiguredRole) -> UserRole {
    match role {
        ConfiguredRole::ProxyAdmin => UserRole::ProxyAdmin,
        ConfiguredRole::ProxyAdminViewer => UserRole::ProxyAdminViewer,
        ConfiguredRole::OrgAdmin => UserRole::OrgAdmin,
        ConfiguredRole::InternalUser => UserRole::InternalUser,
        ConfiguredRole::InternalUserViewer => UserRole::InternalUserViewer,
        ConfiguredRole::Team => UserRole::Team,
        ConfiguredRole::Customer => UserRole::Customer,
    }
}
