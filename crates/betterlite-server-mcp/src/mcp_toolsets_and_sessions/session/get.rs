use axum::extract::State;
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::user_api_key_has_admin_view;

use crate::mcp_toolsets_and_sessions::error::RouteError;
use crate::mcp_toolsets_and_sessions::models::MCPGatewaySessionsResponse;
use crate::mcp_toolsets_and_sessions::{GET_SESSIONS, RequestParentSpan, SessionState, manage};
use betterlite_server_base::auth_context::AuthContext;

// GET /v1/mcp/sessions: both admin roles may read the report, and nothing touches the database
pub(crate) async fn get_mcp_gateway_sessions(
    State(state): State<SessionState>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
) -> Result<Json<MCPGatewaySessionsResponse>, RouteError> {
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    let sessions = manage(
        state.span.clone(),
        parent_span,
        caller,
        GET_SESSIONS,
        move |auth| async move {
            if !user_api_key_has_admin_view(&auth) {
                return Err(RouteError::ViewForbidden);
            }
            Ok(state.report.report())
        },
    )
    .await?;
    Ok(Json(sessions))
}
