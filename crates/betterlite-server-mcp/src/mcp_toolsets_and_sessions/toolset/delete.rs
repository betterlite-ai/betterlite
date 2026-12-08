use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;

use crate::mcp_toolsets_and_sessions::error::RouteError;
use crate::mcp_toolsets_and_sessions::{RequestParentSpan, ToolsetState, manage};
use betterlite_server_base::auth_context::AuthContext;

use super::operations::delete_toolset;

const REMOVE_TOOLSET: &str = "remove_mcp_toolset";

// DELETE /v1/mcp/toolset/{toolset_id}: an empty 202, and LiteLLM never reads the changed-by header here
pub(crate) async fn remove_mcp_toolset(
    State(state): State<ToolsetState>,
    Path(toolset_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
) -> Result<StatusCode, RouteError> {
    let principal = caller
        .as_ref()
        .map(|extension| extension.0.principal.clone());
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    let span = state.span.clone();
    let routes = &state;
    manage(
        span,
        parent_span,
        caller,
        REMOVE_TOOLSET,
        move |_auth| async move { delete_toolset(routes, principal.as_ref(), &toolset_id).await },
    )
    .await?;
    Ok(StatusCode::ACCEPTED)
}
