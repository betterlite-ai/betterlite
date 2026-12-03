use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::body::user_credential::decode_user_credential_request;
use crate::mcp_user_credential_routes::error::RouteError;
use crate::mcp_user_credential_routes::flows::byok::store_byok;
use crate::mcp_user_credential_routes::ports::CredentialServerSources;
use crate::mcp_user_credential_routes::types::MCPUserCredentialResponse;

use super::STORE_BYOK;

// FastAPI validates the body before the handler runs, so a 422 never reaches B865's wrapper
pub(super) async fn store_byok_credential<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    headers: HeaderMap,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<MCPUserCredentialResponse>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: CredentialServerSources + 'static,
{
    let request = decode_user_credential_request(headers.get(CONTENT_TYPE), &body)?;
    let routes = &state;
    state
        .manage(caller, STORE_BYOK, move |auth| async move {
            store_byok(routes, &auth, &server_id, &request).await
        })
        .await
        .map(Json)
}
