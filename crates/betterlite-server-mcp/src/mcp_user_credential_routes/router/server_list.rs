use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_db::mcp_user_credentials::types::McpUserCredentialListItem as StoredItem;
use betterlite_mcp::registry::resolution::ServerAccessCheck;

use crate::mcp::management_server_access::AccessibleServerSources;
use crate::mcp_user_credential_routes::UserCredentialRoutesState;
use crate::mcp_user_credential_routes::error::{
    ADMIN_LIST_REQUIRED, HttpRefusal, RouteError, UserCredentialRouteError,
};
use betterlite_server_base::auth_context::AuthContext;

use super::{LIST_SERVER_CREDENTIALS, ensure_database};

pub(super) async fn list_server_credentials<Access, Sources>(
    State(state): State<UserCredentialRoutesState<Access, Sources>>,
    Path(server_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<StoredItem>>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck + 'static,
    Sources: AccessibleServerSources + 'static,
{
    let routes = &state;
    state
        .manage(caller, LIST_SERVER_CREDENTIALS, move |auth| async move {
            server_credentials(routes, &auth, &server_id).await
        })
        .await
        .map(Json)
}

// LiteLLM's list_mcp_server_user_credentials: the role gate comes before the database check
async fn server_credentials<Access, Sources>(
    state: &UserCredentialRoutesState<Access, Sources>,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<Vec<StoredItem>, RouteError<Access, Sources>>
where
    Access: ServerAccessCheck,
    Sources: AccessibleServerSources,
{
    if !user_api_key_has_admin_view(auth) {
        return Err(UserCredentialRouteError::Refusal(HttpRefusal::new(
            StatusCode::FORBIDDEN,
            ADMIN_LIST_REQUIRED,
        )));
    }
    ensure_database(state)?;
    Ok(state.store.list_server_credentials(server_id).await?)
}
