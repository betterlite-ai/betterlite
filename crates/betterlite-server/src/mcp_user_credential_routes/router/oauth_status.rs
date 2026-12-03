use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::error::RouteError;
use crate::mcp_user_credential_routes::flows::oauth::oauth_status;
use crate::mcp_user_credential_routes::ports::CredentialServerSources;
use crate::mcp_user_credential_routes::types::MCPOAuthUserCredentialStatus;

use super::OAUTH_STATUS;

pub(super) async fn oauth_credential_status<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<MCPOAuthUserCredentialStatus>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: CredentialServerSources + 'static,
{
    let routes = &state;
    state
        .manage(caller, OAUTH_STATUS, move |auth| async move {
            oauth_status(routes, &auth, &server_id).await
        })
        .await
        .map(Json)
}
