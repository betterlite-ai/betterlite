use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use betterlite_config::sections::mcp_toolset_storage::{MCPToolset, NewMCPToolsetRequest};

use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::json_body::decode_body;

use super::error::RouteError;
use super::{RequestParentSpan, ToolsetState, manage};

use self::operations::{create_toolset, list_toolsets};

pub(crate) mod delete;
pub(crate) mod detail;
mod operations;
pub(crate) mod update;

const ADD_TOOLSET: &str = "add_mcp_toolset";
const FETCH_TOOLSETS: &str = "fetch_mcp_toolsets";

// POST /v1/mcp/toolset: the body parses first (FastAPI's 422), then B865 wraps every step below
pub(crate) async fn add_mcp_toolset(
    State(state): State<ToolsetState>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<MCPToolset>), RouteError> {
    let payload = decode_body::<NewMCPToolsetRequest>(&body)?;
    let principal = caller
        .as_ref()
        .map(|extension| extension.0.principal.clone());
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    let changed_by = changed_by_header(&headers);
    let span = state.span.clone();
    let routes = &state;
    let created = manage(
        span,
        parent_span,
        caller,
        ADD_TOOLSET,
        move |auth| async move {
            create_toolset(
                routes,
                &auth,
                principal.as_ref(),
                &payload,
                changed_by.as_deref(),
            )
            .await
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

// GET /v1/mcp/toolset: admin views read their object permission, every other key its grants
pub(crate) async fn fetch_mcp_toolsets(
    State(state): State<ToolsetState>,
    caller: Option<Extension<AuthContext>>,
    parent: Option<Extension<RequestParentSpan>>,
) -> Result<Json<Vec<MCPToolset>>, RouteError> {
    let parent_span = parent.as_ref().map(|extension| &extension.0.0);
    let span = state.span.clone();
    manage(
        span,
        parent_span,
        caller,
        FETCH_TOOLSETS,
        move |auth| async move { list_toolsets(&state, &auth).await },
    )
    .await
    .map(Json)
}

// FastAPI reads the litellm_changed_by Header(None) parameter as the litellm-changed-by header
pub(crate) fn changed_by_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("litellm-changed-by")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}
