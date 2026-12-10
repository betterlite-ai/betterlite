use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamFields};
use betterlite_server_base::key_fields::base::KeyRequestBase;
use betterlite_server_base::team_access::caller::TeamCaller;
use jiff::tz::TimeZoneDatabase;

use crate::key_create_caller::CreateCaller;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_management::error::CaughtFailure;
use crate::resource_delegation::ObjectPermissionGrants;
use crate::team_fields::rows::GeneralSettingsMap;

// The collaborators the update checks read, injected as the source injects its proxy globals.
pub struct PatchDeps<'deps> {
    pub caller: &'deps CreateCaller,
    pub auth: &'deps UserAPIKeyAuth,
    pub principal: &'deps Principal,
    pub client: Option<PrismaClient<'deps>>,
    pub checks: &'deps dyn PatchPolicyChecks,
    pub grants: &'deps dyn PermissionGrants,
    pub settings: &'deps GeneralSettingsMap,
    pub reset: &'deps BudgetResetSettings,
    pub clocks: ResetClocks<'deps>,
    pub timezones: &'deps TimeZoneDatabase,
    pub llm_router_present: bool,
}

// The reads and checks other tasks own; every one is a read, never a row write.
#[async_trait]
pub trait PatchPolicyChecks: Send + Sync {
    async fn fresh_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure>;

    async fn fresh_org(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, CaughtFailure>;

    async fn common_access(
        &self,
        caller: &TeamCaller,
        data: &KeyRequestBase,
        user_id: Option<&str>,
    ) -> Result<(), CaughtFailure>;

    async fn team_route(
        &self,
        caller: &TeamCaller,
        key_team_id: Option<&str>,
    ) -> Result<(), CaughtFailure>;

    async fn key_admin_access(
        &self,
        caller: &CreateCaller,
        team_caller: &TeamCaller,
        hashed_token: Option<&str>,
        route: &str,
    ) -> Result<(), CaughtFailure>;

    async fn team_key_limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure>;

    async fn project_key_limits(
        &self,
        project_id: &str,
        request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure>;

    async fn org_key_limits(
        &self,
        organization: &OrganizationTable,
        request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure>;

    async fn org_assignment(
        &self,
        caller_user_id: Option<&str>,
        organization_id: &str,
    ) -> Result<(), CaughtFailure>;

    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
        caller: &TeamCaller,
    ) -> Result<(), CaughtFailure>;

    async fn team_change(
        &self,
        key: &LiteLLMVerificationToken,
        team: &LiteLLMTeamTable,
        caller: &TeamCaller,
    ) -> Result<(), CaughtFailure>;

    fn access_groups(
        &self,
        caller: &TeamCaller,
        team: Option<&LiteLLMTeamTableCachedObj>,
        access_group_ids: Option<&[String]>,
    ) -> Result<(), CaughtFailure>;
}

// B818's three grants: MCP servers, search tools and vector stores.
#[async_trait]
pub trait PermissionGrants: Send + Sync {
    async fn mcp_servers(
        &self,
        permission: &mut JsonData,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
        existing_key_permission: Option<&ObjectPermissionGrants>,
    ) -> Result<(), CaughtFailure>;

    async fn search_tools(
        &self,
        permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure>;

    async fn vector_stores(
        &self,
        permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure>;
}
