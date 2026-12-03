use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_mcp::access::AccessError;
use betterlite_mcp::registry::resolution::{DbLookup, LookupFuture, ResolveError};
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_server_management::resource_delegation::team_read::TeamReadError;
use chrono::NaiveDateTime;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct ListToolsError {
    pub(crate) message: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct HealthCheckError {
    pub(crate) message: String,
}

// LiteLLM's _list_mcp_tools(auth, no server filter, no headers, no ip); B8625 wires the operations module
#[async_trait]
pub(crate) trait ToolLister: Send + Sync {
    async fn list_tools(&self, auth: &UserAPIKeyAuth) -> Result<Vec<McpTool>, ListToolsError>;
}

// B6592's health service, reduced to the calls the catalog routes make
#[async_trait]
pub(crate) trait CatalogHealth: Send + Sync {
    async fn with_health_and_teams(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        server_ids: Option<&[String]>,
        checked: &BTreeSet<String>,
    ) -> Vec<McpServerTable>;

    async fn with_health_unfiltered(&self, server_ids: Option<&[String]>) -> Vec<McpServerTable>;

    async fn check_server(&self, server_id: &str) -> Result<McpServerTable, HealthCheckError>;

    async fn add_server(&self, server: &McpServerTable) -> Result<(), MutationError>;
}

// B4711's server table handle: the plain find-many, the row read, and one batched credential query
#[async_trait]
pub(crate) trait CatalogDatabase: Send + Sync {
    async fn server_tables(&self) -> Result<Vec<McpServerTable>, McpTableError>;

    async fn server(&self, server_id: &str) -> Result<Option<McpServerTable>, McpTableError>;

    async fn credential_server_ids(
        &self,
        user_id: &str,
        server_ids: &[String],
    ) -> Result<BTreeSet<String>, McpTableError>;
}

// B737's get_team_object(check_db_only=True) and B818's _get_team_allowed_mcp_servers
#[async_trait]
pub(crate) trait CatalogTeams: Send + Sync {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError>;

    async fn allowed_server_ids(
        &self,
        team: &LiteLLMTeamTableCachedObj,
    ) -> Result<BTreeSet<String>, TeamReadError<McpTableError>>;
}

// B10127's admitted_user_context and B6591's allowed_servers, behind the one call route 5 makes
#[async_trait]
pub(crate) trait CatalogConnections: Send + Sync {
    async fn reachable_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeSet<String>, AccessError>;
}

// The clock route 7's health fallback stamps a row with, in the process local time as a naive datetime
pub(crate) trait CatalogClock: Send + Sync {
    fn now_local(&self) -> NaiveDateTime;
}

// B4731's resolve_server takes a DbLookup; this adapter boxes the port's async read into one
pub(crate) struct DatabaseLookup<'database>(pub(crate) &'database dyn CatalogDatabase);

impl DbLookup for DatabaseLookup<'_> {
    fn db_table<'lookup>(
        &'lookup self,
        server_id: &'lookup str,
    ) -> LookupFuture<'lookup, Option<McpServerTable>> {
        Box::pin(async move { self.0.server(server_id).await.map_err(ResolveError::from) })
    }
}
