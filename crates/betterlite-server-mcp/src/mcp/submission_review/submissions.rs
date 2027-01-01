use axum::Extension;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_mcp::server_payload::names::validate_and_normalize_payload;
use betterlite_mcp::server_payload::request::{MCPApprovalStatus, NewMCPServerRequest};
use betterlite_mcp::server_payload::rules::{stamp_omitted_oauth2_flow, validate_required_fields};
use betterlite_prompts::arguments::json::Json as RequestJson;
use chrono::Utc;
use serde::Serialize;

use crate::mcp::management_visibility::{redact_mcp_credentials_list, user_is_full_admin};
use betterlite_server_base::auth_context::AuthContext;
// ast-grep-ignore: no-long-names - B4717's sanitizer keeps LiteLLM's name
use crate::mcp::management_visibility::sanitize_mcp_server_list_for_non_admin;
use crate::mcp::server_writes::CreatedServer;
use betterlite_server_base::json_body::decode_body;

use super::shared::{manage, redacted_row, require_database};
use super::{DATABASE_MESSAGE, ReviewError, SubmissionReview};

pub(super) const SUBMISSIONS_PATH: &str = "/v1/mcp/server/submissions";
pub(super) const REGISTER_PATH: &str = "/v1/mcp/server/register";

const SUBMISSIONS_FUNCTION: &str = "get_mcp_server_submissions";
const REGISTER_FUNCTION: &str = "register_mcp_server";

// The summary with the counts the read returned, not one recomputed over the redacted items
#[derive(Serialize)]
pub(super) struct SubmissionsPayload {
    total: usize,
    pending_review: usize,
    active: usize,
    rejected: usize,
    items: Vec<McpServerTable>,
}

// GET /v1/mcp/server/submissions: two admin roles pass, and the view-only admin gets the sanitized items
pub(super) async fn get_mcp_server_submissions(
    State(state): State<SubmissionReview>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<SubmissionsPayload>, ReviewError> {
    let routes = &state;
    let payload = manage(
        routes,
        caller,
        SUBMISSIONS_FUNCTION,
        move |auth| async move { list_submissions(routes, &auth).await },
    )
    .await?;
    Ok(Json(payload))
}

async fn list_submissions(
    state: &SubmissionReview,
    auth: &UserAPIKeyAuth,
) -> Result<SubmissionsPayload, ReviewError> {
    let role = key_identity(auth).user_role;
    if !matches!(
        role,
        Some(UserRole::ProxyAdmin | UserRole::ProxyAdminViewer)
    ) {
        return Err(ReviewError::SubmissionsForbidden);
    }
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    let summary = state
        .store
        .get_mcp_submissions()
        .await
        .map_err(ReviewError::Store)?;
    let registry = state.registry.read().await;
    let public_ids = registry.public_mcp_servers();
    let redacted = redact_mcp_credentials_list(&summary.items, &registry, &public_ids)
        .map_err(ReviewError::Redaction)?;
    let items = if user_is_full_admin(auth) {
        redacted
    } else {
        // ast-grep-ignore: no-long-names - B4717's sanitizer keeps LiteLLM's name
        sanitize_mcp_server_list_for_non_admin(&redacted, &registry, &public_ids)
            .map_err(ReviewError::Redaction)?
    };
    drop(registry);
    Ok(SubmissionsPayload {
        total: summary.total,
        pending_review: summary.pending_review,
        active: summary.active,
        rejected: summary.rejected,
        items,
    })
}

// POST /v1/mcp/server/register: the body parses first, then the role, team and stdio gates, then the write
pub(super) async fn register_mcp_server(
    State(state): State<SubmissionReview>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Result<(StatusCode, Json<McpServerTable>), ReviewError> {
    let value = decode_body::<RequestJson>(&body)?;
    let mut payload = NewMCPServerRequest::from_value(&value, &state.rules.stdio)?;
    let routes = &state;
    let created = manage(routes, caller, REGISTER_FUNCTION, move |auth| async move {
        register(routes, &auth, &mut payload).await
    })
    .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

async fn register(
    state: &SubmissionReview,
    auth: &UserAPIKeyAuth,
    payload: &mut NewMCPServerRequest,
) -> Result<McpServerTable, ReviewError> {
    if user_is_full_admin(auth) {
        return Err(ReviewError::RegisterAdminForbidden);
    }
    let identity = key_identity(auth);
    let team_id = identity
        .team_id
        .filter(|value| !value.is_empty())
        .ok_or(ReviewError::TeamRequired)?;
    if payload.transport == MCPTransport::Stdio {
        return Err(ReviewError::StdioForbidden);
    }
    require_database(state.database.as_deref(), DATABASE_MESSAGE)?;
    validate_and_normalize_payload(payload, &state.rules)?;
    stamp_omitted_oauth2_flow(payload);
    validate_required_fields(payload, &state.required_fields)?;
    payload.approval_status = Some(MCPApprovalStatus::PendingReview.as_str().to_owned());
    payload.submitted_by = identity.user_id.clone();
    payload.submitted_at = Some(state.clock.now().with_timezone(&Utc).to_rfc3339());
    let author = identity
        .user_id
        .filter(|value| !value.is_empty())
        .unwrap_or(team_id);
    let created = create_submission(state, payload, &author).await?;
    redacted_row(state, &created).await
}

// LiteLLM's create step: an identifier collision is the 409, any other write failure the 500
async fn create_submission(
    state: &SubmissionReview,
    payload: &NewMCPServerRequest,
    author: &str,
) -> Result<McpServerTable, ReviewError> {
    match state.store.create_if_identifier_free(payload, author).await {
        Ok(CreatedServer::Created(server)) => Ok(*server),
        Ok(CreatedServer::Conflict(conflict)) => Err(ReviewError::IdentifierConflict {
            conflict: *conflict,
        }),
        Err(error) => {
            tracing::error!("Error registering mcp server: {error}");
            Err(ReviewError::RegisterFailed { source: error })
        }
    }
}

mod tests;
