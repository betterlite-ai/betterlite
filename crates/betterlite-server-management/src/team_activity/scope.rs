use std::collections::BTreeMap;

use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_server_base::team_access::access::is_team_admin;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::roster::member_has_permission;
use indexmap::IndexMap;

use crate::team_activity::error::TeamActivityError;
use crate::team_activity::reads::{find_teams, user_tokens};

// the explicit permission a member needs when the roster does not make them a team admin
const TEAM_DAILY_ACTIVITY_PERMISSION: &str = "/team/daily/activity";

// _TeamDailyActivityScope: what the resolver decided, before the daily read sees it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamDailyActivityScope {
    pub team_ids: Option<Vec<String>>,
    pub exclude_team_ids: Option<Vec<String>>,
    pub team_alias_metadata: BTreeMap<String, IndexMap<String, Json>>,
    pub api_key_filter: Option<ApiKeyFilter>,
}

// the api_key_filter union: a scalar key, or a list whose empty form is restrictive
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyFilter {
    One(String),
    Many(Vec<String>),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TeamScopeRequest<'request> {
    pub team_ids: Option<&'request str>,
    pub exclude_team_ids: Option<&'request str>,
    pub api_key: Option<&'request str>,
}

// Python's `team_ids.split(",") if team_ids else None`: no trim, no dedup, no dropped empty segment
#[must_use]
pub fn split_team_filter(text: Option<&str>) -> Option<Vec<String>> {
    text.filter(|value| !value.is_empty())
        .map(|value| value.split(',').map(str::to_owned).collect())
}

// get_user_object with user_id_upsert=False and check_db_only=True: no row is the 404, not a create
async fn lookup_user(
    lookup: &UserLookup,
    user_id: Option<&str>,
) -> Result<LiteLLMUserTable, TeamActivityError> {
    let user_text = user_id.unwrap_or("None");
    let request = UserLookupRequest {
        user_id,
        sso_user_id: None,
        user_email: None,
        user_id_upsert: false,
        check_db_only: Some(true),
    };
    match lookup.get_user_object(request).await {
        Ok(Some(user)) => Ok(user),
        Ok(None) | Err(UserLookupError::NotFound(_)) => Err(TeamActivityError::UserNotFound {
            user_id: user_text.to_owned(),
        }),
        Err(other) => Err(TeamActivityError::internal(&other)),
    }
}

// {t.team_id: {"team_alias": t.team_alias}} for every fetched row, null alias included
#[must_use]
pub fn team_alias_metadata(teams: &[LiteLLMTeamTable]) -> BTreeMap<String, IndexMap<String, Json>> {
    let mut metadata = BTreeMap::new();
    for team in teams {
        let mut fields = IndexMap::new();
        let alias = match team.fields.base.team_alias.as_deref() {
            Some(alias) => Json::Text(alias.to_owned()),
            None => Json::Null,
        };
        fields.insert("team_alias".to_owned(), alias);
        metadata.insert(team.fields.base.team_id.clone(), fields);
    }
    metadata
}

// the non-admin branch: the stored user's teams answer an omitted list and confirm each requested one
async fn user_team_scope(
    lookup: &UserLookup,
    auth: &UserAPIKeyAuth,
    target_teams: Option<Vec<String>>,
) -> Result<Option<Vec<String>>, TeamActivityError> {
    if user_api_key_has_admin_view(auth) {
        return Ok(target_teams);
    }
    let identity = key_identity(auth);
    let user = lookup_user(lookup, identity.user_id.as_deref()).await?;
    let Some(target_teams) = target_teams else {
        return Ok(Some(user.teams));
    };
    for team_id in &target_teams {
        if !user.teams.contains(team_id) {
            return Err(TeamActivityError::TeamMembership {
                team_id: team_id.clone(),
            });
        }
    }
    Ok(Some(target_teams))
}

// full view needs the admin roster or the explicit permission on every fetched team; org-admin
// status is not consulted here, so it adds no scope
async fn restricted_user_keys(
    auth: &UserAPIKeyAuth,
    client: Option<PrismaClient<'_>>,
    target_teams: Option<&[String]>,
    teams: &[LiteLLMTeamTable],
) -> Result<Option<Vec<String>>, TeamActivityError> {
    let has_scope = target_teams.is_some_and(|ids| !ids.is_empty());
    if user_api_key_has_admin_view(auth) || !has_scope || teams.is_empty() {
        return Ok(None);
    }
    let caller = TeamCaller::try_from(auth).map_err(|error| TeamActivityError::Internal {
        message: error.to_string(),
    })?;
    let full_view = teams.iter().all(|team| {
        let base = &team.fields.base;
        is_team_admin(&caller, base)
            || member_has_permission(&caller, base, TEAM_DAILY_ACTIVITY_PERMISSION)
    });
    if full_view {
        return Ok(None);
    }
    let identity = key_identity(auth);
    Ok(Some(
        user_tokens(client, identity.user_id.as_deref()).await?,
    ))
}

// final_api_key_filter: a requested key survives only inside the caller's own list
fn scoped_api_key_filter(
    requested: Option<&str>,
    user_api_keys: Option<Vec<String>>,
) -> Option<ApiKeyFilter> {
    match user_api_keys {
        None => requested.map(|key| ApiKeyFilter::One(key.to_owned())),
        Some(keys) => match requested.filter(|key| !key.is_empty()) {
            Some(key) => Some(if keys.iter().any(|owned| owned == key) {
                ApiKeyFilter::One(key.to_owned())
            } else {
                ApiKeyFilter::Many(Vec::new())
            }),
            None => Some(ApiKeyFilter::Many(keys)),
        },
    }
}

// resolve_team_daily_activity_scope: membership, team aliases, the every-team full-view rule and the key filter
pub async fn resolve_team_daily_activity_scope(
    lookup: &UserLookup,
    auth: &UserAPIKeyAuth,
    client: Option<PrismaClient<'_>>,
    request: TeamScopeRequest<'_>,
) -> Result<TeamDailyActivityScope, TeamActivityError> {
    let exclude_team_ids = split_team_filter(request.exclude_team_ids);
    let team_ids = user_team_scope(lookup, auth, split_team_filter(request.team_ids)).await?;
    let teams = find_teams(client, team_ids.as_deref()).await?;
    let user_api_keys = restricted_user_keys(auth, client, team_ids.as_deref(), &teams).await?;
    Ok(TeamDailyActivityScope {
        api_key_filter: scoped_api_key_filter(request.api_key, user_api_keys),
        team_alias_metadata: team_alias_metadata(&teams),
        team_ids,
        exclude_team_ids,
    })
}
