use std::collections::BTreeSet;
use std::error::Error as StdError;

use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_mcp::access::AccessError;
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_mcp::ui_session::UiSessionError;
use betterlite_server_management::resource_delegation::team_read::TeamReadError;
use chrono::NaiveDateTime;

// LiteLLM's _list_mcp_tools(auth, no server filter, no headers, no ip); B8625 wires the operations module
#[async_trait]
pub trait ToolLister: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    async fn list_tools(&self, auth: &UserAPIKeyAuth) -> Result<Vec<McpTool>, Self::Error>;
}

// B6592's health service, reduced to the calls the catalog routes make
#[async_trait]
pub trait CatalogHealth: Send + Sync {
    type Error: StdError + Send + Sync + 'static;

    async fn with_health_and_teams(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        server_ids: Option<&[String]>,
        checked: &BTreeSet<String>,
    ) -> Vec<McpServerTable>;

    async fn with_health_unfiltered(&self, server_ids: Option<&[String]>) -> Vec<McpServerTable>;

    async fn check_server(&self, server_id: &str) -> Result<McpServerTable, Self::Error>;

    async fn add_server(&self, server: &McpServerTable) -> Result<(), MutationError>;
}

#[async_trait]
pub trait CatalogDatabase: Send + Sync {
    // Only mcp_access_groups is populated so unknown server formats still contribute their groups.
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
pub trait CatalogTeams: Send + Sync {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError>;

    async fn allowed_server_ids(
        &self,
        team: &LiteLLMTeamTableCachedObj,
    ) -> Result<BTreeSet<String>, TeamReadError<McpTableError>>;
}

// B10127's admitted_user_context and B6591's allowed_servers, behind the one call route 5 makes
#[async_trait]
pub trait CatalogConnections<Failure = AccessError>: Send + Sync {
    async fn reachable_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeSet<String>, Failure>;
}

// Access-only sources have no session lookup failures. Preserve their original access error.
#[async_trait]
impl<T: CatalogConnections> CatalogConnections<UiSessionError> for T {
    async fn reachable_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeSet<String>, UiSessionError> {
        CatalogConnections::<AccessError>::reachable_server_ids(self, auth)
            .await
            .map_err(UiSessionError::Access)
    }
}

// The clock route 7's health fallback stamps a row with, in the process local time as a naive datetime
pub trait CatalogClock: Send + Sync {
    fn now_local(&self) -> NaiveDateTime;
}
