mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::{Request, State};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::faults::list_outcomes::AggregateToolListing;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_prompts::arguments::json::Json;
use betterlite_server_mcp::mcp::catalog_guard::types::MCPTool;
use betterlite_server_mcp::mcp::catalog_views::discovery::DiscoveryCatalog;
use betterlite_server_mcp::mcp::catalog_views::ports::{CatalogClock, CatalogDatabase, ToolLister};
use betterlite_server_mcp::mcp::catalog_views::{self, CatalogViews};
use betterlite_server_mcp::mcp::ops_auth::HeaderInput;
use betterlite_server_mcp::mcp::ops_gateway::backend::{GatewayBackend as _, ListingCall};
use betterlite_server_mcp::mcp::ops_gateway::error::GatewayError;
use chrono::{Local, NaiveDateTime};
use thiserror::Error;

use super::access::{Health, Teams};
use super::{Catalog, services};
use crate::app::callbacks::catalog::prometheus::teams::team_lookup;
use crate::app::mcp::identity::Callers;
use crate::app::mcp::state::McpState;
use crate::auth::auth_route_patterns::{self, AuthSettings};
use crate::state::ServerState;
use crate::state::end_user_identity::ResolverSettings;

pub(in crate::app::mcp) fn routes(state: &Arc<ServerState>, mcp: &Arc<McpState>) -> Router {
    let Ok(callers) = &mcp.identity.callers else {
        return Router::new();
    };
    let catalog = services(state, mcp);
    let config = &state.config;
    let sections = &config.sections;
    let settings = ResolverSettings::new(config, &state.shared);
    let database: Option<Arc<dyn CatalogDatabase>> = state
        .shared
        .db
        .as_ref()
        .map(|_| -> Arc<dyn CatalogDatabase> { Arc::<Catalog>::clone(&catalog) });
    let teams = Teams {
        lookup: team_lookup(config, &state.shared, &settings),
        catalog: Arc::clone(&catalog),
    };
    let health = Health {
        mcp: Arc::clone(mcp),
        sources: Arc::clone(&callers.sources),
    };
    let auth = AuthSettings {
        master_key: config.general_settings.master_key.clone(),
        routes: sections.auth_route_patterns.clone(),
    };
    catalog_views::routes(CatalogViews {
        registry: Arc::clone(&mcp.core.registry.servers),
        health: Arc::new(health),
        database,
        teams: Arc::new(teams),
        access: Arc::clone(&callers.server_access),
        sources: Arc::clone(&callers.sources),
        connections: Arc::<Callers>::clone(callers),
        tools: catalog,
        mode: sections.mcp_management_mode.mode,
        enable_mcp_registry: sections.mcp_registry.enabled,
        prefix_policy: mcp.core.registry.prefixes.clone(),
        clock: Arc::new(LocalClock),
        network: state.trusted_network.settings.as_ref().clone(),
        gateway_name: mcp.core.settings.server_name.clone(),
        gateway_description: mcp.core.settings.server_description.clone(),
        discovery: DiscoveryCatalog::default(),
    })
    .route_layer(from_fn_with_state(auth, authorize))
    .layer(Extension(Arc::clone(state)))
}

async fn authorize(settings: State<AuthSettings>, request: Request, next: Next) -> Response {
    if request.uri().path() == "/v1/mcp/registry.json" {
        next.run(request).await
    } else {
        auth_route_patterns::stage(settings, request, next).await
    }
}

struct LocalClock;
impl CatalogClock for LocalClock {
    fn now_local(&self) -> NaiveDateTime {
        Local::now().naive_local()
    }
}

#[derive(Debug, Error)]
pub(super) enum ListingError {
    #[error("MCP discovery unavailable")]
    Unavailable,
    #[error(transparent)]
    Gateway(#[from] GatewayError),
    #[error("cannot encode MCP tools")]
    Encoding(#[from] serde_json::Error),
}

#[async_trait]
impl ToolLister for Catalog {
    type Error = ListingError;

    async fn list_tools(&self, auth: &UserAPIKeyAuth) -> Result<Vec<McpTool>, Self::Error> {
        let ports = self.tools.as_ref().ok_or(ListingError::Unavailable)?;
        list_catalog(auth, |call| ports.list_tools(call, false)).await
    }
}

async fn list_catalog<'call, F, Fut>(
    auth: &'call UserAPIKeyAuth,
    list: F,
) -> Result<Vec<McpTool>, ListingError>
where
    F: FnOnce(ListingCall<'call>) -> Fut,
    Fut: Future<Output = Result<AggregateToolListing<MCPTool>, GatewayError>>,
{
    let listing = list(ListingCall {
        headers: HeaderInput {
            auth: Some(auth),
            scope: None,
            per_server: None,
            fallback: None,
            oauth: None,
            raw: &[],
        },
        names: None,
        client_ip: None,
        proxy_mode: false,
    })
    .await?;
    let bytes = serde_json::to_vec(&listing.tools)?;
    let mut tools: Vec<McpTool> = serde_json::from_slice(&bytes)?;
    // The catalog uses model_dump(by_alias=True), which retains absent optional members as null.
    for tool in &mut tools {
        for name in [
            "title",
            "outputSchema",
            "execution",
            "annotations",
            "icons",
            "_meta",
        ] {
            tool.extra.entry(name.to_owned()).or_insert(Json::Null);
        }
    }
    Ok(tools)
}
