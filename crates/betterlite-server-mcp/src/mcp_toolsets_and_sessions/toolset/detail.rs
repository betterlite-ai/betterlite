use axum::extract::{Path, State};
use axum::{Extension, Json};
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;

use crate::mcp_toolsets_and_sessions::error::RouteError;
use crate::mcp_toolsets_and_sessions::{RequestParentSpan, ToolsetState, manage};
use betterlite_server_base::auth_context::AuthContext;

use super::operations::get_toolset;

const FETCH_TOOLSET: &str = "fetch_mcp_toolset";

// GET /v1/mcp/toolset/{toolset_id}: the grant check runs before the row is read
pub(crate) async fn fetch_mcp_toolset(
    State(state): State<ToolsetState>,
    Path(toolset_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
) -> Result<Json<MCPToolset>, RouteError> {
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    let span = state.span.clone();
    let toolset = manage(
        span,
        parent_span,
        caller,
        FETCH_TOOLSET,
        move |auth| async move { get_toolset(&state, &auth, &toolset_id).await },
    )
    .await?;
    Ok(Json(toolset))
}
