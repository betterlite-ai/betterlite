mod access;
mod error;
mod response;
mod source;

pub use access::{MembershipError, caller_role, validate_membership};
pub use error::TeamInfoError;
pub use response::{
    MemberBudgetSource, TeamAccessGroupModelGrant, TeamBudgetPolicy, TeamInfoMember,
    TeamInfoMembership, TeamInfoResponse, TeamInfoTeamTable,
};
pub use source::postgres::PostgresTeamInfoStore;
pub use source::{
    DATABASE_NOT_CONNECTED, TeamInfoRowError, TeamInfoStore, TeamInfoStoreError, TeamRow, UserRow,
};

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};

use betterlite_auth::model_budget_values::budget_config::BudgetRuntime;
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::spend_reads::{CachedSpend, SpendCache};
use betterlite_auth::model_budget_values::usage_report::build_model_max_budget_usage;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;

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

use crate::team_fields::rows::{GeneralSettingsMap, caller_edit_access};

// Everything the handler knows before the endpoint body runs; the org read and cache stay ports.
pub struct TeamInfoRequest<'request> {
    pub team_id: Option<&'request str>,
    pub key_limit: Option<i64>,
    pub caller: &'request UserAPIKeyAuth,
    pub access: &'request TeamAccess,
    pub general_settings: &'request GeneralSettingsMap,
    pub budget_policy: &'request dyn TeamBudgetPolicy,
    pub runtime: BudgetRuntime<'request>,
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
    let row = match store.team(team_id).await {
        Ok(Some(row)) => row,
        Ok(None) | Err(_) => {
            return Err(TeamInfoError::NotFound {
                team_id: team_id.to_owned(),
            });
        }
    };
    let row = TeamRow::from_value(row)?;
    let caller = TeamCaller::try_from(request.caller)?;
    validate_membership(&caller, &row.team, request.access).await?;
    let access_role = request
        .access
        .strongest_role(&caller, &row.team.fields.base)
        .await?;
    let organization_models = match access_role {
        Some(_) => row.organization_models()?,
        None => None,
    };

    let keys = store.keys(team_id, request.key_limit).await?;
    let memberships = store.memberships(team_id).await?;

    let mut info = TeamInfoTeamTable::new(row.team);
    let default_budget_id = request
        .budget_policy
        .default_budget_id(info.metadata.as_ref())
        .map(str::to_owned);
    let active_default_budget_id = match default_budget_id.as_deref() {
        Some(budget_id) => match store.budget(budget_id).await {
            Ok(Some(budget)) => {
                info.team_member_budget_table = Some(budget);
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
        },
        None => None,
    };

    if let Some(ids) = info.access_group_ids.clone().filter(|ids| !ids.is_empty()) {
        let groups = store.access_groups(&ids).await?;
        info.resolve_access_groups(&ids, &groups);
    }

    let user_ids = info.hydration_ids();
    let users = if user_ids.is_empty() {
        Vec::new()
    } else {
        store.users(&user_ids).await?
    };
    info.hydrate(&users);
    info.organization_models = organization_models;
    info.model_max_budget_usage = build_model_max_budget_usage(
        BudgetScope::Team,
        Some(team_id),
        info.model_max_budget.0.as_ref(),
        usage_cache,
        request.runtime,
    )
    .await?;
    info.caller_edit_access =
        caller_edit_access(access_role.map(caller_role), request.general_settings);

    let team_memberships = memberships
        .into_iter()
        .map(|membership| {
            let budget_source = request
                .budget_policy
                .member_budget_source(membership.budget_id.as_deref(), active_default_budget_id);
            TeamInfoMembership::from_membership(membership, budget_source)
        })
        .collect();

    Ok(TeamInfoResponse {
        team_id: team_id.to_owned(),
        team_info: info,
        keys,
        team_memberships,
    })
}
