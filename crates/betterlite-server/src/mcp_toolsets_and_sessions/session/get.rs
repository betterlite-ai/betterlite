use axum::extract::State;
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::user_api_key_has_admin_view;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_toolsets_and_sessions::error::RouteError;
use crate::mcp_toolsets_and_sessions::models::MCPGatewaySessionsResponse;
use crate::mcp_toolsets_and_sessions::{GET_SESSIONS, SessionState, manage};

// GET /v1/mcp/sessions: both admin roles may read the report, and nothing touches the database
pub(crate) async fn get_mcp_gateway_sessions(
    State(state): State<SessionState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<MCPGatewaySessionsResponse>, RouteError> {
    let sessions = manage(caller, GET_SESSIONS, move |auth| async move {
        if !user_api_key_has_admin_view(&auth) {
            return Err(RouteError::ViewForbidden);
        }
        Ok(state.report.report())
    })
    .await?;
    Ok(Json(sessions))
}
