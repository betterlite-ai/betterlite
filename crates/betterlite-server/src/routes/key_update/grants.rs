use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_server_management::key_management::error::{CaughtFailure, DetailValue};
use betterlite_server_management::key_patch_policy::deps::{Grant, PermissionGrants};
use betterlite_server_management::resource_delegation::denial::Denial;
use betterlite_server_management::resource_delegation::gates::{
    GateError, validate_search_tools, validate_vector_stores,
};
use betterlite_server_management::resource_delegation::server_validation::{
    KeyServersError, validate_key_servers,
};
use betterlite_server_management::resource_delegation::{GrantReads, ObjectPermissionGrants};

use super::checks::Checks;
use super::support::failure;

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl PermissionGrants for Checks<'_> {
    async fn mcp_servers(
        &self,
        permission: &mut JsonData,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
        existing_key_permission: Option<&ObjectPermissionGrants>,
    ) -> Result<(), CaughtFailure> {
        let reads = GrantReads {
            client: self.prisma,
            registry: self.registry,
            rows: self.mcp_rows,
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
        .map_err(|error| servers_failure(&error))
    }

    async fn validate_grant(
        &self,
        grant: Grant,
        permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        match grant {
            Grant::SearchTools => validate_search_tools(permission, team, is_proxy_admin)
                .map_err(|error| gate_failure(&error)),
            Grant::VectorStores => validate_vector_stores(permission, team, is_proxy_admin)
                .map_err(|error| gate_failure(&error)),
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn servers_failure<RowError>(error: &KeyServersError<RowError>) -> CaughtFailure
where
    RowError: StdError + Send + Sync + 'static,
{
    match error {
        KeyServersError::Denied(denial) => denied(denial),
        KeyServersError::Requested(_)
        | KeyServersError::TeamRead(_)
        | KeyServersError::Resolve(_)
        | KeyServersError::Cleanup(_)
        | KeyServersError::Grandfather(_) => failure(error.to_string()),
    }
}

#[cfg_attr(test, mutants::skip)]
fn gate_failure(error: &GateError) -> CaughtFailure {
    match error {
        GateError::Denied(denial) => denied(denial),
        GateError::Requested(other) => failure(other.to_string()),
    }
}

#[cfg_attr(test, mutants::skip)]
fn denied(denial: &Denial) -> CaughtFailure {
    CaughtFailure::Http {
        status: Denial::STATUS_CODE,
        detail: DetailValue::Error(denial.detail.clone()),
    }
}
