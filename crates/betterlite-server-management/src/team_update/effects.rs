use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::TeamRole;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use crate::team_limits::guard::MaxBudgetGuard;
use crate::team_member_budgets::input::MemberBudgetLimits;
use crate::team_request_contracts::update::UpdateTeamRequest;

use super::error::TeamUpdateError;

// The metadata values validate_team_metadata_if_configured receives, owned so the port can await.
pub struct MetadataValidation<'request> {
    pub metadata: &'request JsonData,
    pub existing_metadata: Option<&'request JsonData>,
    pub team_id: &'request str,
    pub team_alias: Option<&'request str>,
    pub user_id: Option<&'request str>,
    pub user_email: Option<&'request str>,
    pub user_role: Option<&'request str>,
    pub settings: &'request TeamFieldsSettings,
}

// The two audit values _create_team_update_audit_log writes, already in their stored strings.
pub struct TeamUpdateAudit<'entry> {
    pub team_id: &'entry str,
    pub before_value: &'entry str,
    pub after_value: &'entry str,
    pub litellm_changed_by: Option<&'entry str>,
    pub caller: &'entry CallerIdentity,
}

// The member budget write's payload, stored row and submitted member fields, which always travel together.
pub struct MemberBudgetWrite<'write> {
    pub updated_kv: &'write mut BTreeMap<String, JsonData>,
    pub existing: &'write LiteLLMTeamTable,
    pub supplied: &'write BTreeSet<String>,
}

// Every database, cache and external effect update_team runs, in the source's order.
#[async_trait]
pub trait TeamUpdateEffects: Send + Sync {
    fn database_connected(&self) -> bool;

    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError>;

    async fn strongest_role(
        &self,
        caller: &TeamCaller,
        team: &TeamBase<String>,
    ) -> Result<Option<TeamRole>, TeamUpdateError>;

    async fn validate_router_weights(
        &self,
        router_settings: &BTreeMap<String, JsonData>,
        team_id: &str,
    ) -> Result<(), TeamUpdateError>;

    async fn validate_metadata(
        &self,
        request: MetadataValidation<'_>,
    ) -> Result<(), TeamUpdateError>;

    async fn destination_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamUpdateError>;

    async fn validate_organization_move(
        &self,
        organization_id: &str,
        existing: &LiteLLMTeamTable,
        user_role: Option<UserRole>,
    ) -> Result<(), TeamUpdateError>;

    async fn check_org_limits(
        &self,
        organization_id: &str,
        request: &UpdateTeamRequest,
    ) -> Result<(), TeamUpdateError>;

    async fn model_budget_ceiling(
        &self,
        request: &UpdateTeamRequest,
        existing_model_max_budget: Option<&BTreeMap<String, JsonData>>,
        caller: &TeamCaller,
    ) -> Result<(), TeamUpdateError>;

    async fn upsert_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
        limits: &MemberBudgetLimits,
    ) -> Result<(), TeamUpdateError>;

    async fn clear_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
    ) -> Result<(), TeamUpdateError>;

    async fn backfill_member_budgets(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), TeamUpdateError>;

    async fn evict_member_caches(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), TeamUpdateError>;

    async fn guard_mcp_grant(
        &self,
        requested_mcp_servers: Option<&[String]>,
        existing_object_permission_id: Option<&str>,
        is_proxy_admin: bool,
    ) -> Result<(), TeamUpdateError>;

    async fn update_object_permission(
        &self,
        updated_kv: &mut BTreeMap<String, JsonData>,
        existing_object_permission_id: Option<&str>,
    ) -> Result<(), TeamUpdateError>;

    fn encrypt_callback_vars(&self, metadata: &mut JsonData) -> Result<(), TeamUpdateError>;

    async fn update_model_aliases(
        &self,
        aliases: Option<&BTreeMap<String, JsonData>>,
        model_id: Option<i64>,
    ) -> Result<Option<i64>, TeamUpdateError>;

    async fn write_team(
        &self,
        team_id: &str,
        data: &BTreeMap<String, JsonData>,
        guard: Option<MaxBudgetGuard>,
        now: DateTime<Utc>,
    ) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError>;

    async fn sync_access_groups(&self, team_id: &str) -> Result<(), TeamUpdateError>;

    async fn refresh_cache(&self, team: &LiteLLMTeamTable) -> Result<(), TeamUpdateError>;

    fn schedule_audit(&self, entry: &TeamUpdateAudit<'_>);
}
