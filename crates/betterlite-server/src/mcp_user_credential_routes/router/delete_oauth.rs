use axum::Extension;
use axum::Json;
use axum::extract::{Path, RawQuery, State};
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::error::RouteError;
use crate::mcp_user_credential_routes::flows::oauth::delete_oauth;
use crate::mcp_user_credential_routes::ports::CredentialServerSources;
use crate::mcp_user_credential_routes::query::query_user_id;
use crate::mcp_user_credential_routes::types::MCPOAuthUserCredentialStatus;

use super::DELETE_OAUTH;

pub(super) async fn delete_oauth_credential<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    RawQuery(raw): RawQuery,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<MCPOAuthUserCredentialStatus>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: CredentialServerSources + 'static,
{
    let requested = query_user_id(raw.as_deref())?;
    let routes = &state;
    state
        .manage(caller, DELETE_OAUTH, move |auth| async move {
            delete_oauth(routes, &auth, &server_id, requested.as_deref()).await
        })
        .await
        .map(Json)
}
