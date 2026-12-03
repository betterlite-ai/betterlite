use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::agent_access_groups::reads::AccessGroupReads;
use betterlite_auth::agent_policy::admission::managed_agent_policy;
use betterlite_auth::auth_cache::copy::copy_for_cache;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::auth_tenant_budgets::error::TenantBudgetError;
use betterlite_auth::auth_tenant_budgets::organization::max_budget_check;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::source_auth::{scoped_source_auth, source_identity};
use betterlite_auth::team_budget_admission::error::TeamBudgetError;
use betterlite_auth::team_budget_admission::hard::team_max_budget_check;
use betterlite_auth::team_budget_admission::sources::Membership;
use betterlite_auth::team_budget_admission::{TeamAdmission, TeamRequest as BudgetRequest};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_mcp::access::{AccessReadError, AccessReads, BudgetState, SourceTeam};
use betterlite_mcp::auth::object_permission_hydration::grants::key_or_team_declares_toolsets;
use betterlite_mcp::auth::object_permission_hydration::reads::ObjectPermissionReads;
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use std::collections::BTreeMap;
mod tests;

pub struct LiveAccessReads<'deps, Permissions, Groups> {
    pub teams: &'deps TeamLookup,
    pub team_budget: &'deps TeamAdmission<'deps>,
    pub org_budget: &'deps TenantAdmission<'deps>,
    pub organizations: Option<&'deps OrgLookup>,
    pub permissions: Permissions,
    pub managed_ceilings: AgentAccessGroups<Groups>,
}

impl<Permissions: ObjectPermissionReads, Groups: AccessGroupReads + Send> AccessReads
    for LiveAccessReads<'_, Permissions, Groups>
{
    fn has_database(&self) -> bool {
        self.teams.database.is_some()
    }
    async fn team(
        &self,
        team_id: &str,
        fresh: bool,
    ) -> Result<Option<SourceTeam>, AccessReadError> {
        let request = TeamRequest {
            team_id,
            source: if fresh {
                TeamSource::Writer
            } else {
                TeamSource::CacheThenDatabase
            },
            team_id_upsert: false,
        };
        team_row(get_team_object(self.teams, request).await)?
            .map(map_team)
            .transpose()
    }
    async fn team_budget_state(
        &self,
        team_id: &str,
        org_id: Option<&str>,
        auth: &UserAPIKeyAuth,
    ) -> Result<BudgetState, AccessReadError> {
        let request = TeamRequest {
            team_id,
            source: if source_identity(auth).requires_fresh_policy {
                TeamSource::Writer
            } else {
                TeamSource::CacheThenDatabase
            },
            team_id_upsert: false,
        };
        let Some(team) = team_row(get_team_object(self.teams, request).await)? else {
            return Ok(BudgetState::Failed("source team disappeared".to_owned()));
        };
        let mut source = scoped_source_auth(auth, Some(team_id), org_id, false);
        let budget_request = BudgetRequest {
            team: Some(&team),
            token: Some(&source),
            user_email: None,
            model: &RequestedModels::None,
            membership: Membership::Unloaded,
        };
        let state = team_budget(team_max_budget_check(self.team_budget, &budget_request).await);
        if state != BudgetState::Ok {
            return Ok(state);
        }
        Ok(org_budget(
            max_budget_check(
                Some(&mut source),
                Some(&team),
                self.organizations,
                self.org_budget,
            )
            .await,
        ))
    }
    async fn key_declares_mcp_scope(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<bool, AccessReadError> {
        let record = auth
            .map(|caller| McpAuth::from_auth(&copy_for_cache(caller)))
            .transpose()
            .map_err(|error| AccessReadError::Failed(error.to_string()))?;
        Ok(record
            .and_then(|key| key.object_permission)
            .is_some_and(|permission| permission.mcp_servers.0.is_some()))
    }
    async fn key_or_team_declares_toolsets(
        &self,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<bool, AccessReadError> {
        let record = auth
            .map(|caller| McpAuth::from_auth(&copy_for_cache(caller)))
            .transpose()
            .map_err(|error| AccessReadError::Failed(error.to_string()))?;
        Ok(key_or_team_declares_toolsets(&self.permissions, record.as_ref()).await)
    }
    async fn managed_agent_ceilings(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<Vec<Vec<String>>, AccessReadError> {
        let ids = managed_agent_policy(Some(auth))
            .and_then(|policy| policy.access_group_ids.as_deref())
            .unwrap_or_default();
        let ceilings = self
            .managed_ceilings
            .resolve_managed_agent_ceilings(ids)
            .await
            .map_err(|error| AccessReadError::Failed(error.to_string()))?;
        Ok(ceilings
            .into_iter()
            .map(|ceiling| ceiling.mcp_server_ids.into_iter().collect())
            .collect())
    }
}

fn team_row(
    result: Result<LiteLLMTeamTableCachedObj, TeamLookupError>,
) -> Result<Option<LiteLLMTeamTable>, AccessReadError> {
    match result {
        Ok(row) => Ok(Some(row.team)),
        Err(TeamLookupError::TeamNotFound { .. }) => Ok(None),
        Err(error) => Err(AccessReadError::Failed(error.to_string())),
    }
}

fn map_team(team: LiteLLMTeamTable) -> Result<SourceTeam, AccessReadError> {
    let base = team.fields.base;
    let limits = base
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("mcp_rpm_limit"));
    let mut rpm = BTreeMap::new();
    if let Some(JsonData::Object(entries)) = limits {
        for (name, value) in entries {
            let JsonData::Number(number) = value else {
                return Err(AccessReadError::Failed(
                    "mcp_rpm_limit must contain integers".to_owned(),
                ));
            };
            let limit = number.as_i64().ok_or_else(|| {
                AccessReadError::Failed("mcp_rpm_limit must contain integers".to_owned())
            })?;
            rpm.insert(name.clone(), limit);
        }
    }
    Ok(SourceTeam {
        team_id: base.team_id,
        organization_id: base.organization_id,
        member_user_ids: base
            .members_with_roles
            .into_iter()
            .filter_map(|member| member.base.user_id)
            .collect(),
        metadata_mcp_rpm_limit: (!rpm.is_empty()).then_some(rpm),
    })
}

fn team_budget(result: Result<(), TeamBudgetError>) -> BudgetState {
    match result {
        Ok(()) => BudgetState::Ok,
        Err(TeamBudgetError::Denied(_)) => BudgetState::Exceeded,
        Err(error) => BudgetState::Failed(error.to_string()),
    }
}
fn org_budget(result: Result<(), TenantBudgetError>) -> BudgetState {
    match result {
        Ok(()) => BudgetState::Ok,
        Err(TenantBudgetError::Denied(_)) => BudgetState::Exceeded,
        Err(error) => BudgetState::Failed(error.to_string()),
    }
}
