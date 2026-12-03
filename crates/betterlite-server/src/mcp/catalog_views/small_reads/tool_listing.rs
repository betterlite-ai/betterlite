use std::sync::Arc;

use axum::extract::State;
use axum::{Extension, Json};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use super::super::{CatalogRouteError, CatalogViews};
use super::ToolsResponse;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::mcp::management_server_access::AccessibleServerSources;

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
