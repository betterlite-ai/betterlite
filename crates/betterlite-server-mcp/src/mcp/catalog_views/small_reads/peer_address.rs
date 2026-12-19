use std::error::Error as StdError;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::{Extension, Json};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use super::super::{CatalogRouteError, CatalogViews};
use super::ClientIpResponse;
use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp::oauth_browser::reply::request_context;
use betterlite_server_base::auth_context::AuthContext;

pub(crate) async fn client_ip<Access, Sources, ToolsFailure, HealthFailure>(
    State(views): State<Arc<CatalogViews<Access, Sources, ToolsFailure, HealthFailure>>>,
    _caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Result<Json<ClientIpResponse>, CatalogRouteError<Access, Sources, ToolsFailure>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
    ToolsFailure: StdError + Send + Sync + 'static,
    HealthFailure: StdError + Send + Sync + 'static,
{
    let (parts, _body) = request.into_parts();
    let facts = request_context(&parts, &views.network);
    Ok(Json(ClientIpResponse {
        ip: facts.snapshot.client_ip,
    }))
}
