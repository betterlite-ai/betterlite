pub mod days;
pub mod decode;
pub mod error;
pub mod handlers;
pub mod logs;
pub mod payload;
pub mod rows;
pub mod snippet;
pub mod spend;

mod tests;

use std::sync::Arc;

use axum::Json;
use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::DetailBody;
use betterlite_server_base::auth_context::AuthContext;

use crate::tool_policy_routes::handlers::delete_override;
use crate::tool_policy_routes::state::ToolPolicyState;
use crate::tool_reports::handlers::{
    fetch_tool, list_tools_report, policy_options, tool_detail, tool_spend, tool_usage_logs,
};

pub const TOOL_REPORTS_PATH: &str = "/v1/tool/{*tail}";

const OVERRIDES_SUFFIX: &str = "/overrides";
const DETAIL_SUFFIX: &str = "/detail";
const LOGS_SUFFIX: &str = "/logs";
const POLICY_OPTIONS_TAIL: &str = "policy/options";
const LIST_TAIL: &str = "list";
const SPEND_TAIL: &str = "spend";
const METHOD_NOT_ALLOWED_DETAIL: &str = "Method Not Allowed";
const ALLOWED_METHODS: &str = "GET";

// FastAPI matches these routes in registration order: the static tails first, then the two suffixes, then the bare name.
pub(crate) async fn dispatch(
    State(state): State<Arc<ToolPolicyState>>,
    caller: Option<Extension<AuthContext>>,
    method: Method,
    AxumPath(tail): AxumPath<String>,
    uri: Uri,
) -> Response {
    if method == Method::DELETE
        && let Some(tool_name) = tail.strip_suffix(OVERRIDES_SUFFIX)
    {
        let query = uri.query().unwrap_or_default().as_bytes();
        return match Box::pin(delete_override(&state, caller, tool_name, query)).await {
            Ok(body) => body.into_response(),
            Err(error) => error.into_response(),
        };
    }
    if method != Method::GET && method != Method::HEAD {
        return method_not_allowed();
    }
    let query = uri.query().unwrap_or_default().as_bytes();
    let store = state.store.as_ref().map(|stores| &stores.writer);
    match tail.as_str() {
        POLICY_OPTIONS_TAIL => Json(policy_options()).into_response(),
        LIST_TAIL => list_tools_report(store, query).await.into_response(),
        SPEND_TAIL => tool_spend(store, caller.as_ref(), query, (state.now)())
            .await
            .into_response(),
        _ => {
            if let Some(tool_name) = tail.strip_suffix(DETAIL_SUFFIX) {
                tool_detail(store, tool_name).await.into_response()
            } else if let Some(tool_name) = tail.strip_suffix(LOGS_SUFFIX) {
                tool_usage_logs(store, tool_name, query)
                    .await
                    .into_response()
            } else {
                fetch_tool(store, &tail).await.map(Json).into_response()
            }
        }
    }
}

fn method_not_allowed() -> Response {
    let mut response = (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(DetailBody {
            detail: String::from(METHOD_NOT_ALLOWED_DETAIL),
        }),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::ALLOW, HeaderValue::from_static(ALLOWED_METHODS));
    response
}
