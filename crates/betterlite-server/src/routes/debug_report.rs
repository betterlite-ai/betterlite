use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_core::api::managed_resource_store::is_proxy_admin;
use betterlite_reporting::bug_report::environment::Host;
use betterlite_reporting::safe_proxy_config::build_proxy_environment_report;
use serde::Serialize;

use crate::api::proxy_diagnostics::BugReportNotices;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
use crate::tracing_routes::router::unauthenticated;

const REPORT_PATH: &str = "/debug/report";
const ADMIN_ONLY_DETAIL: &str = "Only proxy admins can read /debug/report";

#[derive(Clone)]
struct ReportState {
    notices: Arc<BugReportNotices>,
}

#[derive(Serialize)]
struct DetailBody {
    detail: &'static str,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(REPORT_PATH, get(get_debug_report))
        .with_state(ReportState {
            notices: Arc::clone(&state.proxy_diagnostics.notices),
        })
}

async fn get_debug_report(
    State(state): State<ReportState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    // LiteLLM's user_api_key_auth dependency runs before the handler; the guard keeps the route safe on its own.
    let Some(Extension(authenticated)) = caller else {
        return unauthenticated();
    };
    if !is_proxy_admin(Some(&authenticated.principal)) {
        return (
            StatusCode::FORBIDDEN,
            Json(DetailBody {
                detail: ADMIN_ONLY_DETAIL,
            }),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        Json(build_proxy_environment_report(
            &state.notices.snapshot,
            Host {
                dockerenv: &state.notices.dockerenv,
                python_version: None,
            },
        )),
    )
        .into_response()
}

mod tests;
