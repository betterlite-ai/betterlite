use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::{Extension, Json};
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use serde::{Deserialize, Serialize};

use super::{CatalogRouteError, CatalogViews, query, require_admin_view};
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp::openapi_registry::{OPENAPI_REGISTRY_JSON, OpenApiRegistry, openapi_registry};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::management_effects::wrapper::default_management_auth;

mod tests;

const DISCOVERY_CATALOG_JSON: &str = include_str!("../../../data/mcp_registry.json");

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct DiscoveryServer {
    pub(crate) name: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) icon_url: String,
    #[serde(default)]
    pub(crate) category: Option<String>,
    #[serde(default)]
    pub(crate) registry_url: Option<String>,
    pub(crate) transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) args: Option<Vec<String>>,
    pub(crate) env_vars: Vec<DiscoveryEnvVar>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct DiscoveryEnvVar {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) secret: bool,
}

#[derive(Deserialize)]
struct DiscoveryFile {
    servers: Vec<DiscoveryServer>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DiscoveryResponse {
    pub(crate) servers: Vec<DiscoveryServer>,
    pub(crate) categories: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct DiscoveryCatalog {
    servers: Vec<DiscoveryServer>,
}

impl Default for DiscoveryCatalog {
    fn default() -> Self {
        Self::parse(DISCOVERY_CATALOG_JSON)
    }
}

impl DiscoveryCatalog {
    fn parse(source: &str) -> Self {
        match serde_json::from_str::<DiscoveryFile>(source) {
            Ok(file) => Self {
                servers: file.servers,
            },
            Err(error) => {
                tracing::warn!(error = %error, "Failed to load MCP registry");
                Self {
                    servers: Vec::new(),
                }
            }
        }
    }

    pub(crate) fn filtered(
        &self,
        query: Option<&str>,
        category: Option<&str>,
    ) -> Vec<DiscoveryServer> {
        let mut servers = Vec::new();
        for server in &self.servers {
            if matches_filters(server, query, category) {
                servers.push(server.clone());
            }
        }
        servers
    }

    pub(crate) fn categories(&self) -> Vec<String> {
        let mut categories = BTreeSet::new();
        for server in &self.servers {
            categories.insert(category_name(server));
        }
        categories.into_iter().collect()
    }
}

fn matches_filters(server: &DiscoveryServer, query: Option<&str>, category: Option<&str>) -> bool {
    if let Some(text) = query.filter(|text| !text.is_empty()) {
        let needle = text.to_lowercase();
        let matched = server.name.to_lowercase().contains(&needle)
            || server.title.to_lowercase().contains(&needle)
            || server.description.to_lowercase().contains(&needle);
        if !matched {
            return false;
        }
    }
    if let Some(group) = category.filter(|text| !text.is_empty()) {
        return server.category.as_deref() == Some(group);
    }
    true
}

fn category_name(server: &DiscoveryServer) -> String {
    server
        .category
        .as_ref()
        .map_or_else(|| String::from("Other"), Clone::clone)
}

pub(crate) async fn discover<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Json<DiscoveryResponse>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())?;
    require_admin_view::<Access, Sources, ToolsFailure>(
        &auth,
        "Only proxy admins can access MCP discovery.",
    )?;
    let query = query::all_values(raw_query.as_deref(), "query").pop();
    let category = query::all_values(raw_query.as_deref(), "category").pop();
    let servers = views
        .discovery
        .filtered(query.as_deref(), category.as_deref());
    let categories = views.discovery.categories();
    Ok(Json(DiscoveryResponse {
        servers,
        categories,
    }))
}

pub(crate) async fn openapi_registry_route<Access, Sources, ToolsFailure, HealthFailure>(
    State(_views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<OpenApiRegistry>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())?;
    require_admin_view::<Access, Sources, ToolsFailure>(
        &auth,
        "Only proxy admins can access the OpenAPI registry.",
    )?;
    Ok(Json(openapi_registry(OPENAPI_REGISTRY_JSON)))
}
