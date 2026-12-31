mod live;
mod vertex_deps;

mod tests;

use axum::Router;

use self::live::live_router;
use self::vertex_deps::vertex_deps;
use super::deps::PassThroughState;
use crate::vertex_passthrough_routes::vertex_routes_router;

// axum lets the static /vertex_ai/live win over /vertex_ai/{*endpoint}, as FastAPI's route order does
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let vertex = vertex_routes_router(vertex_deps(ps));
    let live = live_router(ps, vertex.clone());
    router.merge(vertex).merge(live)
}
