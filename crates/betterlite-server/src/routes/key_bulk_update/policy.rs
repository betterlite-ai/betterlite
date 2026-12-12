use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::{
    lookup::{TeamLookup, TeamRequest, TeamSource},
    team::get_team_object,
};
use betterlite_db::{
    auxiliary_repository::repository::PrismaClient,
    budget_permission_rows::JsonData,
    identity_rows::key::LiteLLMVerificationToken,
    mcp::table_access::store::McpTableStore,
    resource_rows::organization::OrganizationTable,
    team_rows::{
        archived::LiteLLMTeamTableCachedObj,
        team::{LiteLLMTeamTable, TeamFields},
    },
};
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_server_base::{key_fields::base::KeyRequestBase, team_access::caller::TeamCaller};
use betterlite_server_management::{
    key_create_caller::CreateCaller,
    key_limit_policy::request::KeyLimitRequest,
    key_management::error::CaughtFailure,
    key_patch_policy::deps::{Grant, PatchPolicyChecks, PermissionGrants},
    key_regenerate::error::{exception, http_error, team_failure},
    resource_delegation::{
        GrantReads, ObjectPermissionGrants,
        gates::{GateError, validate_search_tools, validate_vector_stores},
        server_validation::{KeyServersError, validate_key_servers},
    },
};

pub(super) struct Policy<'deps> {
    pub(super) teams: &'deps TeamLookup,
    pub(super) client: PrismaClient<'deps>,
    pub(super) registry: &'deps SharedRegistry,
    pub(super) rows: &'deps McpTableStore<'deps>,
}

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl PermissionGrants for Policy<'_> {
    async fn mcp_servers(
        &self,
        permission: &mut JsonData,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
        existing_key_permission: Option<&ObjectPermissionGrants>,
    ) -> Result<(), CaughtFailure> {
        let reads = GrantReads {
            client: Some(self.client),
            registry: self.registry,
            rows: Some(self.rows),
            unified: None,
        };
        validate_key_servers(
            Some(permission),
            team,
            reads,
            is_proxy_admin,
            existing_key_permission,
        )
        .await
        .map_err(|error| match error {
            KeyServersError::Denied(denial) => grant_failure(GateError::Denied(denial)),
            KeyServersError::Requested(_)
            | KeyServersError::TeamRead(_)
            | KeyServersError::Resolve(_)
            | KeyServersError::Cleanup(_)
            | KeyServersError::Grandfather(_) => exception(error.to_string()),
        })
    }
    async fn validate_grant(
        &self,
        grant: Grant,
        permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        let outcome = match grant {
            Grant::SearchTools => validate_search_tools(permission, team, is_proxy_admin),
            Grant::VectorStores => validate_vector_stores(permission, team, is_proxy_admin),
        };
        outcome.map_err(grant_failure)
    }
}

#[cfg_attr(test, mutants::skip)]
fn grant_failure(error: GateError) -> CaughtFailure {
    match error {
        GateError::Denied(denial) => http_error(403, denial.detail),
        GateError::Requested(source) => exception(source.to_string()),
    }
}

// B1220 uses only fresh_team from this broader B774 port; reject accidental calls to single-key-only checks.
#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl PatchPolicyChecks for Policy<'_> {
    async fn fresh_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
        get_team_object(
            self.teams,
            TeamRequest {
                team_id,
                source: TeamSource::Writer,
                team_id_upsert: false,
            },
        )
        .await
        .map(Some)
        .map_err(|error| team_failure(&error))
    }
    async fn fresh_org(
        &self,
        _organization_id: &str,
    ) -> Result<Option<OrganizationTable>, CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn common_access(
        &self,
        _caller: &TeamCaller,
        _data: &KeyRequestBase,
        _user_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn team_route(
        &self,
        _caller: &TeamCaller,
        _team: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn key_admin_access(
        &self,
        _caller: &CreateCaller,
        _team_caller: &TeamCaller,
        _token: Option<&str>,
        _route: &str,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn team_key_limits(
        &self,
        _team: &LiteLLMTeamTableCachedObj,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn project_key_limits(
        &self,
        _project_id: &str,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn org_key_limits(
        &self,
        _organization: &OrganizationTable,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn org_assignment(
        &self,
        _user_id: Option<&str>,
        _organization_id: &str,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn end_user_budget(
        &self,
        _requested: Option<&str>,
        _existing: Option<&str>,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    async fn team_change(
        &self,
        _key: &LiteLLMVerificationToken,
        _team: &LiteLLMTeamTable,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
    fn access_groups(
        &self,
        _caller: &TeamCaller,
        _team: Option<&LiteLLMTeamTableCachedObj>,
        _groups: Option<&[String]>,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from("unsupported single-key operation")))
    }
}
