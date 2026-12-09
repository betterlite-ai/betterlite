use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use betterlite_server_base::auth_context::AuthContext;

use crate::tool_policy_routes::error::DetailBody;
use crate::tool_policy_routes::handlers::delete_override;
use crate::tool_policy_routes::state::ToolPolicyState;

pub const TOOL_REPORTS_PATH: &str = "/v1/tool/{*tail}";

const OVERRIDES_SUFFIX: &str = "/overrides";
const NOT_FOUND_DETAIL: &str = "Not Found";

// B1607 adds the GET report suffixes here; until then every suffix but /overrides answers 404.
pub(crate) async fn dispatch(
    State(state): State<Arc<ToolPolicyState>>,
    caller: Option<Extension<AuthContext>>,
    method: Method,
    AxumPath(tail): AxumPath<String>,
    uri: Uri,
) -> Response {
    let override_name = if method == Method::DELETE {
        tail.strip_suffix(OVERRIDES_SUFFIX)
    } else {
        None
    };
    let Some(tool_name) = override_name else {
        return (
            StatusCode::NOT_FOUND,
            Json(DetailBody {
                detail: String::from(NOT_FOUND_DETAIL),
            }),
        )
            .into_response();
    };
    let query = uri.query().unwrap_or_default().as_bytes();
    match Box::pin(delete_override(&state, caller, tool_name, query)).await {
        Ok(body) => body.into_response(),
        Err(error) => error.into_response(),
    }
}
