use std::sync::Arc;

use axum::extract::{Request, State};
use axum::{Extension, Json};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use super::super::{CatalogRouteError, CatalogViews, request_facts};
use super::ClientIpResponse;
use crate::auth::auth_identity::AuthContext;
use crate::mcp::management_server_access::AccessibleServerSources;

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
