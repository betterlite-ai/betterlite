use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamFields};
use betterlite_server_base::key_fields::base::KeyRequestBase;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::key_create_caller::CreateCaller;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::error::{exception, http_error};
use crate::resource_delegation::ObjectPermissionGrants;
use crate::resource_delegation::gates::{GateError, validate_search_tools, validate_vector_stores};

use crate::key_patch_policy::deps::{Grant, PatchPolicyChecks, PermissionGrants};

pub(crate) struct Grants;

#[async_trait]
impl PatchPolicyChecks for Grants {
    async fn fresh_team(
        &self,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
        Ok(None)
    }
    async fn fresh_org(
        &self,
        _organization_id: &str,
    ) -> Result<Option<OrganizationTable>, CaughtFailure> {
        panic!("bulk executor does not call fresh_org")
    }
    async fn common_access(
        &self,
        _caller: &TeamCaller,
        _data: &KeyRequestBase,
        _user_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call common_access")
    }
    async fn team_route(
        &self,
        _caller: &TeamCaller,
        _key_team_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call team_route")
    }
    async fn key_admin_access(
        &self,
        _caller: &CreateCaller,
        _team_caller: &TeamCaller,
        _hashed_token: Option<&str>,
        _route: &str,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call key_admin_access")
    }
    async fn team_key_limits(
        &self,
        _team: &LiteLLMTeamTableCachedObj,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call team_key_limits")
    }
    async fn project_key_limits(
        &self,
        _project_id: &str,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call project_key_limits")
    }
    async fn org_key_limits(
        &self,
        _organization: &OrganizationTable,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call org_key_limits")
    }
    async fn org_assignment(
        &self,
        _caller_user_id: Option<&str>,
        _organization_id: &str,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call org_assignment")
    }
    async fn end_user_budget(
        &self,
        _requested: Option<&str>,
        _existing: Option<&str>,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call end_user_budget")
    }
    async fn team_change(
        &self,
        _key: &LiteLLMVerificationToken,
        _team: &LiteLLMTeamTable,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        panic!("bulk executor does not call team_change")
    }
    fn access_groups(
        &self,
        _caller: &TeamCaller,
        _team: Option<&LiteLLMTeamTableCachedObj>,
        _access_group_ids: Option<&[String]>,
    ) -> Result<(), CaughtFailure> {
        Err(exception(String::from(
            "bulk executor does not call access_groups",
        )))
    }
}

#[async_trait]
impl PermissionGrants for Grants {
    async fn mcp_servers(
        &self,
        _permission: &mut JsonData,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
        _existing_key_permission: Option<&ObjectPermissionGrants>,
    ) -> Result<(), CaughtFailure> {
        Ok(())
    }
    async fn validate_grant(
        &self,
        grant: Grant,
        permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        let checked = match grant {
            Grant::SearchTools => validate_search_tools(permission, team, is_proxy_admin),
            Grant::VectorStores => validate_vector_stores(permission, team, is_proxy_admin),
        };
        checked.map_err(|error| match error {
            GateError::Denied(denial) => http_error(403, denial.detail),
            GateError::Requested(source) => exception(source.to_string()),
        })
    }
}
