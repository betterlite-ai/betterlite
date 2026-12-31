mod caller_keys;
mod live;
mod loader;
mod vertex_deps;

mod tests;

use std::sync::Arc;

use axum::Router;

use self::live::live_router;
use self::vertex_deps::vertex_deps;
use super::deps::PassThroughState;
use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::vertex_passthrough_routes::vertex_routes_router;

// axum lets the static /vertex_ai/live win over /vertex_ai/{*endpoint}, as FastAPI's route order does
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let relay = Arc::<RelayAdapter>::clone(&ps.ports.relay);
    let vertex = vertex_routes_router(vertex_deps(ps, relay));
    let live = live_router(ps, vertex.clone());
    router.merge(vertex).merge(live)
}
