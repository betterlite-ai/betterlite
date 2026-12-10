use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::ui_settings::{USER_SEARCH_SCOPE_SETTING, UiSettingsDict};
use betterlite_server_base::management_guards::caller::caller_has_admin_view;
use betterlite_server_base::team_access::access::is_team_admin;
use betterlite_server_base::team_access::caller::TeamCaller;

use super::error::{ScopeRejection, UserSearchError};
use super::ports::{ScopeSettings as _, ScopeTeams as _, ScopeUsers as _};
use super::{SearchDeps, SearchParams};
use crate::scim_records::lax_bool::ScimBool;

// _resolve_org_filter_for_user_search: None means no filter, Some lists the org ids to keep.
pub async fn resolve_scope(
    deps: &SearchDeps<'_>,
    principal: &Principal,
    params: &SearchParams,
) -> Result<Option<Vec<String>>, UserSearchError> {
    let settings = deps.settings.ui_settings().await?;
    if !scope_enabled(&settings)? || caller_has_admin_view(principal) {
        return Ok(None);
    }
    let org_ids = member_org_ids(deps, principal).await?;
    if !org_ids.is_empty() {
        return Ok(Some(org_ids));
    }
    resolve_team_scope(deps, principal, params).await
}

// get_user_object(user_id_upsert=False): ValueError and a missing row both read as "no user".
async fn member_org_ids(
    deps: &SearchDeps<'_>,
    principal: &Principal,
) -> Result<Vec<String>, UserSearchError> {
    let Some(user) = principal.user.as_ref() else {
        return Ok(Vec::new());
    };
    let memberships = match deps.users.get_user(&user.id).await {
        Ok(found) => found.map_or_else(Vec::new, |found| found.memberships),
        Err(UserLookupError::NotFound(_) | UserLookupError::UserMissing(_)) => Vec::new(),
        Err(error) => return Err(UserSearchError::User(error)),
    };
    Ok(memberships
        .into_iter()
        .map(|membership| membership.organization_id)
        .collect())
}

async fn resolve_team_scope(
    deps: &SearchDeps<'_>,
    principal: &Principal,
    params: &SearchParams,
) -> Result<Option<Vec<String>>, UserSearchError> {
    // team_id or user_api_key_dict.team_id: an empty query value falls through, an empty key team is used.
    let query_team = params
        .team_id
        .as_deref()
        .filter(|team_id| !team_id.is_empty());
    let key_team = principal.teams.first().map(|team| team.id.as_str());
    let Some(team_id) = query_team.or(key_team) else {
        return Err(UserSearchError::from(ScopeRejection::OnlyAdmins));
    };
    let team = match deps.teams.get_team(team_id).await {
        Ok(team) => team,
        // _resolve_team_org_filter catches HTTPException and rewrites it as the team-not-found 403.
        Err(error) if error.http().is_some() => {
            return Err(UserSearchError::from(ScopeRejection::TeamNotFound {
                team_id: team_id.to_owned(),
            }));
        }
        // NoDatabase and a cache read that failed are plain exceptions, so they leave the try block.
        Err(error) => return Err(UserSearchError::Team(error)),
    };
    let caller = TeamCaller {
        user_id: principal.user.as_ref().map(|user| user.id.clone()),
        user_role: None,
        team_id: None,
        team_service_account: false,
    };
    if !is_team_admin(&caller, &team) {
        return Err(UserSearchError::from(ScopeRejection::TeamAdminRequired));
    }
    match team.organization_id.as_deref().filter(|id| !id.is_empty()) {
        Some(organization_id) => Ok(Some(vec![organization_id.to_owned()])),
        None => Err(UserSearchError::from(ScopeRejection::TeamNotInOrganization)),
    }
}

// `if not ui_settings.get("scope_user_search_to_org", False)`, with the field's declared boolean type.
fn scope_enabled(settings: &UiSettingsDict) -> Result<bool, UserSearchError> {
    let Some(value) = settings.get(USER_SEARCH_SCOPE_SETTING) else {
        return Ok(false);
    };
    match value {
        JsonValue::Null => Ok(false),
        JsonValue::Bool(flag) => Ok(*flag),
        JsonValue::Number(_) | JsonValue::String(_) => {
            serde_json::from_value::<ScimBool>(value.clone())
                .map(|flag| flag.0)
                .map_err(|_| UserSearchError::SettingsFlag)
        }
        JsonValue::Array(_) | JsonValue::Object(_) => Err(UserSearchError::SettingsFlag),
    }
}
