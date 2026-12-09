use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_mcp::registry::servers::SharedRegistry;

use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::resource_delegation::GrantReads;
use crate::resource_delegation::denial::Denial;
use crate::resource_delegation::gates::{GateError, validate_search_tools, validate_vector_stores};
use crate::resource_delegation::server_validation::{KeyServersError, validate_key_servers};

use super::error::exception;
use super::ports::{GrantContext, ResourceGrants};

// B818's three grant gates over the writer, the in-process MCP registry and the team grant rows
pub struct ServerResourceGrants<'deps> {
    pub client: Option<PrismaClient<'deps>>,
    pub registry: &'deps SharedRegistry,
    pub rows: Option<&'deps McpTableStore<'deps>>,
}

#[async_trait]
impl ResourceGrants for ServerResourceGrants<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn mcp_servers(
        &self,
        permission: Option<&mut JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        let reads = GrantReads {
            client: self.client,
            registry: self.registry,
            rows: self.rows,
            unified: None,
        };
        validate_key_servers(permission, team, reads, is_proxy_admin, None)
            .await
            .map_err(|error| match &error {
                KeyServersError::Denied(denial) => denial_failure(denial),
                KeyServersError::Requested(_)
                | KeyServersError::TeamRead(_)
                | KeyServersError::Resolve(_)
                | KeyServersError::Cleanup(_)
                | KeyServersError::Grandfather(_) => exception(error.to_string()),
            })
    }

    #[cfg_attr(test, mutants::skip)]
    async fn search_tools(&self, grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        match validate_search_tools(grants.permission, grants.team, grants.is_proxy_admin) {
            Ok(()) => Ok(()),
            Err(error) => Err(gate_failure(&error)),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    async fn vector_stores(&self, grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        validate_vector_stores(grants.permission, grants.team, grants.is_proxy_admin)
            .map_err(|error| gate_failure(&error))
    }
}

// The no-database path answers 500 before any grant runs, so this port is never reached.
pub struct NoResourceGrants;

#[async_trait]
impl ResourceGrants for NoResourceGrants {
    async fn mcp_servers(
        &self,
        _permission: Option<&mut JsonData>,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        Ok(())
    }

    async fn search_tools(&self, _grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        Ok(())
    }

    async fn vector_stores(&self, _grants: GrantContext<'_>) -> Result<(), CaughtFailure> {
        Ok(())
    }
}

fn denial_failure(denial: &Denial) -> CaughtFailure {
    CaughtFailure::Http {
        status: Denial::STATUS_CODE,
        detail: DetailValue::Error(denial.detail.clone()),
    }
}

fn gate_failure(error: &GateError) -> CaughtFailure {
    match error {
        GateError::Denied(denial) => denial_failure(denial),
        GateError::Requested(other) => exception(other.to_string()),
    }
}
