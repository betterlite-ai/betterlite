use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_management_mode::ManagementMode;
use betterlite_db::managed_resource_rows::mcp::McpStatus;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use serde::{Deserialize, Serialize};

use super::{CatalogError, CatalogRouteError, CatalogViews, query, response_status};
use crate::mcp::management_server_access::{
    AccessibleServerSources,
    is_restricted_virtual_key_request as restricted_key_request, // ast-grep-ignore: no-long-names - LiteLLM's predicate name, the name the task sets
};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::model_query::read_query;
use betterlite_server_management::management_effects::wrapper::default_management_auth;

mod tests;

#[derive(Serialize, Deserialize)]
pub(crate) struct HealthRow {
    pub(crate) server_id: String,
    pub(crate) status: Option<McpStatus>,
}

async fn health_rows<Access, Sources, ToolsFailure, HealthFailure>(
    views: &CatalogViews<Access, Sources, ToolsFailure, HealthFailure>,
    auth: &UserAPIKeyAuth,
    server_ids: Option<&[String]>,
) -> Result<Vec<(String, Option<McpStatus>)>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    if views.mode == ManagementMode::ViewAll && !restricted_key_request(auth) {
        return Ok(views
            .health
            .with_health_unfiltered(server_ids)
            .await
            .into_iter()
            .map(|row| (row.server_id, row.status))
            .collect());
    }
    let contexts = views
        .sources
        .effective_auth_contexts(auth)
        .await
        .map_err(CatalogError::Sources)?;
    let mut statuses = Vec::new();
    let mut checked = BTreeSet::new();
    for context in contexts {
        let rows = views
            .health
            .with_health_and_teams(Some(&context), server_ids, &checked)
            .await;
        statuses.extend(
            rows.into_iter()
                .filter(|row| checked.insert(row.server_id.clone()))
                .map(|row| (row.server_id, row.status)),
        );
    }
    Ok(statuses)
}

pub(crate) async fn health_check_servers<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())?;
    let (_values, [include_reachability]) =
        match read_query(raw_query.as_deref(), ["include_reachability"]) {
            Ok(parsed) => parsed,
            Err(error) => return Ok(error.into_response()),
        };
    let server_ids =
        Some(query::all_values(raw_query.as_deref(), "server_ids")).filter(|ids| !ids.is_empty());
    let statuses = health_rows(&views, &auth, server_ids.as_deref()).await?;
    let response = statuses
        .into_iter()
        .map(|(server_id, status)| HealthRow {
            server_id,
            status: response_status(status, include_reachability),
        })
        .collect::<Vec<_>>();
    Ok(Json(response).into_response())
}
