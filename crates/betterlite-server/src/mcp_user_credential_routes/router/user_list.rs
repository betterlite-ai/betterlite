use axum::Extension;
use axum::Json;
use axum::extract::State;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::error::RouteError;
use crate::mcp_user_credential_routes::flows::lists::user_credentials;
use crate::mcp_user_credential_routes::ports::CredentialServerSources;
use crate::mcp_user_credential_routes::types::MCPUserCredentialListItem;

use super::LIST_USER_CREDENTIALS;

pub(super) async fn list_user_credentials<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<MCPUserCredentialListItem>>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: CredentialServerSources + 'static,
{
    let routes = &state;
    state
        .manage(caller, LIST_USER_CREDENTIALS, move |auth| async move {
            user_credentials(routes, &auth).await
        })
        .await
        .map(Json)
}
