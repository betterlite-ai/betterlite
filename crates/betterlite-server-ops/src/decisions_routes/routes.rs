use axum::Router;
use axum::routing::post;

use super::handler;
use super::state::DecisionsRouteState;

pub fn routes(state: DecisionsRouteState) -> Router {
    Router::new()
        .route("/v1/systemone", post(handler::handle))
        .route("/systemone", post(handler::handle))
        .route("/v1/decisions", post(handler::handle))
        .route("/decisions", post(handler::handle))
        .with_state(state)
}
