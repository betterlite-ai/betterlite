use betterlite_auth::user_roles::UserRole;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use crate::key_query_plan::KeyQueryPlanError;
use crate::key_query_plan::filters::{KeyFilters, TextMatching};
use crate::key_query_plan::list::list_keys_with;
use crate::key_query_plan::plan::KeyListQuery;
use crate::key_query_plan::response::KeyListResponseObject;
use crate::key_query_plan::sort::SortError;
use crate::key_query_plan::source::KeyListSource;
use crate::key_query_plan::status::VALID_EXPIRES_FILTER_VALUES;

use super::error::{http_exception, scope_exception};
use super::query::KeyListParams;
use super::scope::{KeyListScope, ScopeSelectors};

pub const VALID_STATUS_FILTER_VALUES: [&str; 4] = ["active", "expired", "revoked", "deleted"];

// what the two team flags reached, absent when the flag that needs it is off
#[derive(Default)]
struct ReachedTeams {
    member: Option<Vec<String>>,
    admin: Option<Vec<String>>,
}

// GET /key/list: the route-local try body, in LiteLLM's order
pub async fn run_list<S, C>(
    source: Option<&S>,
    scope: &C,
    caller: &TeamCaller,
    params: KeyListParams,
    now: DateTime<Utc>,
) -> Result<KeyListResponseObject, Box<ProxyException>>
where
    S: KeyListSource + Sync,
    C: KeyListScope + Sync,
{
    // prisma_client is checked before every filter, so a missing database outranks an invalid status
    let Some(key_source) = source else {
        return Err(Box::new(http_exception(
            String::from("Authentication Error, Database not connected"),
            500,
        )));
    };
    validate_filters(&params)?;
    let selectors = ScopeSelectors {
        user_id: params.user_id.as_deref(),
        team_id: params.team_id.as_deref(),
        organization_id: params.organization_id.as_deref(),
        key_alias: params.key_alias.as_deref(),
        key_hash: params.key_hash.as_deref(),
    };
    let user = scope.validate(&selectors).await.map_err(scope_exception)?;
    let teams = collect_team_ids(scope, &params, user.as_ref()).await?;
    let is_proxy_admin = matches!(
        caller.user_role,
        Some(UserRole::ProxyAdmin | UserRole::ProxyAdminViewer)
    );
    let filters = build_filters(&params, caller, is_proxy_admin, teams);
    let query = KeyListQuery {
        now,
        page: params.page,
        size: params.size,
        filters,
        sort_by: params.sort_by,
        sort_order: params.sort_order,
        expand: params.expand,
        return_full_object: params.return_full_object.0,
    };
    match list_keys_with(key_source, &query).await {
        Ok(response) => Ok(response),
        Err(error) => Err(Box::new(query_error(&error))),
    }
}

// the status and expires checks run before validate_key_list_check sees the caller
fn validate_filters(params: &KeyListParams) -> Result<(), Box<ProxyException>> {
    if let Some(status) = params.status.as_deref()
        && !VALID_STATUS_FILTER_VALUES.contains(&status)
    {
        return Err(Box::new(http_exception(
            String::from(
                "Invalid status value. Supported: 'active', 'expired', 'revoked', 'deleted'.",
            ),
            400,
        )));
    }
    if let Some(expires) = params.expires.as_deref()
        && !VALID_EXPIRES_FILTER_VALUES.contains(&expires)
    {
        return Err(Box::new(http_exception(
            String::from("Invalid expires value. Supported: 'active', 'expired'."),
            400,
        )));
    }
    Ok(())
}

// _fetch_user_team_objects is called once, and only when one of the two team flags is set
async fn collect_team_ids<C>(
    scope: &C,
    params: &KeyListParams,
    user: Option<&C::User>,
) -> Result<ReachedTeams, Box<ProxyException>>
where
    C: KeyListScope + Sync,
{
    if !params.include_team_keys.0 && !params.include_created_by_keys.0 {
        return Ok(ReachedTeams::default());
    }
    let teams = scope.team_objects(user).await.map_err(scope_exception)?;
    let member = Some(scope.member_team_ids(&teams));
    if !params.include_team_keys.0 {
        return Ok(ReachedTeams {
            member,
            admin: None,
        });
    }
    let mut admin = scope.admin_team_ids(&teams);
    let permitted = scope.list_permission_team_ids(&teams);
    // the union is a set in LiteLLM, so every id appears once and no order is promised
    if !permitted.is_empty() {
        for team_id in permitted {
            if !admin.contains(&team_id) {
                admin.push(team_id);
            }
        }
    }
    Ok(ReachedTeams {
        member,
        admin: Some(admin),
    })
}

fn build_filters(
    params: &KeyListParams,
    caller: &TeamCaller,
    is_proxy_admin: bool,
    teams: ReachedTeams,
) -> KeyFilters {
    let user_requested = params
        .user_id
        .as_deref()
        .is_some_and(|text| !text.is_empty());
    let user_id = if is_proxy_admin || user_requested {
        params.user_id.clone()
    } else {
        caller.user_id.clone()
    };
    let user_matching = if params.substring_matching.0 && is_proxy_admin {
        TextMatching::Substring
    } else {
        TextMatching::Exact
    };
    let key_alias_matching = if params.substring_matching.0 {
        TextMatching::Substring
    } else {
        TextMatching::Exact
    };
    KeyFilters {
        user_id,
        team_id: params.team_id.clone(),
        organization_id: params.organization_id.clone(),
        key_alias: params.key_alias.clone(),
        key_hash: params.key_hash.clone(),
        admin_team_ids: teams.admin,
        member_team_ids: teams.member,
        include_created_by_keys: params.include_created_by_keys.0,
        project_id: params.project_id.clone(),
        access_group_id: params.access_group_id.clone(),
        agent_id: params.agent_id.clone(),
        user_matching,
        key_alias_matching,
        expires_filter: params.expires.clone(),
        search: params.search.clone(),
        status_filter: params.status.clone(),
        exclude_team_id: None,
    }
}

// _list_key_helper's own failures: a sort rejection is an HTTPException, everything else a raw exception
fn query_error(error: &KeyQueryPlanError) -> ProxyException {
    if let KeyQueryPlanError::Sort(sort) = error {
        return http_exception(sort.to_string(), SortError::STATUS_CODE);
    }
    http_exception(format!("Authentication Error, {error}"), 500)
}
