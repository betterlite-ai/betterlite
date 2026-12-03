use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::header::CONTENT_TYPE;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::body::oauth::decode_oauth_request;
use crate::mcp_user_credential_routes::error::RouteError;
use crate::mcp_user_credential_routes::flows::oauth::store_oauth;
use crate::mcp_user_credential_routes::ports::CredentialServerSources;
use crate::mcp_user_credential_routes::types::MCPOAuthUserCredentialStatus;

use super::STORE_OAUTH;

// FastAPI validates the body before the handler runs, so a 422 never reaches B865's wrapper
pub(super) async fn store_oauth_credential<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    headers: HeaderMap,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<Json<MCPOAuthUserCredentialStatus>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: CredentialServerSources + 'static,
{
    let request = decode_oauth_request(headers.get(CONTENT_TYPE), &body)?;
    let routes = &state;
    state
        .manage(caller, STORE_OAUTH, move |auth| async move {
            store_oauth(routes, &auth, &server_id, &request).await
        })
        .await
        .map(Json)
}
