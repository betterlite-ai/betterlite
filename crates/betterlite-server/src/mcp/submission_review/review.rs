use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_mcp::server_payload::request::MCPApprovalStatus;

use crate::auth::auth_identity::AuthContext;
use crate::mcp::management_visibility::user_is_full_admin;
use crate::mcp::server_admin::shared::touched_by;
use crate::search_tool_routes::body::decode_body;

use super::shared::{manage, redacted_row, require_database};
use super::{DATABASE_MESSAGE, RejectMcpServerRequest, ReviewError, SubmissionReview};

pub(super) const APPROVE_PATH: &str = "/v1/mcp/server/{server_id}/approve";
pub(super) const REJECT_PATH: &str = "/v1/mcp/server/{server_id}/reject";

const APPROVE_FUNCTION: &str = "approve_mcp_server_submission";
const REJECT_FUNCTION: &str = "reject_mcp_server_submission";

// PUT /v1/mcp/server/{server_id}/approve: only PROXY_ADMIN, and any status but "active" is approved
pub(super) async fn approve_mcp_server_submission(
    State(state): State<SubmissionReview>,
    caller: Option<Extension<AuthContext>>,
    Path(server_id): Path<String>,
) -> Result<Json<McpServerTable>, ReviewError> {
    let routes = &state;
    let approved = manage(caller, APPROVE_FUNCTION, move |auth| async move {
        approve_submission(routes, &auth, &server_id).await
    })
    .await?;
    Ok(Json(approved))
}

async fn approve_submission(
    state: &SubmissionReview,
    auth: &UserAPIKeyAuth,
    server_id: &str,
) -> Result<McpServerTable, ReviewError> {
    if !user_is_full_admin(auth) {
        return Err(ReviewError::ApproveForbidden);
    }
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    let existing = state
        .store
        .get_mcp_server(server_id)
        .await
        .map_err(ReviewError::Store)?;
    let Some(existing) = existing else {
        return Err(ReviewError::NotFound {
            server_id: server_id.to_owned(),
        });
    };
    if existing.approval_status.as_deref() == Some(MCPApprovalStatus::Active.as_str()) {
        return Err(ReviewError::AlreadyActive);
    }
    let approved = state
        .store
        .approve_mcp_server(server_id, &touched_by(auth))
        .await
        .map_err(ReviewError::Store)?;
    state
        .submitter_cache
        .invalidate_submitted(approved.submitted_by.as_deref())
        .await;
    state
        .mutator
        .reload()
        .await
        .map_err(ReviewError::Registry)?;
    redacted_row(state, &approved).await
}

// PUT /v1/mcp/server/{server_id}/reject: the body parses before the role check, as FastAPI validates it first
pub(super) async fn reject_mcp_server_submission(
    State(state): State<SubmissionReview>,
    caller: Option<Extension<AuthContext>>,
    Path(server_id): Path<String>,
    body: Bytes,
) -> Result<Json<McpServerTable>, ReviewError> {
    let request = decode_body::<RejectMcpServerRequest>(&body)?;
    let routes = &state;
    let rejected = manage(caller, REJECT_FUNCTION, move |auth| async move {
        reject_submission(routes, &auth, &server_id, request.review_notes.as_deref()).await
    })
    .await?;
    Ok(Json(rejected))
}

async fn reject_submission(
    state: &SubmissionReview,
    auth: &UserAPIKeyAuth,
    server_id: &str,
    review_notes: Option<&str>,
) -> Result<McpServerTable, ReviewError> {
    if !user_is_full_admin(auth) {
        return Err(ReviewError::RejectForbidden);
    }
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    let existing = state
        .store
        .get_mcp_server(server_id)
        .await
        .map_err(ReviewError::Store)?;
    let Some(existing) = existing else {
        return Err(ReviewError::NotFound {
            server_id: server_id.to_owned(),
        });
    };
    if existing.approval_status.as_deref() == Some(MCPApprovalStatus::Rejected.as_str()) {
        return Err(ReviewError::AlreadyRejected);
    }
    let was_active =
        existing.approval_status.as_deref() == Some(MCPApprovalStatus::Active.as_str());
    let rejected = state
        .store
        .reject_mcp_server(server_id, &touched_by(auth), review_notes)
        .await
        .map_err(ReviewError::Store)?;
    if was_active {
        state
            .mutator
            .reload()
            .await
            .map_err(ReviewError::Registry)?;
    }
    redacted_row(state, &rejected).await
}

mod tests;
