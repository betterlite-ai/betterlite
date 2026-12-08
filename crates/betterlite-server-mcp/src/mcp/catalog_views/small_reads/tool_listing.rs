use std::error::Error as StdError;
use std::sync::Arc;

use axum::extract::State;
use axum::{Extension, Json};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use super::super::{CatalogError, CatalogRouteError, CatalogViews};
use super::ToolsResponse;
use crate::mcp::management_server_access::AccessibleServerSources;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::management_effects::wrapper::default_management_auth;

pub(crate) async fn tools<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<ToolsResponse>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = default_management_auth(source_key.as_ref())?;
    let tools = views
        .tools
        .list_tools(&auth)
        .await
        .map_err(CatalogError::Tools)?;
    Ok(Json(ToolsResponse { tools }))
}
