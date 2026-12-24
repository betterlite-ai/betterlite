use crate::state::ServerState;
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_model_patterns::view::ModelAccessView;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_models::catalog::ModelCatalog;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_server_base::audit_events::callbacks::AuditTaskSpawner;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_base::team_access::access::{TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::organization_members::service::{MemberCaller, MemberDefaults};
use betterlite_server_management::team_limits::guard::MaxBudgetGuard;
use betterlite_server_management::team_member_budgets::input::MemberBudgetLimits;
use betterlite_server_management::team_request_contracts::update::UpdateTeamRequest;
use betterlite_server_management::team_update::effects::{
    MemberBudgetWrite, MetadataValidation, TeamUpdateAudit, TeamUpdateEffects,
};
use betterlite_server_management::team_update::error::TeamUpdateError;
use betterlite_server_spend::budget_api::caller::Caller as BudgetCaller;
use betterlite_server_spend::budget_api::store::BudgetStore;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

mod db;
mod membership;
mod org;
mod persist;

// The collaborators every effect reads, all borrowed from the booted server for one request.
pub(super) struct UpdateEffects<'state> {
    pub(super) server: &'state ServerState,
    pub(super) stores: Option<&'state RoutedStores>,
    pub(super) access: Option<&'state TeamAccess>,
    pub(super) view: &'state dyn ModelAccessView,
    pub(super) global_model_aliases: &'state BTreeMap<String, String>,
    pub(super) catalog: &'state ModelCatalog,
    pub(super) router_configured: bool,
    pub(super) member_defaults: &'state MemberDefaults,
    pub(super) member_caller: &'state MemberCaller,
    pub(super) invalidation: Option<&'state AuthInvalidation>,
    pub(super) inflight: &'state MembershipInflight<()>,
    pub(super) audit: Option<&'state Arc<AuditEventSink>>,
    pub(super) audit_spawner: &'state Arc<dyn AuditTaskSpawner>,
    pub(super) cipher: &'state CipherSettings,
    pub(super) budget: Option<&'state dyn BudgetStore>,
    pub(super) budget_caller: &'state BudgetCaller,
    pub(super) reset: &'state BudgetResetSettings,
    pub(super) zones: &'state TimeZoneDatabase,
    pub(super) user_id: Option<&'state str>,
}

#[cfg_attr(test, mutants::skip)]
impl<'state> UpdateEffects<'state> {
    const fn budget_writes(&self) -> persist::BudgetWrites<'state> {
        persist::BudgetWrites {
            store: self.budget,
            caller: self.budget_caller,
            reset: self.reset,
            zones: self.zones,
        }
    }
}

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl TeamUpdateEffects for UpdateEffects<'_> {
    fn database_connected(&self) -> bool {
        self.stores.is_some()
    }

    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
        db::find_team(self.stores, team_id).await
    }

    async fn strongest_role(
        &self,
        caller: &TeamCaller,
        team: &TeamBase<String>,
    ) -> Result<Option<TeamRole>, TeamUpdateError> {
        db::strongest_role(self.access, caller, team).await
    }

    async fn validate_router_weights(
        &self,
        router_settings: &BTreeMap<String, JsonData>,
        team_id: &str,
    ) -> Result<(), TeamUpdateError> {
        db::validate_router_weights(self.stores, team_id, router_settings, self.server).await
    }

    async fn validate_metadata(
        &self,
        request: MetadataValidation<'_>,
    ) -> Result<(), TeamUpdateError> {
        db::validate_metadata(request).await
    }

    async fn destination_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamUpdateError> {
        db::destination_org_admin(self.access, user_id, organization_id).await
    }

    async fn validate_organization_move(
        &self,
        organization_id: &str,
        existing: &LiteLLMTeamTable,
        user_role: Option<UserRole>,
    ) -> Result<(), TeamUpdateError> {
        org::validate_organization_move(organization_id, existing, user_role, self).await
    }

    async fn check_org_limits(
        &self,
        organization_id: &str,
        request: &UpdateTeamRequest,
    ) -> Result<(), TeamUpdateError> {
        org::check_org_limits(organization_id, request, self.stores).await
    }

    async fn model_budget_ceiling(
        &self,
        request: &UpdateTeamRequest,
        existing_model_max_budget: Option<&BTreeMap<String, JsonData>>,
        caller: &TeamCaller,
    ) -> Result<(), TeamUpdateError> {
        org::model_budget_ceiling(request, existing_model_max_budget, caller, self.zones)
    }

    async fn upsert_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
        limits: &MemberBudgetLimits,
    ) -> Result<(), TeamUpdateError> {
        persist::upsert_member_budget(write, limits, &self.budget_writes()).await
    }

    async fn clear_member_budget(
        &self,
        write: MemberBudgetWrite<'_>,
    ) -> Result<(), TeamUpdateError> {
        persist::clear_member_budget(write, &self.budget_writes()).await
    }

    async fn backfill_member_budgets(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), TeamUpdateError> {
        membership::backfill_member_budgets(
            team_id,
            roster,
            budget_id,
            self.stores.map(|stores| &stores.writer),
        )
        .await
    }

    async fn evict_member_caches(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), TeamUpdateError> {
        org::evict_member_caches(team_id, user_ids, self.invalidation, self.inflight).await
    }

    async fn guard_mcp_grant(
        &self,
        requested_mcp_servers: Option<&[String]>,
        existing_object_permission_id: Option<&str>,
        is_proxy_admin: bool,
    ) -> Result<(), TeamUpdateError> {
        org::guard_mcp_grant(
            requested_mcp_servers,
            existing_object_permission_id,
            is_proxy_admin,
            self.stores,
        )
        .await
    }

    async fn update_object_permission(
        &self,
        updated_kv: &mut BTreeMap<String, JsonData>,
        existing_object_permission_id: Option<&str>,
    ) -> Result<(), TeamUpdateError> {
        org::update_object_permission(updated_kv, existing_object_permission_id, self.stores).await
    }

    fn encrypt_callback_vars(&self, metadata: &mut JsonData) -> Result<(), TeamUpdateError> {
        db::encrypt_callback_vars(self.cipher, metadata)
    }

    async fn update_model_aliases(
        &self,
        aliases: Option<&BTreeMap<String, JsonData>>,
        model_id: Option<i64>,
    ) -> Result<Option<i64>, TeamUpdateError> {
        persist::update_model_aliases(
            aliases,
            model_id,
            self.user_id,
            self.stores.map(|stores| &stores.writer),
        )
        .await
    }

    async fn write_team(
        &self,
        team_id: &str,
        data: &BTreeMap<String, JsonData>,
        guard: Option<MaxBudgetGuard>,
        now: DateTime<Utc>,
    ) -> Result<Option<LiteLLMTeamTable>, TeamUpdateError> {
        persist::write_team(
            team_id,
            data,
            guard,
            now,
            self.stores.map(|stores| &stores.writer),
        )
        .await
    }

    async fn sync_access_groups(&self, team_id: &str) -> Result<(), TeamUpdateError> {
        persist::sync_access_groups(
            team_id,
            self.stores.map(|stores| &stores.writer),
            self.invalidation,
        )
        .await
    }

    async fn refresh_cache(&self, team: &LiteLLMTeamTable) -> Result<(), TeamUpdateError> {
        org::refresh_cache(team, self.invalidation).await
    }

    fn schedule_audit(&self, entry: &TeamUpdateAudit<'_>) {
        persist::schedule_audit(entry, self.audit, self.audit_spawner);
    }
}
