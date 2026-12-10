use super::Fixture;
use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::{
    member::Member,
    team::{LiteLLMTeamTable, TeamBase},
};
use betterlite_server_base::team_access::{access::TeamRole, caller::TeamCaller};
use betterlite_server_management::{
    team_limits::guard::MaxBudgetGuard,
    team_member_budgets::input::MemberBudgetLimits,
    team_request_contracts::update::UpdateTeamRequest,
    team_update::{
        effects::{MemberBudgetWrite, MetadataValidation, TeamUpdateAudit, TeamUpdateEffects},
        error::TeamUpdateError,
    },
};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;

#[async_trait]
#[mutants::skip]
impl TeamUpdateEffects for Fixture {
    fn database_connected(&self) -> bool {
        true
    }

    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
        let raw = JsonData::Object(BTreeMap::from([(
            "team_id".to_owned(),
            JsonData::String(team_id.to_owned()),
        )]));
        LiteLLMTeamTable::try_from(raw)
            .map(Some)
            .map_err(|error| TeamUpdateError::plain(&error.to_string()))
    }

    async fn strongest_role(
        &self,
        _caller: &TeamCaller,
        _team: &TeamBase<String>,
    ) -> Result<Option<TeamRole>, TeamUpdateError> {
        Ok(Some(TeamRole::ProxyAdmin))
    }

    async fn validate_router_weights(
        &self,
        _router_settings: &BTreeMap<String, JsonData>,
        _team_id: &str,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn validate_metadata(
        &self,
        _request: MetadataValidation<'_>,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn destination_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamUpdateError> {
        Ok(false)
    }

    async fn validate_organization_move(
        &self,
        _organization_id: &str,
        _existing: &LiteLLMTeamTable,
        _user_role: Option<UserRole>,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn check_org_limits(
        &self,
        _organization_id: &str,
        _request: &UpdateTeamRequest,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn model_budget_ceiling(
        &self,
        _request: &UpdateTeamRequest,
        _existing_model_max_budget: Option<&BTreeMap<String, JsonData>>,
        _caller: &TeamCaller,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn upsert_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
        limits: &MemberBudgetLimits,
    ) -> Result<(), TeamUpdateError> {
        self.persist_budget(
            &write.existing.fields.base.team_id,
            limits.team_member_budget,
        )
        .await?;
        Ok(())
    }

    async fn clear_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
    ) -> Result<(), TeamUpdateError> {
        self.persist_budget(&write.existing.fields.base.team_id, None)
            .await?;
        Ok(())
    }

    async fn backfill_member_budgets(
        &self,
        _team_id: &str,
        _roster: &[Member],
        _budget_id: &str,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn evict_member_caches(
        &self,
        _team_id: &str,
        _user_ids: &[String],
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn guard_mcp_grant(
        &self,
        _requested_mcp_servers: Option<&[String]>,
        _existing_object_permission_id: Option<&str>,
        _is_proxy_admin: bool,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn update_object_permission(
        &self,
        _updated_kv: &mut BTreeMap<String, JsonData>,
        _existing_object_permission_id: Option<&str>,
    ) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    fn encrypt_callback_vars(&self, _metadata: &mut JsonData) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn update_model_aliases(
        &self,
        _aliases: Option<&BTreeMap<String, JsonData>>,
        _model_id: Option<i64>,
    ) -> Result<Option<i64>, TeamUpdateError> {
        Ok(None)
    }

    async fn write_team(
        &self,
        team_id: &str,
        _data: &BTreeMap<String, JsonData>,
        _guard: Option<MaxBudgetGuard>,
        _now: DateTime<Utc>,
    ) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
        self.find_team(team_id).await
    }

    async fn sync_access_groups(&self, _team_id: &str) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    async fn refresh_cache(&self, _team: &LiteLLMTeamTable) -> Result<(), TeamUpdateError> {
        Ok(())
    }

    fn schedule_audit(&self, _entry: &TeamUpdateAudit<'_>) {}
}
