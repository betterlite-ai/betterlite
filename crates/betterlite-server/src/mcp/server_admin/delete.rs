use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;

use crate::auth::auth_identity::AuthContext;

use super::shared::{is_admin, require_database};
use super::{AdminError, DATABASE_WITH_DOCS_MESSAGE, REMOVE_SERVER, ServerAdmin};

// DELETE /v1/mcp/server/{server_id}: an empty 202, so nothing is serialized for the caller
pub(super) async fn remove_mcp_server(
    State(state): State<ServerAdmin>,
    Path(server_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<StatusCode, AdminError> {
    let routes = &state;
    state
        .manage(caller, REMOVE_SERVER, move |auth| async move {
            delete_server(routes, &auth, &server_id).await?;
            Ok(())
        })
        .await?;
    Ok(StatusCode::ACCEPTED)
}

async fn delete_server(
    state: &ServerAdmin,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<(), AdminError> {
    require_database(state.database.as_deref(), DATABASE_WITH_DOCS_MESSAGE)?;
    if !is_admin(auth) {
        return Err(AdminError::DeleteForbidden);
    }
    let Some(deleted) = state
        .store
        .delete(server_id)
        .await
        .map_err(AdminError::Write)?
    else {
        return Err(AdminError::NotFoundDelete {
            server_id: server_id.to_owned(),
        });
    };
    // the row is already gone, so an error here is an unhandled 500, as in LiteLLM
    state
        .mutator
        .remove(&deleted)
        .await
        .map_err(AdminError::Registry)?;
    state.mutator.reload().await.map_err(AdminError::Registry)?;
    Ok(())
}

mod tests;
