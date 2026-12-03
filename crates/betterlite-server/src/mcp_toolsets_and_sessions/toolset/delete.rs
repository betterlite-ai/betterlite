use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_toolsets_and_sessions::error::RouteError;
use crate::mcp_toolsets_and_sessions::{ToolsetState, manage};

use super::operations::delete_toolset;

const REMOVE_TOOLSET: &str = "remove_mcp_toolset";

// DELETE /v1/mcp/toolset/{toolset_id}: an empty 202, and LiteLLM never reads the changed-by header here
pub(crate) async fn remove_mcp_toolset(
    State(state): State<ToolsetState>,
    Path(toolset_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<StatusCode, RouteError> {
    let principal = caller
        .as_ref()
        .map(|extension| extension.0.principal.clone());
    let routes = &state;
    manage(caller, REMOVE_TOOLSET, move |_auth| async move {
        delete_toolset(routes, principal.as_ref(), &toolset_id).await
    })
    .await?;
    Ok(StatusCode::ACCEPTED)
}
