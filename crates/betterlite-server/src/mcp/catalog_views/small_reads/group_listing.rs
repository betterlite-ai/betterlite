use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::sync::Arc;

use axum::extract::State;
use axum::{Extension, Json};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use super::super::{CatalogRouteError, CatalogViews};
use super::AccessGroupsResponse;
use crate::auth::auth_identity::AuthContext;
use crate::mcp::management_server_access::AccessibleServerSources;

// The access group union reads config-declared records and every stored row; a table error is swallowed
pub(crate) async fn access_groups<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    _caller: Option<Extension<AuthContext>>,
) -> Result<Json<AccessGroupsResponse>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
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
        drop(registry);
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
