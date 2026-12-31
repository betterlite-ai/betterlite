use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::admitted_user::AdmittedUserReload;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::entity_model_access::groups::GroupResources;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::admitted_user_context;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_mcp::access::{AccessError, AccessReadError};
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_health::{batches::HealthBatches as _, check::ServerHealthChecks as _};
use betterlite_mcp::ui_session::ContextServers as _;
use betterlite_server_management::resource_delegation::GrantReads;
use betterlite_server_management::resource_delegation::team_read::{
    TeamReadError, team_allowed_server_ids,
};
use betterlite_server_mcp::mcp::catalog_views::ports::{
    CatalogConnections, CatalogHealth, CatalogTeams,
};
use betterlite_server_mcp::mcp::server_admin::ports::McpRegistryAdmin as _;

use super::Catalog;
use crate::app::mcp::identity::Callers;
use crate::app::mcp::identity::access::LiveAccessibleSources;
use crate::app::mcp::state::McpState;

pub(super) struct Teams {
    pub(super) lookup: TeamLookup,
    pub(super) catalog: Arc<Catalog>,
}

#[async_trait]
impl CatalogTeams for Teams {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        let request = TeamRequest {
            team_id,
            source: TeamSource::Writer,
            team_id_upsert: false,
        };
        get_team_object(&self.lookup, request).await
    }

    async fn allowed_server_ids(
        &self,
        team: &LiteLLMTeamTableCachedObj,
    ) -> Result<BTreeSet<String>, TeamReadError<McpTableError>> {
        let fields = &team.team.fields;
        let ids = fields.base.access_group_ids.as_deref().unwrap_or_default();
        let groups = GroupResources::load(Some(&self.lookup), ids).await;
        let mcp = &self.catalog.mcp;
        let rows = self.catalog.table().ok();
        let reads = GrantReads {
            client: mcp
                .tokens
                .credentials
                .stores
                .as_ref()
                .map(RoutedStores::client),
            registry: &mcp.core.registry.servers,
            rows: rows.as_ref(),
            unified: Some(&groups),
        };
        team_allowed_server_ids(Some(fields), &reads).await
    }
}

#[async_trait]
impl CatalogConnections for Callers {
    async fn reachable_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeSet<String>, AccessError> {
        let human = AdmittedUserReload {
            users: self.users.clone(),
            team_limits: self.sources.as_ref().clone(),
        };
        let Some(admitted) = admitted_user_context(auth, &human).await else {
            return Ok(BTreeSet::new());
        };
        let ids = Box::pin(self.sources.allowed_servers(&admitted))
            .await
            .map_err(|error| AccessReadError::Failed(error.to_string()))?;
        Ok(ids.into_iter().collect())
    }
}

pub(super) struct Health {
    pub(super) mcp: Arc<McpState>,
    pub(super) sources: Arc<LiveAccessibleSources>,
}

#[async_trait]
impl CatalogHealth for Health {
    type Error = Infallible;

    async fn with_health_and_teams(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        server_ids: Option<&[String]>,
        checked: &BTreeSet<String>,
    ) -> Vec<McpServerTable> {
        let Some(key) = auth else { return Vec::new() };
        // B6592's synchronous AllowedServers cannot await the live team and user grants.
        let Ok(allowed) = Box::pin(self.sources.allowed_servers(key)).await else {
            return Vec::new();
        };
        let targets = health_targets(&allowed, server_ids, checked);
        self.mcp.core.health.run_health_checks(&targets).await
    }

    async fn with_health_unfiltered(&self, server_ids: Option<&[String]>) -> Vec<McpServerTable> {
        self.mcp
            .core
            .health
            .with_health_unfiltered(server_ids)
            .await
    }

    async fn check_server(&self, server_id: &str) -> Result<McpServerTable, Self::Error> {
        Ok(self.mcp.core.health.check_server(server_id).await)
    }

    async fn add_server(&self, server: &McpServerTable) -> Result<(), MutationError> {
        self.mcp.core.registry.add(server).await
    }
}

pub(super) fn health_targets(
    allowed: &[String],
    requested: Option<&[String]>,
    checked: &BTreeSet<String>,
) -> Vec<String> {
    let candidates = requested.filter(|ids| !ids.is_empty()).unwrap_or(allowed);
    candidates
        .iter()
        .filter(|id| allowed.contains(id))
        .filter(|id| !checked.contains(*id))
        .cloned()
        .collect()
}
