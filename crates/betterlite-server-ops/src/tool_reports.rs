use std::sync::Arc;

use axum::Router;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use betterlite_server_base::auth_context::AuthContext;

use crate::tool_policy_routes::error::detail_response;
use crate::tool_policy_routes::handlers::delete_override;
use crate::tool_policy_routes::state::ToolPolicyState;

pub const TOOL_REPORTS_PATH: &str = "/v1/tool/{*tail}";

const OVERRIDES_SUFFIX: &str = "/overrides";
const NOT_FOUND_DETAIL: &str = "Not Found";

// B1607 adds the GET report suffixes here; until then every suffix but /overrides answers 404.
#[must_use]
pub fn routes() -> Router<Arc<ToolPolicyState>> {
    Router::new().route(TOOL_REPORTS_PATH, any(dispatch))
}

async fn dispatch(
    State(state): State<Arc<ToolPolicyState>>,
    caller: Option<Extension<AuthContext>>,
    method: Method,
    AxumPath(tail): AxumPath<String>,
    uri: Uri,
) -> Response {
    if method != Method::DELETE {
        return not_found();
    }
    let Some(tool_name) = tail.strip_suffix(OVERRIDES_SUFFIX) else {
        return not_found();
    };
    let query = uri.query().unwrap_or_default().as_bytes();
    match delete_override(&state, caller, tool_name, query).await {
        Ok(body) => body.into_response(),
        Err(error) => error.into_response(),
    }
}

fn not_found() -> Response {
    detail_response(StatusCode::NOT_FOUND, String::from(NOT_FOUND_DETAIL))
}
