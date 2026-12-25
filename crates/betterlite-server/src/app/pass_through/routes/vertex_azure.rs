use axum::Router;

use super::deps::PassThroughState;

#[cfg_attr(test, mutants::skip)]
pub const fn mount(router: Router, _ps: &PassThroughState) -> Router {
    // B8608 replaces this stub with the Vertex and Azure routes
    router
}
