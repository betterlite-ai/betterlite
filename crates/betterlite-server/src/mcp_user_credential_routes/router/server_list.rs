use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use betterlite_db::mcp_user_credentials::types::McpUserCredentialListItem as StoredItem;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::error::RouteError;
use crate::mcp_user_credential_routes::flows::lists::server_credentials;
use crate::mcp_user_credential_routes::ports::CredentialServerSources;

use super::LIST_SERVER_CREDENTIALS;

pub(super) async fn list_server_credentials<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<StoredItem>>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: CredentialServerSources + 'static,
{
    let routes = &state;
    state
        .manage(caller, LIST_SERVER_CREDENTIALS, move |auth| async move {
            server_credentials(routes, &auth, &server_id).await
        })
        .await
        .map(Json)
}
