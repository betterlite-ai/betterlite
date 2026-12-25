use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use betterlite_config::sections::mcp_toolset_storage::{MCPToolset, UpdateMCPToolsetRequest};

use crate::mcp_toolsets_and_sessions::error::RouteError;
use crate::mcp_toolsets_and_sessions::{RequestParentSpan, ToolsetState, manage};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::decode_body;

use super::changed_by_header;
use super::operations::update_toolset;

const EDIT_TOOLSET: &str = "edit_mcp_toolset";

// PUT /v1/mcp/toolset: a partial update, so an absent field stays and a null one clears
pub(crate) async fn edit_mcp_toolset(
    State(state): State<ToolsetState>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<MCPToolset>), RouteError> {
    let payload = decode_body::<UpdateMCPToolsetRequest>(&body)?;
    let updated = apply_update(state, caller, parent, payload, changed_by_header(&headers)).await?;
    Ok((StatusCode::OK, Json(updated)))
}

async fn apply_update(
    state: ToolsetState,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
    payload: UpdateMCPToolsetRequest,
    changed_by: Option<String>,
) -> Result<MCPToolset, RouteError> {
    let principal = caller
        .as_ref()
        .map(|extension| extension.0.principal.clone());
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    let span = state.span.clone();
    manage(
        span,
        parent_span,
        caller,
        EDIT_TOOLSET,
        move |auth| async move {
            update_toolset(
                &state,
                &auth,
                principal.as_ref(),
                &payload,
                changed_by.as_deref(),
            )
            .await
        },
    )
    .await
}
