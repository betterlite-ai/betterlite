use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::{Extension, Json};
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::tools::schemas::McpTool;
use serde::{Deserialize, Serialize};

use super::{CatalogRouteError, CatalogViews, request_facts};
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::mcp::management_server_access::AccessibleServerSources;

#[cfg(test)]
mod tests;

#[derive(Serialize, Deserialize)]
pub(crate) struct ToolsResponse {
    pub(crate) tools: Vec<McpTool>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct AccessGroupsResponse {
    pub(crate) access_groups: Vec<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ClientIpResponse {
    pub(crate) ip: Option<String>,
}

pub(crate) async fn tools<Access, Sources>(
    State(views): State<Arc<CatalogViews<Access, Sources>>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<ToolsResponse>, CatalogRouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())?;
    let tools = views.tools.list_tools(&auth).await?;
    Ok(Json(ToolsResponse { tools }))
}

// The access group union reads config-declared records and every stored row; a table error is swallowed
pub(crate) async fn access_groups<Access, Sources>(
    State(views): State<Arc<CatalogViews<Access, Sources>>>,
    _caller: Option<Extension<AuthContext>>,
) -> Result<Json<AccessGroupsResponse>, CatalogRouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    let mut names = BTreeSet::new();
    {
        let registry = views.registry.read().await;
        for server in registry.get_registry() {
            if !registry.is_config_declared_server(&server.fields.server_id) {
                continue;
            }
            let Some(groups) = &server.fields.access_groups else {
                continue;
            };
            names.extend(groups.iter().cloned());
        }
    }
    if let Some(database) = views.database.as_ref() {
        match database.server_tables().await {
            Ok(rows) => {
                for row in rows {
                    names.extend(row.mcp_access_groups);
                }
            }
            Err(error) => tracing::debug!(error = %error, "Error getting MCP access groups"),
        }
    }
    Ok(Json(AccessGroupsResponse {
        access_groups: names.into_iter().collect(),
    }))
}

pub(crate) async fn client_ip<Access, Sources>(
    State(views): State<Arc<CatalogViews<Access, Sources>>>,
    _caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Result<Json<ClientIpResponse>, CatalogRouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    let (parts, _body) = request.into_parts();
    let facts = request_facts(&parts, &views.network);
    Ok(Json(ClientIpResponse {
        ip: facts.client_ip,
    }))
}
