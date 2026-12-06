pub mod access;
pub mod error;
pub mod response;
pub mod source;

mod tests;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error as StdError;
use std::future::{Future, ready};

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::spend_reads::error::SpendReadError;
use betterlite_auth::model_budget_values::spend_reads::{CachedSpend, SpendCache};
use betterlite_auth::model_budget_values::usage_report::{
    ModelBudgetUsage, build_model_max_budget_usage,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::access::{TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;

use self::access::{caller_role, validate_membership};
use self::error::TeamInfoError;
use self::response::table::TeamInfoTeamTable;
use self::response::{TeamBudgetPolicy, TeamInfoMembership, TeamInfoResponse};
use self::source::{TeamInfoStore, TeamRow};
use crate::team_fields::rows::{GeneralSettingsMap, caller_edit_access};

// The route reads no model-budget counter until the limiter's dual cache is wired to it.
pub struct NoSpendCache;

impl SpendCache for NoSpendCache {
    type Error = Infallible;

    fn redis_batch_get(
        &self,
        _keys: &[String],
    ) -> impl Future<Output = Result<Option<BTreeMap<String, CachedSpend>>, Infallible>> + Send
    {
        ready(Ok(None))
    }

    fn memory_batch_get(
        &self,
        _keys: &[String],
    ) -> impl Future<Output = Option<Vec<Option<CachedSpend>>>> + Send {
        ready(None)
    }
}

// Everything the handler knows before the endpoint body runs; the org read and cache stay ports.
#[derive(Clone, Copy)]
pub struct TeamInfoRequest<'request> {
    pub team_id: Option<&'request str>,
    pub key_limit: Option<i64>,
    pub caller: &'request UserAPIKeyAuth,
    pub access: &'request TeamAccess,
    pub general_settings: &'request GeneralSettingsMap,
    pub budget_policy: &'request dyn TeamBudgetPolicy,
    pub runtime: BudgetRuntime<'request>,
}

// The team row once the caller may see it, with the parent organization projection kept beside it.
struct AuthorizedTeam {
    team: LiteLLMTeamTable,
    access_role: Option<TeamRole>,
    organization_models: Option<Vec<String>>,
}

// team_info: the endpoint body between the database check and the outer except's mapping.
pub async fn team_info<Store, Cache>(
    request: TeamInfoRequest<'_>,
    database: Option<&Store>,
    usage_cache: Option<&Cache>,
) -> Result<TeamInfoResponse, TeamInfoError<Cache::Error>>
where
    Store: TeamInfoStore + ?Sized,
    Cache: SpendCache + Sync,
{
    let Some(store) = database else {
        return Err(TeamInfoError::DatabaseNotConnected);
    };
    let Some(team_id) = request.team_id else {
        return Err(TeamInfoError::MissingTeamId);
    };
    let authorized = authorize::<_, Cache::Error>(&request, store, team_id).await?;
    let keys = store.keys(team_id, request.key_limit).await?;
    let memberships = store.memberships(team_id).await?;
    let mut info = TeamInfoTeamTable::new(authorized.team);
    let active_budget = attach_default_budget(&request, store, &mut info).await;
    attach_access_groups::<_, Cache::Error>(store, &mut info).await?;
    hydrate_members::<_, Cache::Error>(store, &mut info).await?;
    info.extra.organization_models = authorized.organization_models;
    info.extra.model_max_budget_usage =
        attach_model_usage(&request, team_id, &info, usage_cache).await?;
    info.extra.caller_edit_access = caller_edit_access(
        authorized.access_role.map(caller_role),
        request.general_settings,
    );
    let team_memberships = annotated_memberships(memberships, &request, active_budget.as_deref());
    Ok(TeamInfoResponse {
        team_id: team_id.to_owned(),
        team_info: info,
        keys,
        team_memberships,
    })
}

// The lookup and permission steps: a missing row and a lookup exception are both the 404, while a
// row that cannot be decoded reaches the outer except's 400.
async fn authorize<Store, CacheError>(
    request: &TeamInfoRequest<'_>,
    store: &Store,
    team_id: &str,
) -> Result<AuthorizedTeam, TeamInfoError<CacheError>>
where
    Store: TeamInfoStore + ?Sized,
    CacheError: StdError + 'static,
{
    let Ok(Some(row)) = store.team(team_id).await else {
        return Err(TeamInfoError::NotFound {
            team_id: team_id.to_owned(),
        });
    };
    let team = TeamRow::from_value(row)?;
    let caller = TeamCaller::try_from(request.caller)?;
    validate_membership(&caller, &team.team, request.access).await?;
    let access_role = request
        .access
        .strongest_role(&caller, &team.team.fields.base)
        .await?;
    let organization_models = match access_role {
        Some(_) => team.organization_models()?,
        None => None,
    };
    Ok(AuthorizedTeam {
        team: team.team,
        access_role,
        organization_models,
    })
}

// _add_team_member_budget_table: a failed budget read is logged and dropped, not raised.
async fn attach_default_budget<Store>(
    request: &TeamInfoRequest<'_>,
    store: &Store,
    info: &mut TeamInfoTeamTable,
) -> Option<String>
where
    Store: TeamInfoStore + ?Sized,
{
    let budget_id = request
        .budget_policy
        .default_budget_id(info.base.metadata.as_ref())
        .map(str::to_owned)?;
    match store.budget(&budget_id).await {
        Ok(Some(budget)) => {
            info.extra.team_member_budget_table = Some(budget);
            Some(budget_id)
        }
        Ok(None) => None,
        Err(error) => {
            tracing::info!(
                error = %error,
                budget_id = %budget_id,
                "Team member budget table not found"
            );
            None
        }
    }
}

async fn attach_access_groups<Store, CacheError>(
    store: &Store,
    info: &mut TeamInfoTeamTable,
) -> Result<(), TeamInfoError<CacheError>>
where
    Store: TeamInfoStore + ?Sized,
    CacheError: StdError + 'static,
{
    let Some(ids) = info
        .base
        .access_group_ids
        .clone()
        .filter(|ids| !ids.is_empty())
    else {
        return Ok(());
    };
    let groups = store.access_groups(&ids).await?;
    info.resolve_access_groups(&ids, &groups);
    Ok(())
}

// _hydrate_member_user_details: one user query for the sorted unique ids, skipped for a roster of emails.
async fn hydrate_members<Store, CacheError>(
    store: &Store,
    info: &mut TeamInfoTeamTable,
) -> Result<(), TeamInfoError<CacheError>>
where
    Store: TeamInfoStore + ?Sized,
    CacheError: StdError + 'static,
{
    let user_ids = info.hydration_ids();
    let users = if user_ids.is_empty() {
        Vec::new()
    } else {
        store.users(&user_ids).await?
    };
    info.hydrate(&users);
    Ok(())
}

async fn attach_model_usage<Cache>(
    request: &TeamInfoRequest<'_>,
    team_id: &str,
    info: &TeamInfoTeamTable,
    usage_cache: Option<&Cache>,
) -> Result<BTreeMap<String, ModelBudgetUsage>, SpendReadError<Cache::Error>>
where
    Cache: SpendCache + Sync,
{
    build_model_max_budget_usage(
        BudgetScope::Team,
        Some(team_id),
        info.extra.model_max_budget.0.as_ref(),
        usage_cache,
        request.runtime,
    )
    .await
}

// Each membership's budget_source reads the one active default budget found before it.
fn annotated_memberships(
    memberships: Vec<LiteLLMTeamMembership>,
    request: &TeamInfoRequest<'_>,
    active_budget: Option<&str>,
) -> Vec<TeamInfoMembership> {
    memberships
        .into_iter()
        .map(|membership| {
            let budget_source = request
                .budget_policy
                .member_budget_source(membership.budget_id.as_deref(), active_budget);
            TeamInfoMembership::from_membership(membership, budget_source)
        })
        .collect()
}
