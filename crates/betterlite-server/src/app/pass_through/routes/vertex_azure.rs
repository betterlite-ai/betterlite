mod azure_deps;
mod azure_router;
mod vertex_deps;

mod tests;

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use axum::{Json, Router};
use betterlite_error::envelope::DetailBody;
use betterlite_server_passthrough::passthrough_openai_routes::helpers::is_websocket_upgrade;
use tower::ServiceExt as _;

use self::azure_deps::azure_router;
use self::vertex_deps::vertex_router;
use super::deps::PassThroughState;

const LIVE_PATH: &str = "/vertex_ai/live";
const NO_LIVE_ROUTE: &str = "no Vertex Live route is installed";

pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let vertex = vertex_router(ps);
    let live = Router::new()
        .route(LIVE_PATH, any(vertex_live))
        .with_state(vertex.clone());
    router.merge(vertex).merge(live).merge(azure_router(ps))
}

// FastAPI matches the app's websocket route only for an upgrade, so every HTTP request falls through to /vertex_ai/{endpoint:path}
async fn vertex_live(State(vertex): State<Router>, request: Request) -> Response {
    if request.method() == Method::GET && is_websocket_upgrade(&request) {
        let body = DetailBody {
            detail: NO_LIVE_ROUTE,
        };
        return (StatusCode::NOT_IMPLEMENTED, Json(body)).into_response();
    }
    vertex
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}
