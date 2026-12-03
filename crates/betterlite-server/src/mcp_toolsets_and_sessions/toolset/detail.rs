use axum::extract::{Path, State};
use axum::{Extension, Json};
use betterlite_config::sections::mcp_toolset_storage::MCPToolset;

use crate::auth::auth_identity::AuthContext;
use crate::mcp_toolsets_and_sessions::error::RouteError;
use crate::mcp_toolsets_and_sessions::{ToolsetState, manage};

use super::operations::get_toolset;

const FETCH_TOOLSET: &str = "fetch_mcp_toolset";

// GET /v1/mcp/toolset/{toolset_id}: the grant check runs before the row is read
pub(crate) async fn fetch_mcp_toolset(
    State(state): State<ToolsetState>,
    Path(toolset_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Json<MCPToolset>, RouteError> {
    let toolset = manage(caller, FETCH_TOOLSET, move |auth| async move {
        get_toolset(&state, &auth, &toolset_id).await
    })
    .await?;
    Ok(Json(toolset))
}
