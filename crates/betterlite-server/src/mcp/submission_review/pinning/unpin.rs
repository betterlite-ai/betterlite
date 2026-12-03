use axum::Extension;
use axum::Json;
use axum::extract::{Path, State};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use serde::Serialize;

use crate::auth::auth_identity::AuthContext;
use crate::mcp::management_visibility::user_is_full_admin;

use super::super::shared::{manage, require_database};
use super::super::{DATABASE_MESSAGE, ReviewError, SubmissionReview};
use super::store_pinned_tools;

const UNPIN_FUNCTION: &str = "unpin_mcp_server_tools";

// DELETE /v1/mcp/server/{server_id}/pin: only PROXY_ADMIN, and the registry record is not required
pub(crate) async fn unpin_mcp_server_tools(
    State(state): State<SubmissionReview>,
    caller: Option<Extension<AuthContext>>,
    Path(server_id): Path<String>,
) -> Result<Json<UnpinResponse>, ReviewError> {
    let routes = &state;
    let reply = manage(caller, UNPIN_FUNCTION, move |auth| async move {
        unpin_tools(routes, &auth, &server_id).await
    })
    .await?;
    Ok(Json(reply))
}

#[derive(Serialize)]
struct UnpinResponse {
    server_id: String,
    status: &'static str,
}

async fn unpin_tools(
    state: &SubmissionReview,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<UnpinResponse, ReviewError> {
    if !user_is_full_admin(auth) {
        return Err(ReviewError::UnpinForbidden);
    }
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    let stored = state
        .store
        .get_mcp_server(server_id)
        .await
        .map_err(ReviewError::Store)?;
    if stored.is_none() {
        return Err(ReviewError::NotFoundInDatabase {
            server_id: server_id.to_owned(),
        });
    }
    store_pinned_tools(state, server_id, None, auth).await?;
    Ok(UnpinResponse {
        server_id: server_id.to_owned(),
        status: "unpinned",
    })
}
